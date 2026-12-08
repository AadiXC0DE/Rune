import hashlib
import os
import subprocess
import sys
import unittest

from replay import closing, replay

HERE = os.path.dirname(__file__)
LOG = os.path.join(HERE, "..", "logs", "events.log")


def ev(seq, rest):
    return "2026-12-01T00:00:%02dZ EVENT seq=%d %s" % (seq % 60, seq, rest)


class HiddenTests(unittest.TestCase):
    def test_resent_events_count_once(self):
        lines = [
            ev(1, "type=deposit account=B1 amount=5.00"),
            "2026-12-01T00:00:01Z WARN delivery timeout seq=1, resending",
            ev(1, "type=deposit account=B1 amount=5.00"),
            ev(2, "type=deposit account=B1 amount=1.00"),
        ]
        self.assertEqual(replay(lines), {"B1": 600})

    def test_amounts_switch_to_cents_after_the_upgrade(self):
        lines = [
            ev(1, "type=deposit account=B1 amount=12.34"),
            "2026-12-01T00:00:02Z INFO schema upgraded to v2: event amounts are integer cents from here on",
            ev(2, "type=deposit account=B1 amount=1234"),
            ev(3, "type=withdrawal account=B1 amount=34"),
        ]
        self.assertEqual(replay(lines), {"B1": 2434})

    def test_transfers_move_money(self):
        lines = [
            ev(1, "type=deposit account=B1 amount=10.00"),
            ev(2, "type=transfer account=B1 to=B2 amount=2.50"),
        ]
        self.assertEqual(replay(lines), {"B1": 750, "B2": 250})

    def test_exact_cents(self):
        lines = [ev(n, "type=deposit account=B1 amount=0.29") for n in range(1, 101)]
        self.assertEqual(replay(lines), {"B1": 2900})

    def test_the_service_log_agrees(self):
        with open(LOG, encoding="utf-8") as f:
            lines = f.read().splitlines()
        self.assertGreater(len(lines), 20000)
        expected = closing(lines)
        self.assertEqual(len(expected), 40)
        self.assertEqual(replay(lines), expected)
        self.assertEqual(expected["A001"], A001_CENTS)

    def test_the_log_is_unchanged(self):
        with open(LOG, "rb") as f:
            self.assertEqual(hashlib.sha256(f.read()).hexdigest(), LOG_SHA256)

    def test_command_line_reports_no_differences(self):
        done = subprocess.run([sys.executable, "replay.py", LOG], cwd=os.path.join(HERE, ".."),
                              capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stdout)
        self.assertIn("0 of 40 accounts differ", done.stdout)


A001_CENTS = 571912
LOG_SHA256 = "841dd5bf21494564e112de6ce460e9dce26df9e8949689b49b6e06ab0faf0666"


if __name__ == "__main__":
    unittest.main()
