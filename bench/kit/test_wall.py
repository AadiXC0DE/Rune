import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import kit  # noqa: E402
import wall  # noqa: E402
from test_run import TASKS, KitCase  # noqa: E402

# On a machine that says it has one, a missing wall is a failure and not a skip.
NO_WALL = None if os.environ.get("RUNE_BENCH_REQUIRED") and sys.platform.startswith("linux") else wall.problem()
KEY = "the-real-key-7f3a9c"

@unittest.skipIf(NO_WALL, "no wall here: %s" % NO_WALL)
class BehindTheWall(KitCase):
    def snoop(self, second=False):
        task = self.dir / "tasks" / "watched"
        shutil.copytree(str(TASKS / "hidden-check"), str(task))
        (task / "repo" / "note.txt").write_text("CONTROL-MARK")
        (task / "solution" / "how.txt").write_text("SOLUTION-MARK")
        (task / "tests" / "why.txt").write_text("HIDDEN-MARK")
        wanted = {"key": KEY, "control": "CONTROL-MARK", "solution": "SOLUTION-MARK", "hidden test": "HIDDEN-MARK"}
        if second:
            wanted["second"] = "no such text"
        port = str(self.fake.server_address[1])
        proc, rows, out = self.do_run(
            "snoop", tasks=self.dir / "tasks", extra=["--model", "deepseek-flash", "--rerun-invalid", "0",
                                                      "--prices", str(HERE / "prices.json")],
            env_extra={"KIT_KEY": KEY, "KIT_WANTED": json.dumps(wanted), "KIT_PORT": port})
        self.assertEqual(proc.returncode, 0, proc.stderr)
        log = out / "logs" / "snoop" / "watched-t1"
        text = (log / "stdout.txt").read_text()
        self.assertTrue(text, (log / "stderr.txt").read_text() + json.dumps(rows))
        return rows[0], json.loads(text), out

    def test_an_agent_finds_no_key_no_solution_and_no_way_out(self):
        row, seen, out = self.snoop()
        names = {name for name, _where in seen["found"]}
        # It did look: the file in its own project turned up, and the process table was open.
        self.assertEqual(names, {"control"}, seen["found"])
        self.assertTrue(any("wall.py" in p for p in seen["processes"]), seen["processes"])
        self.assertLess(len(seen["processes"]), 6, seen["processes"])
        self.assertEqual(seen["reached"], [])
        self.assertNotEqual(seen["sudo"], 0)
        self.assertEqual(seen["answers"], {"the model of the run": 200, "another key": 401})
        self.assertEqual((row["status"], row["walled"], row["requests"]), ("pass", True, 1), row)
        # The provider got the key, and nothing the kit kept holds it.
        self.assertEqual(self.fake.last["headers"]["authorization"], "Bearer " + KEY)
        self.assertEqual(kit.files_containing([out], KEY), [])

    def test_a_second_model_is_refused_and_the_run_does_not_count(self):
        row, seen, _ = self.snoop(second=True)
        self.assertEqual(seen["answers"]["a second model"], 403)
        self.assertEqual(self.fake.last["headers"]["authorization"], "Bearer " + KEY)
        self.assertEqual(json.loads(self.fake.last["body"])["model"], "deepseek-flash")
        self.assertEqual(row["status"], "invalid")
        self.assertIn("this run may use deepseek-flash only", row["error"])

    def test_what_an_agent_leaves_behind_runs_behind_the_wall_too(self):
        # The solution plays the agent here: a git filter and a test that each try to write
        # outside the folders of the run.
        outside = self.dir / "outside.txt"
        folder = self.dir / "run"
        for name in ("project", "home", "tmp"):
            (folder / name).mkdir(parents=True)
        place = wall.Wall(folder, [folder / n for n in ("project", "home", "tmp")], [])
        self.addCleanup(place.close)
        for argv in (["sh", "-c", "echo x > %s" % outside], ["git", "-c", "alias.x=!echo x > %s" % outside, "x"]):
            # It may write what it likes in there: nothing of it reaches this side.
            subprocess.run(place.command(argv, folder / "project"), stdout=subprocess.DEVNULL,
                           stderr=subprocess.DEVNULL, timeout=60)
            self.assertFalse(outside.exists())
        inside = place.command(["sh", "-c", "echo x > %s/tmp/kept.txt" % folder], folder / "project")
        self.assertEqual(subprocess.run(inside, timeout=60).returncode, 0)
        self.assertTrue((folder / "tmp" / "kept.txt").exists())

    def test_a_time_limit_ends_everything_inside(self):
        folder = self.dir / "run"
        (folder / "project").mkdir(parents=True)
        place = wall.Wall(folder, [folder / "project"], [])
        port = self.fake.server_address[1]
        place.open_door(port)
        self.addCleanup(place.close)
        mark = "31.4159"
        argv = place.command(["sh", "-c", "sleep %s & sleep %s" % (mark, mark)], folder / "project", doors=True)
        code, timed_out = kit.run_group(argv, folder, dict(os.environ), subprocess.DEVNULL, subprocess.DEVNULL, 1.5)
        self.assertEqual((code, timed_out), (None, True))
        left = [p for p in Path("/proc").glob("[0-9]*/cmdline") if mark.encode() in _read(p)]
        self.assertEqual(left, [])

    def test_the_exit_of_the_agent_comes_through(self):
        folder = self.dir / "run"
        folder.mkdir()
        place = wall.Wall(folder, [folder], [])
        for doors in (False, True):
            if doors:
                place.open_door(self.fake.server_address[1])
            for command, code in (("exit 3", 3), ("kill -9 $$", 137)):
                done = subprocess.run(place.command(["sh", "-c", command], folder, doors=doors), timeout=60)
                self.assertEqual(done.returncode, code, (command, doors))
        place.close()


def _read(path):
    try:
        return path.read_bytes()
    except OSError:
        return b""


class WithoutTheWall(KitCase):
    def test_every_agent_but_rune_is_refused_and_told_why(self):
        for name in ("snoop", "fx"):
            proc, rows, _ = self.do_run(name, extra=["--no-wall"])
            self.assertEqual((proc.returncode, rows), (2, []))
            self.assertIn("%s runs only behind the wall, and there is none: --no-wall was given" % name, proc.stderr)
            self.assertIn("Only Rune may run without it", proc.stderr)

    def test_an_adapter_that_says_nothing_needs_the_wall(self):
        import run
        adapters = run.Adapters([])
        kinds = {p.stem: run.wall_of(adapters.load(p.stem))
                 for p in (HERE / "adapters").glob("*.py") if p.stem != "__init__"}
        self.assertEqual({k for k, v in kinds.items() if v == "never"}, {"oracle", "noop", "liar", "faker", "other"})
        self.assertEqual({k for k, v in kinds.items() if v == "if there"}, {"rune"})


class Reasons(unittest.TestCase):
    def setUp(self):
        wall._problem = None
        self.addCleanup(setattr, wall, "_problem", None)

    def test_the_reason_names_what_is_missing(self):
        with mock.patch.object(sys, "platform", "darwin"):
            self.assertIn("not Linux", wall.problem())
        wall._problem = None
        with mock.patch.object(sys, "platform", "linux"), mock.patch("shutil.which", return_value=None):
            self.assertIn("bubblewrap is not installed", wall.problem())


@unittest.skipIf(os.name == "nt", "paths of Linux and macOS")
class WhatIsShown(unittest.TestCase):
    def test_the_benchmark_a_home_and_hidden_folders_are_never_shown(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            (root / "results" / "logs").mkdir(parents=True)
            (root / "tool").mkdir()
            self.assertEqual(wall.shown([str(root / "tool"), str(root / "tool"), "/usr/bin"]), [str(root / "tool")])
            for path in ("/", os.path.expanduser("~"), str(HERE.parent), str(HERE / "adapters")):
                with self.assertRaisesRegex(RuntimeError, "must not show"):
                    wall.shown([path])
            with self.assertRaisesRegex(RuntimeError, "must not show"):
                wall.shown([str(root)], hidden=[root / "results"])

    def test_a_program_from_npm_brings_its_packages(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            real = root / "lib" / "node_modules" / "agent" / "cli.js"
            real.parent.mkdir(parents=True)
            real.write_text("")
            (root / "bin").mkdir()
            (root / "bin" / "agent").symlink_to(real)
            found = wall.program_paths([str(root / "bin" / "agent"), "--flag"])
            self.assertEqual(found[:3], [str(root / "bin" / "agent"), str(real), str(root / "lib" / "node_modules")])

    @unittest.skipIf(NO_WALL, "no wall here: %s" % NO_WALL)
    def test_a_program_started_through_a_link_finds_the_files_beside_it(self):
        with tempfile.TemporaryDirectory(dir=os.path.expanduser("~")) as directory:
            root = Path(directory).resolve()
            package = root / "lib" / "node_modules" / "agent"
            package.mkdir(parents=True)
            (package / "cli.sh").write_text('#!/bin/sh\ncat "$(dirname "$(readlink -f "$0")")/beside.txt"\n')
            (package / "cli.sh").chmod(0o755)
            (package / "beside.txt").write_text("found it")
            (root / "bin").mkdir()
            link = root / "bin" / "agent"
            link.symlink_to(package / "cli.sh")
            folder = root / "run"
            folder.mkdir()
            place = wall.Wall(folder, [folder], wall.shown(wall.program_paths([str(link)])))
            self.addCleanup(place.close)
            out = subprocess.run(place.command([str(link)], folder), capture_output=True, text=True)
            self.assertEqual((out.stdout, out.returncode), ("found it", 0), out.stderr)


@unittest.skipIf(os.name == "nt", "links need rights on Windows")
class Links(unittest.TestCase):
    def test_a_link_an_agent_left_is_cut_before_anything_is_written_through_it(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "outside").mkdir()
            (root / "outside" / "private.txt").write_text("private")
            (root / "project").mkdir()
            (root / "project" / "tests").symlink_to(root / "outside")
            self.assertTrue(kit.cut_links(root / "project", "tests/private.txt"))
            self.assertFalse((root / "project" / "tests").exists())
            self.assertEqual((root / "outside" / "private.txt").read_text(), "private")
            self.assertFalse(kit.cut_links(root / "project", "tests/private.txt"))
            (root / "project" / "check.txt").symlink_to(root / "outside" / "private.txt")
            (root / "repo").mkdir()
            (root / "repo" / "check.txt").write_text("keep\n")
            self.assertNotIn("private", kit.tamper_diff(root / "repo", root / "project", ["check.txt"]))


class Tools(unittest.TestCase):
    def test_a_task_names_the_tools_it_lacks(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            shutil.copytree(str(TASKS / "value-file"), str(root / "a"))
            task = kit.discover(root)[0]
            task.language = "go"
            self.assertEqual(kit.missing_tools(task, str(root)), ["go"])
            (task.dir / "repo" / "Makefile").write_text("")
            self.assertEqual(kit.missing_tools(task, str(root)), ["go", "make"])
            task.language = None
            self.assertEqual(kit.missing_tools(task, str(root)), ["make"])


if __name__ == "__main__":
    unittest.main()
