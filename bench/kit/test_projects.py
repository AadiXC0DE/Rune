import hashlib
import io
import json
import os
import subprocess
import sys
import tarfile
import unittest
import zipfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import kit  # noqa: E402
import projects  # noqa: E402
import wall  # noqa: E402
from test_run import RUN, TASKS, KitCase  # noqa: E402

COMMIT = "0123456789abcdef0123456789abcdef01234567"
SOLUTION = "--- a/value.txt\n+++ b/value.txt\n@@ -1 +1 @@\n-old\n+new\n"


def pack(path, files, folder="thing-main/"):
    """A tar file like the ones of a code host, with one folder around everything."""
    with tarfile.open(str(path), "w:gz") as tar:
        for name, text in files.items():
            entry = tarfile.TarInfo(folder + name)
            entry.size, entry.mode = len(text), 0o755 if name.endswith(".sh") else 0o644
            tar.addfile(entry, io.BytesIO(text.encode()))
    return hashlib.sha256(path.read_bytes()).hexdigest()


@unittest.skipIf(os.name == "nt", "the runner needs Linux or macOS")
class ProjectCase(KitCase):
    """A small project in the place of a real one, fetched from a file."""

    def setUp(self):
        super().setUp()
        self.cache = self.dir / "cache"
        before = os.environ.get("BENCH_CACHE")
        self.addCleanup(lambda: os.environ.pop("BENCH_CACHE") if before is None
                        else os.environ.__setitem__("BENCH_CACHE", before))
        os.environ["BENCH_CACHE"] = str(self.cache)
        self.archive = self.dir / (COMMIT + ".tar.gz")
        digest = pack(self.archive, {"value.txt": "old\n", "extra.txt": "unwanted\n", ".gitignore": "built/\n"})
        tool = self.dir / "tool.tar.gz"
        tool_digest = pack(tool, {"bin/say.sh": "#!/bin/sh\necho said\n"})
        package = self.dir / "package.whl"
        with zipfile.ZipFile(str(package), "w") as wheel:
            wheel.writestr("package.py", "WORD = 'packed'\n")
        self.task = self.dir / "tasks" / "real-one"
        self.write("start.patch", "--- a/extra.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-unwanted\n")
        self.write("solution.patch", SOLUTION)
        self.write("other.patch", SOLUTION.replace("+new", "+new and more"))
        self.write("lock/names", "a b c\n")
        self.write("prepare.sh", 'say.sh > built.tmp\nmkdir built\nmv built.tmp built/out\n'
                                 'cat "$DEPS/lock/names" >> built/out\necho setting > "$HOME/.setting"\n')
        self.write("tests/check.sh", 'grep -q new value.txt && grep -q said built/out && test ! -e extra.txt '
                                     '&& test "$(say.sh)" = said && grep -q setting "$HOME/.setting" '
                                     '&& python3 -c "import package; assert package.WORD == \'packed\'"\n')
        self.data = {
            "prompt": "Make the value new.", "verify": "sh check.sh", "tests": "tests", "group": "project",
            "project": {
                "name": "somebody/thing", "license": "MIT", "url": self.archive.as_uri(), "commit": COMMIT,
                "sha256": digest, "fixed": "2026-12-01",
                "downloads": [
                    {"url": tool.as_uri(), "sha256": tool_digest, "to": "tool"},
                    {"url": package.as_uri(), "sha256": hashlib.sha256(package.read_bytes()).hexdigest(),
                     "to": "python"}],
                "env": {"PYTHONPATH": "{deps}/python", "PLACE": "{workspace}"}, "path": ["{deps}/tool/bin"],
            },
        }
        self.save()

    def write(self, name, text):
        path = self.task / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def save(self):
        self.write("task.json", json.dumps(self.data))

    def load(self):
        return kit.discover(self.dir / "tasks")[0]

    def kit(self, command, *extra):
        return subprocess.run([sys.executable, RUN, command, "--tasks", str(self.dir / "tasks"), *extra],
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT, universal_newlines=True)

    def prepare(self, *extra):
        done = self.kit("prepare", *extra)
        self.assertEqual(done.returncode, 0, done.stdout)
        return done.stdout


class PrepareTests(ProjectCase):
    def test_a_project_is_fetched_changed_and_built(self):
        self.prepare()
        start = self.cache / "real-one" / "start"
        self.assertEqual((start / "value.txt").read_text(), "old\n")
        self.assertFalse((start / "extra.txt").exists())
        self.assertEqual((start / "built" / "out").read_text(), "said\na b c\n")
        self.assertTrue(os.access(str(self.cache / "real-one" / "deps" / "tool" / "bin" / "say.sh"), os.X_OK))
        self.assertIsNone(projects.stale(self.load(), True))

    def test_both_ways_to_solve_it_pass_and_nothing_done_fails(self):
        self.prepare()
        done = self.kit("validate", "--repeat", "2")
        self.assertEqual((done.returncode, done.stdout), (0, "ok    real-one\n"))

    def test_an_alternative_that_fails_is_reported(self):
        self.write("other.patch", SOLUTION.replace("+new", "+something"))
        self.prepare()
        self.assertIn("BAD   real-one (another way to solve it failed)", self.kit("validate").stdout)

    def test_tests_that_do_not_end_the_same_way_every_time_are_reported(self):
        self.write("tests/check.sh", "test ! -e again && touch again && grep -q new value.txt\n")
        self.prepare()
        self.assertEqual(self.kit("validate").stdout, "ok    real-one\n")
        self.assertIn("at run 2", self.kit("validate", "--repeat", "2").stdout)

    def test_an_archive_with_another_hash_is_refused(self):
        self.data["project"]["sha256"] = "0" * 64
        self.save()
        done = self.kit("prepare")
        self.assertEqual(done.returncode, 1)
        self.assertIn("has the SHA-256", done.stdout)
        self.assertFalse((self.cache / "downloads" / ("0" * 64)).exists())

    def test_what_was_fetched_is_kept_and_checked_again(self):
        self.prepare()
        self.archive.unlink()
        self.prepare("--force")
        kept = self.cache / "downloads" / self.data["project"]["sha256"]
        kept.write_bytes(b"something else")
        self.assertIn("has the SHA-256", self.kit("prepare", "--force").stdout)

    def test_nothing_is_unpacked_outside_its_folder(self):
        bad = self.dir / "bad.tar.gz"
        pack(bad, {"../../escaped.txt": "out\n"})
        with self.assertRaises(tarfile.TarError):
            projects.unpack(bad, self.dir / "a" / "b", strip=True)
        self.assertFalse((self.dir / "escaped.txt").exists())

    def test_a_script_that_fails_leaves_nothing_that_could_be_run(self):
        self.write("prepare.sh", "echo broken\nexit 3\n")
        done = self.kit("prepare")
        self.assertIn("prepare.sh ended with exit 3", done.stdout)
        self.assertEqual((self.cache / "real-one.log").read_text(), "broken\n")
        self.assertEqual(projects.stale(self.load()), "it is not prepared")


class StateTests(ProjectCase):
    def test_a_round_does_not_start_without_the_state_that_was_prepared(self):
        proc, _, _ = self.do_run("ping", tasks=self.dir / "tasks", env_extra={"BENCH_CACHE": str(self.cache)})
        self.assertEqual(proc.returncode, 2)
        self.assertIn("real-one: it is not prepared", proc.stderr)
        self.assertIn("run.py prepare", proc.stderr)
        self.prepare()
        (self.cache / "real-one" / "start" / "value.txt").write_text("edited\n")
        self.assertIn("not the one that was prepared", self.kit("validate").stdout)
        self.prepare()
        self.assertIsNone(projects.stale(self.load(), True))

    def test_a_change_of_what_is_prepared_counts_and_one_of_the_text_does_not(self):
        self.prepare()
        self.data["prompt"] = "Another text."
        self.save()
        self.assertIsNone(projects.stale(self.load()))
        for name in projects.INPUTS:
            path = self.task / name
            path = path / "names" if path.is_dir() else path
            before = path.read_text()
            path.write_text(before + "\n")
            self.assertEqual(projects.stale(self.load()), "it changed since it was prepared", name)
            path.write_text(before)
        self.data["project"]["env"]["MORE"] = "1"
        self.save()
        self.assertEqual(projects.stale(self.load()), "it changed since it was prepared")

    @unittest.skipIf(wall.problem(), "no wall here: %s" % wall.problem())
    def test_every_run_begins_with_the_same_files_and_cannot_change_what_they_share(self):
        self.prepare()
        adapters = self.dir / "adapters"
        adapters.mkdir()
        look = ("import hashlib,os,sys; print(open('value.txt').read(), open('built/out').read(), "
                "os.environ['PLACE'] == os.getcwd()); open('value.txt', 'w').write(sys.argv[1]); "
                "deps = os.environ['PYTHONPATH']\n"
                "try: open(deps + '/new', 'w'); print('written')\n"
                "except OSError: print('read-only')\n"
                "print(os.path.exists(deps + '/../../start'), sorted(os.listdir(deps + '/..')))")
        for name in ("one", "two"):
            (adapters / (name + ".py")).write_text(
                "import sys\nNAME = %r\nBIN = sys.executable\nVERSION_CMD = ['--version']\nHELP_FLAGS = []\n"
                "VERIFIED = True\nCODE = %r\n"
                "def prepare(ctx):\n    return {'argv': ['/usr/bin/python3', '-c', CODE, NAME], 'env': {}, 'files': {}}\n"
                % (name, look))
        proc, rows, out = self.do_run("one,two", tasks=self.dir / "tasks", env_extra={"BENCH_CACHE": str(self.cache)},
                                      extra=["--rerun-invalid", "0", "--adapter-path", str(adapters)])
        self.assertEqual(len(rows), 2, proc.stderr)
        texts = {name: (out / "logs" / name / "real-one-t1" / "stdout.txt").read_text() for name in ("one", "two")}
        self.assertEqual(texts["one"], "old\n said\na b c\n True\nread-only\nFalse ['lock', 'python', 'tool']\n")
        self.assertEqual(texts["one"], texts["two"])
        recorded = json.loads((out / "run.json").read_text())["start_states"]
        self.assertEqual(recorded, {"real-one": projects.start_digest(self.load())})
        # What was built belongs to the start and is not counted as work of the agent.
        self.assertEqual([row["files_changed"] for row in rows], [1, 1])


class ManifestTests(ProjectCase):
    def wrong(self):
        self.save()
        return self.load().problem()

    def test_a_manifest_says_what_is_missing(self):
        self.assertIsNone(self.wrong())
        spec = self.data["project"]
        for change, words in (({"sha256": "abc"}, "SHA-256"), ({"url": "http://host/" + COMMIT}, "https"),
                              ({"url": "https://host/main.tar.gz"}, "name the commit"),
                              ({"license": None, "other": 1}, "project needs")):
            self.data["project"] = {**spec, **change}
            self.assertIn(words, self.wrong())
        self.data["project"] = spec
        self.data["group"] = "short"
        self.assertIn("belong together", self.wrong())

    def test_a_project_needs_both_patches_and_no_repo(self):
        (self.task / "other.patch").unlink()
        self.assertIn("other.patch", self.load().problem())
        self.write("other.patch", SOLUTION)
        self.write("repo/file", "")
        self.assertIn("not both", self.load().problem())

    def test_the_tasks_with_a_folder_are_as_they_were(self):
        for task in kit.discover(TASKS):
            self.assertEqual((task.project, task.repo, task.problem()), (None, task.dir / "repo", None))

    def test_the_tasks_in_this_repository_are_complete(self):
        tasks = kit.discover(HERE.parent / "projects")
        self.assertEqual([(t.name, t.problem()) for t in tasks if t.problem()], [])
        for split in ("dev", "heldout"):
            self.assertEqual(sum(t.split == split for t in tasks), 7)
        for task in tasks:
            self.assertGreaterEqual(task.project["fixed"], "2026-09-01")
            self.assertTrue(list(task.dir.glob("LICENSE*")), "%s has no licence" % task.name)


if __name__ == "__main__":
    unittest.main()
