import contextlib
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import ab  # noqa: E402
import adapters.rune as rune_adapter  # noqa: E402
import wall  # noqa: E402

RUNE = Path(os.environ.get("RUNE_BINARY") or HERE.parent.parent / "target" / "release" / "rune")
TASKS = HERE / "testdata" / "tasks"


class DecideCase(unittest.TestCase):
    def test_decide_adopts_cheaper_and_not_worse(self):
        self.assertEqual(ab.decide(0.0, -2.0, 2.0, -0.08, None), (True, "not worse and cheaper"))

    def test_decide_keeps_when_interval_reaches_minus_three(self):
        self.assertEqual(ab.decide(0.0, -3.0, 3.0, -0.5, -0.5), (False, "pass rate may be lower"))

    def test_decide_adopts_better(self):
        self.assertEqual(ab.decide(4.0, 0.5, 7.0, 0.0, 0.0), (True, "better"))

    def test_decide_keeps_when_nothing_changes(self):
        self.assertEqual(
            ab.decide(0.0, -1.0, 1.0, 0.0, None), (False, "not shown cheaper and not worse")
        )


class VariantCase(unittest.TestCase):
    def test_variant_merge_overrides_env_and_inserts_flags(self):
        prepared = {
            "argv": ["/bin/rune", "--permission-mode", "full-access", "ask", "--", "p"],
            "env": {"RUNE_MODEL": "m", "KEEP": "1"},
            "files": {},
        }
        variant = {
            "env": {"RUNE_MODEL": "other", "RUNE_TOOL_TEXT": "{home}/text.json"},
            "flags": ["--effort", "low"],
            "files": {"text.json": "{}"},
        }
        merged = ab.merge(prepared, variant, "/tmp/home")
        self.assertEqual(merged["argv"][:3], ["/bin/rune", "--effort", "low"])
        self.assertEqual(merged["argv"][3:], prepared["argv"][1:])
        self.assertEqual(merged["env"]["RUNE_MODEL"], "other")
        self.assertEqual(merged["env"]["KEEP"], "1")
        self.assertEqual(merged["env"]["RUNE_TOOL_TEXT"], "/tmp/home/text.json")
        self.assertEqual(merged["files"], {"text.json": "{}"})
        self.assertEqual(prepared["env"]["RUNE_MODEL"], "m", "the input is not changed")

    def test_a_variant_names_the_models_of_its_subagents(self):
        variant = ab.load_variant("readers-haiku")
        self.assertEqual(variant["models"], [variant["env"]["RUNE_CHILD_MODEL"]])
        self.assertEqual(ab.variant_adapter("r", variant, rune_adapter, "rune").ALSO_MODELS, variant["models"])
        self.assertEqual(ab.load_variant("control")["models"], [])

    def test_unknown_variant_key_is_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            Path(tmp, "odd.json").write_text(json.dumps({"envs": {}}), encoding="utf-8")
            with self.assertRaises(ab.VariantError) as caught:
                ab.load_variant("odd", tmp)
            self.assertIn("unknown key envs", str(caught.exception))
            with self.assertRaises(ab.VariantError) as caught:
                ab.load_variant("absent", tmp)
            self.assertIn("no variant file bench/kit/variants/absent.json", str(caught.exception))


SAMPLE = HERE / "testdata" / "ab" / "results.jsonl"


def run_report(*args):
    out, err = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        code = ab.main(["report", str(SAMPLE), "--resamples", "1000"] + list(args))
    return code, out.getvalue(), err.getvalue()


class ReportCase(unittest.TestCase):
    def test_json_has_every_metric_the_rerun_and_the_noise_floor(self):
        code, out, _err = run_report("--json")
        self.assertEqual(code, 0)
        data = json.loads(out)
        self.assertEqual(data["schema"], "rune-kit-ab/1")
        self.assertEqual((data["control"], data["rerun"]), ("rune@control", "rune@control.rerun"))
        self.assertEqual(data["noise_floor"]["runs"], 36)
        comps = {c["candidate"]: c for c in data["comparisons"]}
        self.assertEqual(set(comps), {"rune@lean", "rune@control.rerun"})
        self.assertTrue(comps["rune@control.rerun"]["noise_check"])
        lean = {m["metric"]: m for m in comps["rune@lean"]["metrics"]}
        self.assertEqual(set(lean), {"pass_rate", "cost", "input_tokens", "output_tokens", "steps",
                                     "wall_time", "cache_read_share"})
        self.assertEqual(lean["cost"]["verdict"], "better")
        self.assertEqual(lean["cost"]["tasks"], 12)
        self.assertEqual(lean["pass_rate"]["margin"], 0.05)
        for m in comps["rune@control.rerun"]["metrics"]:
            self.assertNotIn(m["verdict"], ("better", "worse"), m["metric"])

    def test_text_report_and_margin_and_json_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp, "ab.json")
            code, out, _err = run_report("--baseline", "control", "--margin", "50",
                                         "--json", str(path))
            self.assertEqual(code, 0)
            self.assertEqual(json.loads(path.read_text())["margin_pts"], 50.0)
        self.assertIn("## Paired comparison against rune@control", out)
        self.assertIn("| cost | $0.0171 |", out)
        self.assertIn("Noise floor, rune@control.rerun against rune@control", out)

    def test_unknown_arm_is_refused(self):
        code, _out, err = run_report("--baseline", "nope")
        self.assertEqual(code, 2)
        self.assertIn("no arm nope", err)

    def test_control_flag_is_accepted_by_the_run_parser(self):
        args = ab.build_parser().parse_args(["--variants", "a,b", "--control", "--margin", "3"])
        self.assertTrue(args.control)
        self.assertEqual(args.margin, 3.0)


@unittest.skipIf(os.name == "nt" or not RUNE.is_file(), "needs Linux or macOS and a build of rune")
class DryRunCase(unittest.TestCase):
    def test_the_paid_command_with_dry_run_added_goes_over_anthropics_api(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp, "out")
            done = subprocess.run(
                [sys.executable, str(HERE / "ab.py"), "--variants", "control", "--control", "--tasks", str(TASKS),
                 "--split", "all", "--trials", "2", "--model", "claude-haiku-5-5", "--effort", "medium",
                 "--upstream-anthropic", "https://api.anthropic.com", "--key-env", "NO_SUCH_KEY",
                 "--max-cost", "1", "--rune-bin", str(RUNE), "--out", str(out), "--dry-run"],
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=600)
            self.assertEqual(done.returncode, 0, done.stderr.decode() + done.stdout.decode())
            self.assertIn("the fake provider's bill agree", done.stdout.decode())
            rows = [json.loads(line) for line in (out / "results.jsonl").read_text().splitlines()]
            self.assertEqual(len(rows), 8)
            for row in rows:
                # The fake asks for three commands, which solve the task, and then answers; Rune
                # may ask once more whether it checked its change.
                self.assertEqual(row["status"], "pass", row)
                self.assertEqual(row["walled"], wall.problem() is None)
                self.assertGreaterEqual(row["requests"], 4)
                self.assertEqual(row["efforts"], {"medium": row["requests"]})
                self.assertGreater(row["cached_tokens"], 0)
                self.assertGreater(row["cache_write_tokens"], 0)
                self.assertGreaterEqual(row["cost_cold_usd"], row["cost_usd"])
            sent = [json.loads(line) for line in next(
                (out / "logs" / "rune@control").glob("*/requests.jsonl")).read_text().splitlines()]
            self.assertIn("/anthropic/v1/messages", {r["path"] for r in sent})
            self.assertIn("Noise floor, rune@control.rerun against rune@control: 0 of 4", (out / "ab.md").read_text())

    def test_dry_run_two_variants_writes_rows_and_a_decision(self):
        with tempfile.TemporaryDirectory() as tmp:
            variants = Path(tmp, "variants")
            variants.mkdir()
            (variants / "control.json").write_text("{}", encoding="utf-8")
            (variants / "no-note.json").write_text(
                json.dumps({"description": "No run note.", "env": {"RUNE_EXPERIMENT": "run_note=off"}}),
                encoding="utf-8",
            )
            out = Path(tmp, "out")
            done = subprocess.run(
                [sys.executable, str(HERE / "ab.py"), "--variants", "control,no-note",
                 "--variants-dir", str(variants), "--tasks", str(TASKS), "--split", "all",
                 "--trials", "1", "--dry-run", "--out", str(out), "--rune-bin", str(RUNE)],
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=600,
            )
            self.assertEqual(done.returncode, 0, done.stderr.decode())
            rows = [json.loads(line) for line in (out / "results.jsonl").read_text().splitlines()]
            self.assertEqual({r["harness"] for r in rows}, {"rune@control", "rune@no-note"})
            self.assertTrue((out / "decision.md").is_file())
            self.assertIn("candidate rune@no-note against rune@control", done.stdout.decode())
            logs = list((out / "logs" / "rune@no-note").glob("*/stdout.txt"))
            self.assertTrue(logs)
            for log in logs:
                self.assertIn('"experiment":"run_note=off"', log.read_text())


if __name__ == "__main__":
    unittest.main()


class VerdictDecision(unittest.TestCase):
    def metrics(self, **verdicts):
        return [{"metric": name, "verdict": value} for name, value in verdicts.items()]

    def test_a_tested_saving_with_a_non_inferior_pass_rate_is_adopted(self):
        adopt, reason = ab.verdict_decision(self.metrics(pass_rate="non-inferior", cost="better"))
        self.assertTrue(adopt)
        self.assertIn("cost", reason)

    def test_an_untested_saving_is_not_adopted(self):
        adopt, reason = ab.verdict_decision(self.metrics(pass_rate="unresolved", cost="better"))
        self.assertFalse(adopt)
        self.assertIn("unresolved", reason)

    def test_a_lower_pass_rate_keeps_the_control_whatever_it_saves(self):
        adopt, _ = ab.verdict_decision(self.metrics(pass_rate="worse", cost="better"))
        self.assertFalse(adopt)

    def test_a_higher_pass_rate_is_adopted(self):
        adopt, _ = ab.verdict_decision(self.metrics(pass_rate="better", cost="unresolved"))
        self.assertTrue(adopt)

    def test_a_dearer_candidate_says_so(self):
        adopt, reason = ab.verdict_decision(self.metrics(pass_rate="equivalent", cost="worse"))
        self.assertFalse(adopt)
        self.assertIn("cost shown higher", reason)
