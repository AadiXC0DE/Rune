"""Tests for the soak: its analysis, its script, and a short run when there is a binary."""

from __future__ import annotations

import os
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import soak  # noqa: E402

MIB = 1048576


class Analysis(unittest.TestCase):
    def test_slope_of_a_line_and_of_a_flat_series(self):
        self.assertAlmostEqual(soak.slope([(0, 1.0), (1, 3.0), (2, 5.0)]), 2.0)
        self.assertEqual(soak.slope([(0, 4.0), (1, 4.0)]), 0.0)
        self.assertEqual(soak.slope([(3, 4.0)]), 0.0)

    def test_a_flat_run_under_the_peak_passes(self):
        samples = [(t * 0.5, t * 10, 20 * MIB + (t % 3) * 1024) for t in range(200)]
        report = soak.analyse(samples, 2000)
        self.assertTrue(report["passed"], report)
        self.assertLess(report["second_half_mib_per_kstep"], 0.1)

    def test_growth_in_the_second_half_fails(self):
        # 4 MiB per thousand steps, every step.
        samples = [(t, step, int(20 * MIB + step * 4 * MIB / 1000)) for t, step in
                   enumerate(range(0, 3000, 10))]
        report = soak.analyse(samples, 3000)
        self.assertFalse(report["passed"])
        self.assertTrue(any("grew" in failure for failure in report["failures"]), report)

    def test_a_high_peak_fails(self):
        report = soak.analyse([(0, 0, 10 * MIB), (1, 10, 80 * MIB)], 20)
        self.assertFalse(report["passed"])
        self.assertTrue(any("peak" in failure for failure in report["failures"]), report)


class Script(unittest.TestCase):
    def test_reads_and_commands_until_the_steps_are_done(self):
        script = soak.script(steps=5, lines=100)
        calls = [script(step) for step in range(1, 7)]
        self.assertEqual([call and call[0] for call in calls],
                         ["read_file"] * 4 + ["shell"] + [None])


class ShortSoak(unittest.TestCase):
    def test_two_hundred_steps_with_compaction(self):
        """The soak itself, short: a change to how Rune asks for a summary must show here."""
        if not Path(soak.binary()).is_file():
            if os.environ.get("RUNE_BENCH_REQUIRED"):
                self.fail("no rune binary at %s" % soak.binary())
            self.skipTest("no rune binary at %s" % soak.binary())
        report = soak.run(steps=200, window=32000, timeout=900.0)
        # So short a run is still warming up, so its slope says nothing: only the peak is held.
        failures = [text for text in report["failures"] if "grew" not in text]
        self.assertEqual(failures, [], report.get("error"))
        self.assertEqual((report["exit_code"], report["requests"]), (0, 201))
        self.assertGreaterEqual(report["compactions"], 1)
        self.assertEqual(report["summaries"], report["compactions"])


if __name__ == "__main__":
    unittest.main()
