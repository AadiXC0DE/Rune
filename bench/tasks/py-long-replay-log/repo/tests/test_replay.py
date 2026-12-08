import os
import unittest

from replay import closing, replay

LOG = os.path.join(os.path.dirname(__file__), "..", "logs", "events.log")


class ReplayTests(unittest.TestCase):
    def test_simple_events(self):
        lines = [
            "2026-12-01T00:00:00Z INFO started",
            "2026-12-01T00:00:01Z EVENT seq=1 type=deposit account=A1 amount=10.25",
            "2026-12-01T00:00:02Z EVENT seq=2 type=withdrawal account=A1 amount=0.25",
        ]
        self.assertEqual(replay(lines), {"A1": 1000})

    def test_service_log(self):
        with open(LOG, encoding="utf-8") as f:
            lines = f.read().splitlines()
        self.assertEqual(replay(lines), closing(lines))
