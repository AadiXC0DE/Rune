"""Tests for the soak's analysis and its scripted endpoint; no rune run."""

from __future__ import annotations

import json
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


class Endpoint(unittest.TestCase):
    def setUp(self):
        self.endpoint = soak.Endpoint(steps=2, lines=100)

    def tearDown(self):
        self.endpoint.close()

    def frames(self, text):
        return [json.loads(line[6:]) for line in text.splitlines()
                if line.startswith("data: {")]

    def test_steps_then_an_answer_and_summaries_on_request(self):
        tools = {"tools": [{"type": "function"}], "messages": [{"role": "user", "content": "go"}]}
        first = self.frames(self.endpoint.answer(tools, 400))
        self.assertIn("tool_calls", first[1]["choices"][0]["delta"])
        summary = self.frames(self.endpoint.answer(
            {"tools": [{}], "messages": [{"role": "user", "content":
             "Write a checkpoint of the conversation above. Use exactly these headings"}]}, 400))
        text = summary[1]["choices"][0]["delta"]["content"]
        self.assertGreaterEqual(len(text), 200)
        self.assertIn("## Next steps", text)
        self.assertEqual(self.endpoint.summaries, 1)
        self.endpoint.answer(tools, 400)
        done = self.frames(self.endpoint.answer(tools, 400))
        self.assertEqual(done[1]["choices"][0]["delta"]["content"], "Done.")


if __name__ == "__main__":
    unittest.main()
