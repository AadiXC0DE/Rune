"""A short run of nomodel.py against a built rune: the numbers that do not depend on the machine."""

import importlib.util
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import nomodel  # noqa: E402


def built_rune():
    """RUNE_BINARY, else the debug build under CARGO_TARGET_DIR or target/, or None."""
    named = os.environ.get("RUNE_BINARY")
    target = Path(os.environ.get("CARGO_TARGET_DIR") or HERE.parent / "target")
    path = Path(named) if named else target / "debug" / ("rune.exe" if os.name == "nt" else "rune")
    if not path.is_file():
        # A continuous integration run says that it has one, so nothing is skipped unseen.
        if os.environ.get("RUNE_BENCH_REQUIRED"):
            raise AssertionError("no rune binary at %s" % path)
        return None
    return str(path.resolve())


class ShortRun(unittest.TestCase):
    def setUp(self):
        self.rune = built_rune()
        if self.rune is None:
            self.skipTest("no rune binary")
        self.dir = Path(tempfile.mkdtemp(prefix="nomodel-test-")).resolve()
        self.addCleanup(nomodel.remove, self.dir)

    def test_bytes_repeat_and_a_rewrite_is_taken_back(self):
        code = nomodel.main([self.rune, "--only", "A6,A7,A8", "--rewrites", "25", "--restores", "1",
                             "--out", str(self.dir)])
        record = json.loads(next(self.dir.glob("nomodel-*.json")).read_text(encoding="utf-8"))
        self.assertEqual((code, record["failures"]), (0, []))
        rows = {row["number"]: row for row in record["rows"]}
        self.assertEqual(sorted(rows), ["A6", "A7", "A8"])
        for number in ("A6", "A7"):
            self.assertEqual(rows[number]["low"], rows[number]["high"], rows[number])
        self.assertGreater(rows["A7"]["median"], 11 * rows["A6"]["median"])
        self.assertIn("10 of 10 extend", rows["A7"]["note"])
        self.assertIn("1 of 1 exact", rows["A8"]["note"])

    def test_a_command_that_changes_nothing_is_no_restore(self):
        project = nomodel.make_project(self.dir / "project", 3)
        (project / "change.py").write_bytes(b"pass\n")
        nomodel.git(project, "add", "-A")
        nomodel.git(project, "commit", "-qm", "the command")
        with self.assertRaisesRegex(nomodel.Failed, "changed no file"):
            nomodel.take_back(nomodel.Rune(self.rune), project, nomodel.digest(project))


class Parts(unittest.TestCase):
    def test_a_busy_machine_is_named_and_a_quiet_one_is_not(self):
        load = nomodel.Load()
        load.samples = [{"before": "x", "processor": 0.02, "spread": 1.05}]
        self.assertTrue(load.verdict()[0])
        for busy in ({"processor": 0.4, "spread": 1.0}, {"processor": 0.0, "spread": 2.0}):
            load.samples.append(dict(busy, before="y"))
            usable, text = load.verdict()
            self.assertFalse(usable)
            self.assertIn("do not use the times", text)
            load.samples.pop()

    def test_the_load_and_the_memory_of_this_machine_can_be_read(self):
        self.assertTrue(0.0 <= nomodel.processor_share(0.05) <= 1.0)
        self.assertGreaterEqual(nomodel.work_spread(3), 1.0)

    def test_keys_never_reach_a_measured_program(self):
        old = dict(os.environ)
        self.addCleanup(lambda: (os.environ.clear(), os.environ.update(old)))
        os.environ.update({"ANTHROPIC_API_KEY": "secret-1", "GH_TOKEN": "secret-2", "RUNE_MODEL": "mine"})
        with tempfile.TemporaryDirectory() as home:
            text = json.dumps(nomodel.rune_env(home, "http://127.0.0.1:1/v1"))
        self.assertNotIn("secret-", text)
        self.assertNotIn("mine", text)

    def test_a_table_shows_the_spread_of_what_varies(self):
        row = {"number": "A2", "name": "Start", "program": "rune", "unit": "ms", "median": 20.4,
               "low": 18.2, "high": 1025.0, "runs": 3, "exact": False, "digits": 0, "note": "n"}
        text = nomodel.table([row, dict(row, number="A6", exact=True, low=9, high=9, median=9)])
        self.assertIn("| A2 | Start | 20 | 18 to 1,025 | ms | 3 | n |", text)
        self.assertIn("| A6 | Start | 9 | exact | ms | 3 | n |", text)

    def test_the_digest_sees_content_names_and_removed_files(self):
        with tempfile.TemporaryDirectory() as directory:
            root, seen = Path(directory), set()
            for change in (lambda: (root / "a").write_bytes(b"1"), lambda: (root / "a").write_bytes(b"2"),
                           lambda: (root / "a").rename(root / "b"), lambda: (root / "b").unlink()):
                change()
                seen.add(nomodel.digest(root))
            self.assertEqual(len(seen), 4)

    def test_only_the_standard_library_is_used(self):
        source = (HERE / "nomodel.py").read_text(encoding="utf-8")
        names = {line.split()[1].split(".")[0] for line in source.splitlines()
                 if line.strip().startswith(("import ", "from "))}
        for name in names - {"winreg"}:
            self.assertTrue(name in sys.stdlib_module_names if hasattr(sys, "stdlib_module_names")
                            else importlib.util.find_spec(name) is not None, name)


if __name__ == "__main__":
    unittest.main()
