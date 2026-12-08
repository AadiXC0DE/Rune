"""Tests for the overhead measurement."""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import overhead  # noqa: E402


class MeasureTest(unittest.TestCase):
    def test_latency_and_overhead_come_from_the_stamps(self):
        records = [
            {"type": "start", "t_ms": 0},
            {"type": "step_start", "step": 1, "t_ms": 10},
            {"type": "tool_call", "step": 1, "t_ms": 70},
            {"type": "tool_result", "step": 1, "t_ms": 75},
            {"type": "tool_result", "step": 1, "t_ms": 80},
            {"type": "step_start", "step": 2, "t_ms": 83},
            {"type": "text_delta", "step": 2, "t_ms": 140},
            {"type": "text_delta", "step": 2, "t_ms": 150},
            {"type": "final", "t_ms": 151},
        ]
        report = overhead.measure(records)
        self.assertEqual(report["steps"], 2)
        self.assertEqual(report["first_delta_ms"], [60, 57])
        # From the last result of step 1, not the first.
        self.assertEqual(report["overhead_ms"], [3])

    def test_records_without_a_stamp_are_ignored(self):
        report = overhead.measure([{"type": "step_start", "step": 1}])
        self.assertEqual(report["steps"], 0)
        self.assertIsNone(report["median_overhead_ms"])


class ScriptedRunTest(unittest.TestCase):
    def test_a_scripted_run_reports_every_step(self):
        binary = overhead.default_binary()
        if not binary.is_file():
            self.skipTest(f"no rune binary at {binary}")
        report = overhead.scripted(binary, steps=3, delay_ms=20, timeout=120)
        self.assertEqual(report["steps"], 4)
        self.assertEqual(len(report["first_delta_ms"]), 4)
        self.assertEqual(len(report["overhead_ms"]), 3)
        # The endpoint holds every reply back, so no reply starts sooner.
        self.assertTrue(all(ms >= 20 for ms in report["first_delta_ms"]), report)
        self.assertTrue(all(ms >= 0 for ms in report["overhead_ms"]), report)


if __name__ == "__main__":
    unittest.main()
