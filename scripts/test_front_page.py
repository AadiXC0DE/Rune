"""Tests the line that says a page describes the next version.

    python3 -m unittest discover -s scripts -p 'test_front_page.py'

What the pages name is asked of a real binary in crates/rune/tests/front_page.rs.
"""

import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import front_page  # noqa: E402

FILES = [*front_page.PLACES, *front_page.ACTION, "site/docs/index.html"]
EARLY = ["README.md: `rune new`: `new` is not a command"]


class LineTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        for path in FILES:
            target = self.root / path
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(front_page.ROOT / path, target)
        front_page.release(self.root, "1.0.0")

    def lines(self):
        return {path: front_page.line_version(self.root, path) for path in front_page.PLACES}

    def test_the_line_goes_in_once_and_out_without_a_trace(self):
        without = {path: front_page.read(self.root, path) for path in front_page.PLACES}
        self.assertEqual(set(self.lines().values()), {None})
        front_page.put_line(self.root, "1.0.0")
        front_page.put_line(self.root, "1.1.0")
        self.assertEqual(set(self.lines().values()), {"1.1.0"})
        for path in front_page.PLACES:
            self.assertEqual(front_page.read(self.root, path).count("describes the next version"), 1, path)
        front_page.release(self.root, "1.2.0")
        for path, text in without.items():
            self.assertEqual(front_page.read(self.root, path), text)

    def test_a_release_waits_until_the_pages_are_about_it(self):
        front_page.write(self.root, "site/docs/index.html", "of rune 1.0.0")
        self.assertEqual(front_page.release_problems(self.root, "1.0.0"), [])
        self.assertEqual(len(front_page.release_problems(self.root, "1.1.0")), len(front_page.ACTION))
        front_page.put_line(self.root, "1.0.0")
        front_page.write(self.root, "site/docs/index.html", "of the development version")
        front_page_run = subprocess.run(
            [sys.executable, str(HERE / "front_page.py"), "--released", "1.0.0", "--root", str(self.root)],
            capture_output=True, text=True)
        self.assertEqual(front_page_run.returncode, 1)
        self.assertIn("README.md says that it describes the next version", front_page_run.stdout)
        self.assertIn("site/index.html says that it describes the next version", front_page_run.stdout)
        self.assertIn("site/docs says that it is of the development version", front_page_run.stdout)

    def test_the_line_is_wanted_while_the_pages_are_ahead_of_the_release(self):
        without = {"README.md": None, "site/index.html": None}
        right = {"README.md": "1.0.0", "site/index.html": "1.0.0"}
        self.assertEqual(len(front_page.line_problems(EARLY, without, "1.0.0", "1.0.0")), 2)
        self.assertEqual(front_page.line_problems(EARLY, right, "1.0.0", "1.0.0"), [])
        self.assertEqual(front_page.line_problems([], without, "1.0.0", "1.0.0"), [])
        # A tree with a higher number is about to be released.
        self.assertEqual(front_page.line_problems(EARLY, without, "1.9.0", "1.10.0"), [])
        # After a release a line that was left names an old one.
        self.assertEqual(len(front_page.line_problems([], right, "1.1.0", "1.1.0")), 2)


class HelpTests(unittest.TestCase):
    def test_both_ways_help_was_ever_written_are_read(self):
        """The pages are held to the latest release too, which may be the older way."""
        listed = {"undo": " [preview|confirm]", "goal": " [--judge] [objective]", "quit": ""}
        edge = ("\x1b[2K\x1b[J/undo [preview|confirm]   restore files\n/goal [--judge] [objective]\n"
                "                        set the objective\n/quit                   leave\n")
        set_in = ("First steps\n  /undo                  take files back\n\n  /undo [preview|confirm]  restore files\n"
                  "  /goal [--judge] [objective]\n                         set the objective\n  /quit    leave\n")
        self.assertEqual(front_page.listed_in_help(edge), listed)
        self.assertEqual(front_page.listed_in_help(set_in), listed)
        self.assertEqual(front_page.listed_in_help("a path such as /tmp/x\n"), {})


if __name__ == "__main__":
    unittest.main()
