"""Tests the recorder of the first fix: the terminal it draws, the waiting it cuts, and a
whole session of a built rune with a scripted model.

    cargo build -p rune
    python3 -m unittest discover -s scripts -p 'test_record_first_fix.py'

The session needs Linux or macOS and the debug build (or RUNE_BINARY), the pictures Pillow.
RUNE_RECORDER_REQUIRED=1 makes a missing one a failure.
"""

import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
SCRIPT = HERE / "record-first-fix.py"
loaded = importlib.util.spec_from_file_location("record_first_fix", SCRIPT)
recorder = importlib.util.module_from_spec(loaded)
loaded.loader.exec_module(recorder)

BEGIN, END = "\x1b[?2026h", "\x1b[?2026l"


def missing(what):
    if os.environ.get("RUNE_RECORDER_REQUIRED"):
        raise AssertionError(what)
    raise unittest.SkipTest(what)


class ScreenTests(unittest.TestCase):
    def test_text_cursor_and_erasing(self):
        screen = recorder.Screen(10, 3)
        screen.feed("one\r\ntwo\r\nthree\r\nfour")
        self.assertEqual(screen.text(), "two\nthree\nfour")
        screen.feed("\x1b[2A\r\x1b[KTWO\x1b[B\x1b[3G\x1b[J!")
        self.assertEqual(screen.text(), "TWO\nth!")
        screen.feed("\x1b]0;rune · idle\x07")
        self.assertTrue(screen.title.endswith("idle"))

    def test_a_turn_that_is_over_at_once_is_seen(self):
        screen = recorder.Screen(60, 3)
        screen.feed("\x1b]2;rune · working\x1b\\\x1b]2;rune · idle\x1b\\")
        self.assertTrue(screen.turn_since(0))
        before = len(screen.titles)
        screen.feed("nothing spent yet\r\n")
        self.assertFalse(screen.turn_since(before))
        screen.feed("  12 in · 3 out · $0.000015 · 21ms\r\n")
        self.assertTrue(screen.turn_since(before))

    def test_colors(self):
        screen = recorder.Screen(4, 1)
        screen.feed("\x1b[1;32ma\x1b[0;38;5;196mb\x1b[48;2;1;2;3mc\x1b[md")
        styles = [cell[1] for cell in screen.cells[0]]
        self.assertEqual(styles[0], (recorder.PALETTE[2], recorder.GROUND, True, False))
        self.assertEqual(styles[1][0], "#ff0000")
        self.assertEqual(styles[2][1], "#010203")
        self.assertEqual(styles[3], recorder.PLAIN)

    def test_a_sequence_cut_in_two_is_read_whole(self):
        screen = recorder.Screen(10, 1)
        self.assertEqual(screen.feed(BEGIN + "a\x1b[3"), [])
        self.assertEqual(len(screen.feed("1mb" + END)), 1)
        self.assertEqual(screen.text(), "ab")


class WaitingTests(unittest.TestCase):
    def test_only_waiting_is_cut(self):
        def frame(when, *rows):
            return [when, BEGIN + "\x1b[H" + "".join(f"{row}\x1b[K\r\n" for row in rows) + END]

        events = [frame(0.0, "> ")]
        events += [frame(1.0 + second, "⠋ thinking %ds" % second) for second in range(30)]
        events += [frame(31.0, "read bill.py"), frame(33.5, "changed bill.py"), frame(34.0, "done")]
        shown = recorder.moments({"columns": 40, "rows": 4, "begins": 0, "events": events}, 0.8)
        texts = ["".join(cell[0] for cell in cells[0]).strip() for (cells, _), _ in shown]
        self.assertEqual([text for text in texts if "thinking" not in text],
                         [">", "read bill.py", "changed bill.py", "done"])
        waiting = sum(stays for text, (_, stays) in zip(texts, shown) if "thinking" in text)
        self.assertAlmostEqual(waiting, 0.8)
        self.assertLessEqual(max(stays for _, stays in shown), 0.8)


class SessionTest(unittest.TestCase):
    def built(self):
        target = Path(os.environ.get("CARGO_TARGET_DIR") or HERE.parent / "target")
        binary = Path(os.environ.get("RUNE_BINARY") or target / "debug/rune")
        if os.name == "nt":
            self.skipTest("recording needs Linux or macOS")
        if not binary.is_file():
            missing(f"no rune binary at {binary}")
        return binary

    def test_a_provider_is_used_with_its_key_and_a_limit(self):
        """The way a real model is recorded, answered by a server of this machine."""
        sys.path.insert(0, str(HERE.parent / "bindings/python/tests"))
        from scripted_provider import ScriptedProvider

        binary = self.built()
        with tempfile.TemporaryDirectory() as folder:
            command = [sys.executable, str(SCRIPT), str(binary), "--provider", "mistral", "--record-only", "--out", folder]
            environment = {name: value for name, value in os.environ.items() if name != "MISTRAL_API_KEY"}
            ran = subprocess.run(command, env=environment, capture_output=True, text=True, timeout=600)
            self.assertEqual((ran.returncode, ran.stderr), (1, "record-first-fix: export MISTRAL_API_KEY first\n"))
            # One that changes nothing leaves the test failing, and no recording.
            server = ScriptedProvider([{"text": "I would change `split`."}])
            self.addCleanup(server.close)
            environment.update(MISTRAL_API_KEY="fixture-key", RUNE_BASE_URL=server.base_url)
            ran = subprocess.run(command, env=environment, capture_output=True, text=True, timeout=600)
            self.assertEqual(ran.returncode, 1)
            self.assertIn("the test still fails", ran.stderr)
            self.assertEqual(os.listdir(folder), [])
            server = ScriptedProvider(recorder.SCRIPT)
            self.addCleanup(server.close)
            environment["RUNE_BASE_URL"] = server.base_url
            ran = subprocess.run(command, env=environment, capture_output=True, text=True, timeout=600)
            self.assertEqual(ran.returncode, 0, ran.stdout + ran.stderr)
            recording = json.loads((Path(folder) / "first-fix.json").read_text(encoding="utf-8"))
            self.assertEqual((recording["scripted"], recording["address"]), (False, server.base_url))
            typed = "".join(data for _, data in recording["events"][:recording["begins"]])
            self.assertIn("$0.10", typed)
            self.assertNotIn("fixture-key", json.dumps(recording))

    def test_a_scripted_session_is_recorded_and_drawn(self):
        binary = self.built()
        with tempfile.TemporaryDirectory() as folder:
            out = Path(folder)
            ran = subprocess.run([sys.executable, str(SCRIPT), str(binary), "--record-only", "--out", folder],
                                 capture_output=True, text=True, timeout=600)
            self.assertEqual(ran.returncode, 0, ran.stdout + ran.stderr)
            recording = json.loads((out / "first-fix.json").read_text(encoding="utf-8"))
            self.assertTrue(recording["scripted"])
            screen = recorder.Screen()
            for _, data in recording["events"]:
                screen.feed(data)
            # The words of a row stand in a column, with room between them.
            said = " ".join(screen.text().split())
            for text in ("fix the failing test", "read bill.py", "edited bill.py", "All three tests pass."):
                self.assertIn(text, said)
            try:
                from PIL import Image
            except ImportError:
                missing("Pillow is not installed")
            ran = subprocess.run([sys.executable, str(SCRIPT), "--draw", str(out / "first-fix.json"), "--out", folder],
                                 capture_output=True, text=True, timeout=600)
            self.assertEqual(ran.returncode, 0, ran.stdout + ran.stderr)
            with Image.open(out / "first-fix.gif") as picture:
                self.assertGreater(picture.n_frames, 10)
            self.assertLess((out / "first-fix.gif").stat().st_size, 2_000_000)


if __name__ == "__main__":
    unittest.main()
