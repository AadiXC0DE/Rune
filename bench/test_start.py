"""The start meter answers a program as a terminal does, and counts what it says it counts."""

import sys
import tempfile
import unittest
from pathlib import Path

try:
    import start
except ImportError as missing:  # No pseudo terminals on Windows.
    raise unittest.SkipTest(str(missing)) from missing


def answers(asked):
    return b"".join(answer(found) for question, answer in start.QUESTIONS for found in question.finditer(asked))


class Start(unittest.TestCase):
    def test_a_program_that_asks_its_terminal_gets_an_answer(self):
        for asked, said in [(b"\x1b[c", b"\x1b[?62;22c"), (b"\x1b[?2026$p", b"\x1b[?2026;2$y"),
                            (b"\x1b]11;?\x07", b"\x1b]11;rgb:1010/1010/1010\x1b\\"),
                            (b"\x1b]4;3;?\x1b\\", b"\x1b]4;3;rgb:8080/8080/8080\x1b\\"),
                            (b"\x1b_Gi=31,s=1,a=q;AA\x1b\\", b"\x1b_Gi=31;EINVAL\x1b\\")]:
            self.assertEqual(answers(asked), said)
        self.assertEqual(answers(b"\x1b[31mred\x1b[0m"), b"")

    def test_what_is_on_the_screen_is_text_and_no_escape(self):
        self.assertEqual(start.ESCAPES.sub(b"", b"\x1b]0;title\x07\x1b[1;31m Ask \x1b[0many\x1bP+q41\x1b\\"), b"Askany")

    def test_a_file_with_two_names_is_counted_once(self):
        with tempfile.TemporaryDirectory() as folder:
            Path(folder, "one").write_bytes(b"x" * 1000)
            Path(folder, "two").hardlink_to(Path(folder, "one"))
            Path(folder, "link").symlink_to("one")
            self.assertLess(start.bytes_of(folder), 1100)

    @unittest.skipUnless(sys.platform == "linux", "reads /proc")
    def test_a_session_is_timed_to_the_named_text_and_its_children_are_weighed(self):
        program = ("import subprocess,sys,time;print('starting up, one moment please',flush=True);time.sleep(.4);"
                   "p=subprocess.Popen([sys.executable,'-c','x=bytearray(40<<20);import time;time.sleep(60)']);"
                   "print('ready',flush=True);time.sleep(60)")
        with tempfile.TemporaryDirectory() as home:
            first, held, screen = start.session([sys.executable, "-c", program], home, 1.5, b"ready")
        self.assertGreater(first, 400)
        self.assertGreater(held, 40 << 20)
        self.assertIn(b"starting up", screen)


if __name__ == "__main__":
    unittest.main()
