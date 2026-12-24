"""Tests that the README's table of numbers comes from a release and nothing else.

    python3 -m unittest discover -s scripts -p 'test_readme_numbers.py'
"""

import copy
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent


def row(number, name, median, note=""):
    return {"number": number, "name": name, "program": "rune", "median": median, "note": note}


# The parts of a file of bench/nomodel.py that the script reads.
RECORD = {
    "versions": {"rune": "rune 1.2.3 (stable, 0123456789ab)"},
    "failures": [],
    "options": {"rewrites": 1000},
    "machine": {"system": "Ubuntu 24.04.1 LTS", "architecture": "x86_64"},
    "rows": [
        row("A1", "Download", 3.65), row("A1", "Installed", 8.004), row("A4", "Memory, open session, idle", 6.31),
        row("A6", "First request", 9504),
        row("A7", "Sent over ten small reads", 155036,
            "11 requests; 10 of 10 extend the one before, so a provider can cache it"),
        row("A8", "Take back a command that rewrote 1,000 files", 305,
            "5 of 5 exact to the byte; keeping the copies (--checkpoints) added 600 ms to the turn"),
    ],
}


class TableTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.readme = self.root / "README.md"
        shutil.copy(HERE.parent / "README.md", self.readme)
        self.assertEqual(self.run_script("--clear").returncode, 0)

    def run_script(self, *arguments):
        return subprocess.run([sys.executable, str(HERE / "readme-numbers.py"), "--readme", str(self.readme), *arguments],
                              capture_output=True, text=True)

    def file(self, name, **changes):
        path = self.root / name
        path.write_text(json.dumps({**copy.deepcopy(RECORD), **changes}), encoding="utf-8")
        return str(path)

    def test_a_column_for_each_system_and_out_again(self):
        empty = self.readme.read_text(encoding="utf-8")
        windows = {"system": "Windows 10.0.26300", "architecture": "AMD64"}
        files = [self.file("linux.json"), self.file("windows.json", machine=windows)]
        for _ in range(2):
            ran = self.run_script(*files)
            self.assertEqual(ran.returncode, 0, ran.stderr)
        text = self.readme.read_text(encoding="utf-8")
        self.assertEqual(text.count("| Measured on Rune 1.2.3 | Linux x86-64 | Windows 11 |"), 1)
        for cells in ("8.0 MiB | 8.0 MiB", "6.3 MiB | 6.3 MiB", "9,504 bytes | 9,504 bytes", "10 of 10 | 10 of 10",
                      "5 of 5 | 5 of 5"):
            self.assertIn(f"| {cells} |", text)
        self.assertEqual(self.run_script("--clear").returncode, 0)
        self.assertEqual(self.readme.read_text(encoding="utf-8"), empty)

    def test_what_is_no_release_is_refused(self):
        before = self.readme.read_text(encoding="utf-8")
        released = self.file("released.json")
        for reason, files in (
            ("not of a released archive", [self.file("a.json", versions={"rune": "rune 1.2.3 (dev, 0123456789ab)"})]),
            ("not of a released archive", [self.file("b.json", rows=RECORD["rows"][1:])]),
            ("holds a failure", [self.file("c.json", failures=["A8: a file was not restored exactly"])]),
            ("has no A8", [self.file("d.json", rows=RECORD["rows"][:-1])]),
            ("another number of files", [self.file("e.json", options={"rewrites": 25})]),
            ("different versions", [released, self.file("f.json", versions={"rune": "rune 1.2.4 (stable, 0)"})]),
        ):
            ran = self.run_script(*files)
            self.assertNotEqual(ran.returncode, 0, reason)
            self.assertIn(reason, ran.stderr)
        self.assertEqual(self.readme.read_text(encoding="utf-8"), before)


if __name__ == "__main__":
    unittest.main()
