#!/usr/bin/env python3
"""Compare Rune variants on the suite and decide whether each candidate is adopted.

  ab.py --variants control,CANDIDATE [--control] ... --out DIR
  ab.py --variants control --control ... --out DIR     (only how much equal runs differ)
  ab.py report RESULTS... [--baseline ARM] [--rerun ARM] [--margin PTS] [--json [PATH]]

Each variant is a file in variants/: environment, extra global flags and files
written into the run's home. The first variant is the control. Variants run as
separate harness rows (rune@<name>) through the normal runner, so trials, tasks
and variants interleave the same way harnesses do. `report` prints, for every
metric, the arm means, the paired per-task delta with its interval, the
permutation p and a verdict (see stats.py).
"""

import argparse
import copy
import json
import os
import sys
import types
from datetime import datetime, timezone
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import kit  # noqa: E402
import obstacles  # noqa: E402
import report  # noqa: E402
import run  # noqa: E402
import stats  # noqa: E402

VARIANTS = HERE / "variants"
RERUN = run.RERUN
AB_SCHEMA = "rune-kit-ab/1"
VARIANT_KEYS = {"description", "env", "flags", "files", "models"}
LOG_HEADER = (
    "| date (UTC) | control | candidate | split | trials | model | pass@1 c -> k | CI "
    "| input change | cost change | decision |\n"
    "|---|---|---|---|---|---|---|---|---|---|---|\n"
)


class VariantError(Exception):
    """A variant file that is missing or malformed."""


def load_variant(name, directory=VARIANTS):
    path = Path(directory) / (name + ".json")
    if not path.is_file():
        raise VariantError("error: no variant file bench/kit/variants/%s.json" % name)
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except ValueError as err:
        raise VariantError("error: variant %s is not JSON: %s" % (name, err))
    if not isinstance(data, dict):
        raise VariantError("error: variant %s must be an object" % name)
    unknown = sorted(set(data) - VARIANT_KEYS)
    if unknown:
        raise VariantError("error: variant %s has unknown key %s" % (name, unknown[0]))
    env = data.get("env", {})
    flags = data.get("flags", [])
    files = data.get("files", {})
    if not (isinstance(env, dict) and all(isinstance(v, str) for v in env.values())):
        raise VariantError("error: variant %s: env must map names to strings" % name)
    if not (isinstance(flags, list) and all(isinstance(f, str) for f in flags)):
        raise VariantError("error: variant %s: flags must be a list of strings" % name)
    if not (isinstance(files, dict) and all(isinstance(v, str) for v in files.values())):
        raise VariantError("error: variant %s: files must map paths to strings" % name)
    models = data.get("models", [])
    if not (isinstance(models, list) and all(isinstance(m, str) for m in models)):
        raise VariantError("error: variant %s: models must be a list of strings" % name)
    return {"description": data.get("description", ""), "env": env, "flags": flags, "files": files, "models": models}


def merge(prepared, variant, home):
    """What the Rune adapter prepared, with the variant applied: env entries
    override, flags go right after the binary, files are added."""
    out = copy.deepcopy(prepared)

    def sub(text):
        return text.replace("{home}", str(home))

    out.setdefault("env", {})
    out.setdefault("files", {})
    for name, value in variant.get("env", {}).items():
        out["env"][name] = sub(value)
    flags = [sub(flag) for flag in variant.get("flags", [])]
    out["argv"] = list(out["argv"][:1]) + flags + list(out["argv"][1:])
    for rel, text in variant.get("files", {}).items():
        out["files"][sub(rel)] = text
    return out


def variant_adapter(name, variant, base, rune_bin):
    """An adapter module for one variant, built on the Rune adapter."""
    module = types.SimpleNamespace(
        NAME="rune@" + name,
        # Two variants that change the same things send the same requests, such as the control
        # and its rerun: the runner keeps their runs of one task apart.
        SAME_AS="rune " + json.dumps([variant[k] for k in ("env", "flags", "files")], sort_keys=True),
        BIN=base.BIN,
        VERSION_CMD=base.VERSION_CMD,
        HELP_CMD=getattr(base, "HELP_CMD", ["--help"]),
        HELP_EXTRA_CMDS=getattr(base, "HELP_EXTRA_CMDS", []),
        HELP_FLAGS=base.HELP_FLAGS,
        DIALECTS=base.DIALECTS,
        SETS_EFFORT=base.SETS_EFFORT,
        WALL=base.WALL,
        CONTINUES=base.CONTINUES,
        VERIFIED=getattr(base, "VERIFIED", True),
        ALSO_MODELS=variant.get("models", []),
    )
    binary = os.path.abspath(rune_bin)

    def find_bin():
        return ([binary], "") if os.path.isfile(binary) else None

    def prepare(ctx):
        return merge(base.prepare(ctx), variant, ctx["home"])

    module.find_bin = find_bin
    module.prepare = prepare
    return module


def decide(diff, lo, hi, input_change, cost_change):
    """(adopt, reason) for a candidate. diff, lo and hi are percentage points of
    pass@1 against the control; the changes are fractions, None when unknown."""
    cheaper = any(change is not None and change <= -0.05 for change in (input_change, cost_change))
    if lo > -3.0 and cheaper:
        return True, "not worse and cheaper"
    if lo > 0.0:
        return True, "better"
    if lo <= -3.0:
        return False, "pass rate may be lower"
    return False, "not shown cheaper and not worse"


COST_METRICS = ("cost", "input_tokens")


def verdict_decision(metrics):
    """(adopt, reason) from the paired verdicts of one comparison.

    A candidate is adopted only on a tested result: a pass rate shown better,
    or a cost or input-token saving shown better with the pass rate shown
    non-inferior or equivalent. Anything short of that is unresolved, which
    keeps the control and says that more tasks or trials are needed.
    """
    verdicts = {m["metric"]: m["verdict"] for m in metrics}
    passing = verdicts.get("pass_rate")
    if passing == "worse":
        return False, "pass rate shown lower"
    if passing == "better":
        return True, "pass rate shown higher"
    cheaper = [name for name in COST_METRICS if verdicts.get(name) == "better"]
    dearer = [name for name in COST_METRICS if verdicts.get(name) == "worse"]
    if cheaper and passing in ("non-inferior", "equivalent"):
        return True, "%s shown lower, pass rate non-inferior" % " and ".join(
            name.replace("_", " ") for name in cheaper)
    if dearer:
        return False, "%s shown higher" % " and ".join(name.replace("_", " ") for name in dearer)
    return False, "unresolved: run more tasks or trials"


def change(candidate, control):
    if candidate is None or not control:
        return None
    return candidate / control - 1


def fmt_change(value):
    return "n/a" if value is None else "%+.1f%%" % (value * 100)


def fmt_number(value):
    if value is None:
        return "n/a"
    return "%.0f" % value if float(value).is_integer() else "%.4f" % value


def decision_block(control, candidate, stats, pair):
    """The decision text for one candidate, and the values behind it."""
    c, k = stats[control], stats[candidate]
    diff = (pair["difference"] or 0.0) * 100
    lo, hi = [v * 100 for v in pair["ci95"]] if pair.get("ci95") else (diff, diff)
    input_change = change(k["median_input_tokens"], c["median_input_tokens"])
    cost_change = change(k["cost_per_solved"], c["cost_per_solved"])
    adopt, reason = decide(diff, lo, hi, input_change, cost_change)
    text = "\n".join([
        "candidate %s against %s" % (candidate, control),
        "  pass@1          %.1f%% -> %.1f%%   paired diff %+.1f pts, 95%% CI [%+.1f, %+.1f], McNemar p=%.3f"
        % ((c["pass_at_1"] or 0.0) * 100, (k["pass_at_1"] or 0.0) * 100, diff, lo, hi,
           pair.get("mcnemar_p", 1.0)),
        "  input tokens    median %s -> %s (%s)"
        % (fmt_number(c["median_input_tokens"]), fmt_number(k["median_input_tokens"]),
           fmt_change(input_change)),
        "  cost per solved %s -> %s (%s)"
        % (fmt_number(c["cost_per_solved"]), fmt_number(k["cost_per_solved"]), fmt_change(cost_change)),
        "  quick look      %s (%s); the paired verdicts below decide"
        % ("adopt" if adopt else "keep control", reason),
    ])
    values = {"lo": lo, "hi": hi, "input_change": input_change, "cost_change": cost_change,
              "adopt": adopt, "reason": reason,
              "pass": ((c["pass_at_1"] or 0.0) * 100, (k["pass_at_1"] or 0.0) * 100)}
    return text + "\n", values


def append_log(path, control, candidate, args, values):
    path = Path(path)
    new = not path.is_file()
    with open(str(path), "a", encoding="utf-8") as log:
        if new:
            log.write(LOG_HEADER)
        log.write("| %s | %s | %s | %s | %d | %s | %.1f%% -> %.1f%% | [%+.1f, %+.1f] | %s | %s | %s |\n" % (
            datetime.now(timezone.utc).strftime("%Y-%m-%d %H:%M"), control, candidate, args.split,
            args.trials, args.model, values["pass"][0], values["pass"][1], values["lo"], values["hi"],
            fmt_change(values["input_change"]), fmt_change(values["cost_change"]),
            ("ADOPT, " if values["adopt"] else "KEEP, ") + values["reason"],
        ))


def _cache_share(row):
    cached, total = row.get("cached_tokens"), row.get("input_tokens")
    if cached is None or not total:
        return None
    return cached / total


# (key, label, direction, kind, value of one run). A share's margin is in
# percentage points; an amount's margin is a fraction of the control mean.
METRICS = [
    ("pass_rate", "pass rate", stats.HIGHER, "share", lambda r: 1.0 if r["passed"] else 0.0),
    # From a cold start, so that it does not matter which arm came first. Older results have
    # only the cost as it was charged.
    ("cost", "cost", stats.LOWER, "usd", lambda r: report.cold_cost(r)),
    ("input_tokens", "input tokens", stats.LOWER, "count", lambda r: r.get("input_tokens")),
    ("output_tokens", "output tokens", stats.LOWER, "count", lambda r: r.get("output_tokens")),
    ("steps", "steps", stats.LOWER, "steps", lambda r: r.get("requests")),
    ("wall_time", "wall time", stats.LOWER, "secs",
     lambda r: r["wall_ms"] / 1000.0 if r.get("wall_ms") is not None else None),
    ("cache_read_share", "cache-read share", stats.HIGHER, "share", _cache_share),
    # Only runs at an obstacle that stands have it.
    ("calls_after_evidence", "calls after the evidence", stats.LOWER, "steps",
     lambda r: r.get("calls_after_evidence")),
    # Only conversations have these two.
    ("messages_passed", "messages passed", stats.HIGHER, "share",
     lambda r: r["messages_passed"] / r["messages_checked"] if r.get("messages_checked") else None),
    ("rules_kept", "rules kept", stats.HIGHER, "share",
     lambda r: r["rules_kept"] / len(r["rules"]) if r.get("rules") else None),
]


def arm_values(rows, value):
    """task -> trial values of one arm, in trial order."""
    out = {}
    for r in sorted(rows, key=lambda r: (r["task"], r["trial"])):
        out.setdefault(r["task"], []).append(value(r))
    return out


def outcomes(rows):
    return {(r["task"], r["trial"]): bool(r["passed"]) for r in rows}


def compare_arms(control_rows, candidate_rows, margin, rel_margin, resamples, seed):
    metrics = []
    for key, label, direction, kind, value in METRICS:
        a, b = arm_values(control_rows, value), arm_values(candidate_rows, value)
        if not any(v is not None for vs in a.values() for v in vs):
            continue
        if not any(v is not None for vs in b.values() for v in vs):
            continue
        result = stats.compare(
            a, b, direction,
            margin=margin if kind == "share" else None,
            rel_margin=None if kind == "share" else rel_margin,
            resamples=resamples, seed=seed,
        )
        result.update({"metric": key, "label": label, "kind": kind})
        metrics.append(result)
    return metrics


def resolve_arm(name, arms):
    if name is None or name in arms:
        return name
    if "rune@" + name in arms:
        return "rune@" + name
    return None


def analyse(rows, control, rerun=None, margin=0.05, rel_margin=0.05,
            resamples=stats.RESAMPLES, seed=stats.SEED):
    """The paired comparison of every other arm against the control, the control
    rerun against the control as a noise check, and the pass/fail flip rates."""
    grouped = {}
    for r in rows:
        grouped.setdefault(r["harness"], []).append(r)
    base = grouped[control]
    out = {
        "schema": AB_SCHEMA, "control": control, "rerun": rerun,
        "margin_pts": margin * 100, "rel_margin_pct": rel_margin * 100,
        "alpha": stats.ALPHA, "seed": seed, "resamples": resamples,
        "noise_floor": None, "comparisons": [],
    }
    if rerun is not None:
        out["noise_floor"] = stats.flips(outcomes(base), outcomes(grouped[rerun]))
    others = [h for h in grouped if h != control and h != rerun]
    if rerun is not None:
        others.append(rerun)
    for arm in others:
        out["comparisons"].append({
            "candidate": arm,
            "noise_check": arm == rerun,
            "flips": stats.flips(outcomes(base), outcomes(grouped[arm])),
            "metrics": compare_arms(base, grouped[arm], margin, rel_margin, resamples, seed),
        })
    return out


def _fmt(kind, value):
    if value is None:
        return "n/a"
    if kind == "share":
        return "%.1f%%" % (value * 100)
    if kind == "usd":
        return report.usd(value)
    if kind == "count":
        return "{:,.0f}".format(value)
    if kind == "secs":
        return "%.1f s" % value
    return "%.2f" % value


def _fmt_delta(kind, value):
    if value is None:
        return "n/a"
    if kind == "share":
        return "%+.1f pts" % (value * 100)
    if kind == "usd":
        return ("-" if value < 0 else "+") + report.usd(abs(value))
    if kind == "count":
        return "{:+,.0f}".format(value)
    if kind == "secs":
        return "%+.1f s" % value
    return "%+.2f" % value


def _fmt_flips(f):
    if not f or not f["runs"]:
        return "no paired runs"
    return "%d of %d paired runs (%.1f%%), %d of %d tasks" % (
        f["flips"], f["runs"], f["rate"] * 100, f["tasks_flipped"], f["tasks"])


def render(data):
    """The analysis as Markdown: one table per comparison and the flip rates."""
    out = ["## Paired comparison against %s" % data["control"], ""]
    out.append("- Unit: the task. Delta is the mean over tasks of (candidate trial mean minus "
               "control trial mean); 95%% interval from a task-then-trial bootstrap (%d resamples, "
               "seed %d); p from a paired sign-flip permutation test."
               % (data["resamples"], data["seed"]))
    out.append("- Margins: %.1f pts for pass rate and cache-read share, %.1f%% of the control mean "
               "for the rest. better or worse needs p < %.2f and a 95%% interval that excludes "
               "zero; equivalent and non-inferior use the 90%% interval against the margin."
               % (data["margin_pts"], data["rel_margin_pct"], data["alpha"]))
    if data["noise_floor"] is not None:
        out.append("- Noise floor, %s against %s: %s."
                   % (data["rerun"], data["control"], _fmt_flips(data["noise_floor"])))
    else:
        out.append("- Noise floor: not measured; run with --control to rerun the control.")
    out.append("")
    head = ["Metric", "Control", "Candidate", "Delta", "95% CI", "Change", "p", "Verdict"]
    for comp in data["comparisons"]:
        title = comp["candidate"]
        if comp["noise_check"]:
            title += " (rerun of the control: a better or worse here is a false alarm)"
        metrics = comp["metrics"]
        tasks = metrics[0]["tasks"] if metrics else 0
        out.append("### %s" % title)
        out.append("")
        out.append("- Tasks paired: %d. Pass/fail flips against the control: %s."
                   % (tasks, _fmt_flips(comp["flips"])))
        out.append("")
        body = []
        for m in metrics:
            ci = m["ci95"]
            body.append([
                m["label"], _fmt(m["kind"], m["mean_control"]), _fmt(m["kind"], m["mean_candidate"]),
                _fmt_delta(m["kind"], m["delta"]),
                "n/a" if ci is None else "%s to %s" % (_fmt_delta(m["kind"], ci[0]),
                                                        _fmt_delta(m["kind"], ci[1])),
                "n/a" if m["relative"] is None or m["kind"] == "share"
                else "%+.1f%%" % (m["relative"] * 100),
                report.pvalue(m["p"]), m["verdict"],
            ])
        out += [report.table(head, body), ""]
        if not comp["noise_check"]:
            adopt, reason = verdict_decision(metrics)
            out += ["Decision: %s (%s)." % ("ADOPT" if adopt else "KEEP CONTROL", reason), ""]
    return "\n".join(out)


def build_report_parser():
    p = argparse.ArgumentParser(prog="ab.py report",
                                description="Paired comparison of the arms in result files.")
    p.add_argument("results", nargs="+")
    p.add_argument("--baseline", help="the control arm (default: rune@control, else the first arm)")
    p.add_argument("--rerun", help="the control's rerun arm (default: <baseline>%s if present)" % RERUN)
    add_stat_options(p)
    p.add_argument("--json", nargs="?", const="-", metavar="PATH",
                   help="write the analysis as JSON to PATH, or to stdout instead of the text")
    return p


def add_stat_options(p):
    p.add_argument("--margin", type=float, default=5.0,
                   help="margin in percentage points for pass rate and cache-read share")
    p.add_argument("--rel-margin", type=float, default=5.0,
                   help="margin for amounts, in percent of the control mean")
    p.add_argument("--resamples", type=int, default=stats.RESAMPLES)
    p.add_argument("--seed", type=int, default=stats.SEED)


def run_analysis(rows, control, rerun, args):
    return analyse(rows, control, rerun, args.margin / 100.0, args.rel_margin / 100.0,
                   args.resamples, args.seed)


def cmd_report(argv):
    args = build_report_parser().parse_args(argv)
    rows = report.load_rows(args.results)
    arms = []
    for r in rows:
        if r["harness"] not in arms:
            arms.append(r["harness"])
    if len(arms) < 2:
        print("ab.py report: need at least two arms, found %d" % len(arms), file=sys.stderr)
        return 2
    if args.baseline:
        control = resolve_arm(args.baseline, arms)
    else:
        control = "rune@control" if "rune@control" in arms else arms[0]
    if control is None:
        print("ab.py report: no arm %s in the results" % args.baseline, file=sys.stderr)
        return 2
    if args.rerun:
        rerun = resolve_arm(args.rerun, arms)
        if rerun is None or rerun == control:
            print("ab.py report: no rerun arm %s in the results" % args.rerun, file=sys.stderr)
            return 2
    else:
        rerun = control + RERUN if control + RERUN in arms else None
    data = run_analysis(rows, control, rerun, args)
    text = json.dumps(data, indent=2, ensure_ascii=False) + "\n"
    if args.json == "-":
        sys.stdout.write(text)
        return 0
    if args.json:
        Path(args.json).write_text(text, encoding="utf-8")
    print(render(data))
    return 0


def build_parser():
    p = argparse.ArgumentParser(prog="ab.py", description="Compare Rune variants.")
    p.add_argument("--variants", required=True)
    p.add_argument("--tasks", default=str(HERE.parent / "tasks"))
    p.add_argument("--split", choices=["dev", "heldout", "all"], default="dev")
    p.add_argument("--group", help="comma-separated task groups: %s" % ", ".join(kit.GROUPS))
    p.add_argument("--trials", type=int, default=1)
    p.add_argument("--model")
    p.add_argument("--effort", choices=run.meter.EFFORTS)
    p.add_argument("--upstream")
    p.add_argument("--upstream-anthropic")
    p.add_argument("--key-env")
    p.add_argument("--session-header")
    p.add_argument("--out")
    p.add_argument("--only")
    p.add_argument("--max-cost", type=float)
    p.add_argument("--max-run-cost", type=float)
    p.add_argument("--window", type=int)
    p.add_argument("--jobs", type=int, default=1)
    p.add_argument("--order-seed", type=int, default=run.ORDER_SEED)
    p.add_argument("--gap-s", type=float)
    p.add_argument("--rune-bin", default=str(HERE.parent.parent / "target" / "release" / "rune"))
    p.add_argument("--resume", action="store_true")
    p.add_argument("--dry-run", action="store_true")
    p.add_argument("--no-wall", action="store_true")
    p.add_argument("--skip-missing", action="store_true")
    p.add_argument("--log")
    p.add_argument("--control", action="store_true",
                   help="also run the control a second time, as rune@<control>%s, to measure "
                        "the noise floor" % RERUN)
    add_stat_options(p)
    p.add_argument("--variants-dir", default=str(VARIANTS), help=argparse.SUPPRESS)
    return p


def main(argv=None):
    argv = list(sys.argv[1:] if argv is None else argv)
    if argv and argv[0] == "report":
        return cmd_report(argv[1:])
    parser = build_parser()
    args = parser.parse_args(argv)
    names = run.split_names(args.variants)
    if len(names) + args.control < 2:
        print("ab.py: give at least two variants, the control first, or one with --control", file=sys.stderr)
        return 2
    if len(set(names)) != len(names):
        print("ab.py: variant names must be unique", file=sys.stderr)
        return 2
    if any(name.endswith(RERUN) for name in names):
        print("ab.py: a variant name may not end in %s" % RERUN, file=sys.stderr)
        return 2
    try:
        variants = {name: load_variant(name, args.variants_dir) for name in names}
    except VariantError as err:
        print(str(err), file=sys.stderr)
        return 2
    groups = run.groups_of(args, parser.error)
    tasks = kit.discover(args.tasks, run.split_names(args.only), args.split, groups)
    if len(tasks) < 2:
        print("ab.py: need at least 2 tasks for a paired interval", file=sys.stderr)
        return 2

    run_args = run.build_parser().parse_args(["--tasks", args.tasks])
    for key in ("split", "group", "trials", "model", "effort", "upstream", "upstream_anthropic", "key_env",
                "session_header", "out",
                "only", "max_cost", "max_run_cost", "jobs", "order_seed", "gap_s", "rune_bin", "resume",
                "dry_run", "no_wall", "skip_missing", "window"):
        setattr(run_args, key, getattr(args, key))
    adapters = run.Adapters([])
    base = adapters.load("rune")
    modules = [variant_adapter(name, variants[name], base, args.rune_bin) for name in names]
    arms = list(names)
    if args.control:
        arms.append(names[0] + RERUN)
        modules.append(variant_adapter(arms[-1], variants[names[0]], base, args.rune_bin))
    code, out = run.run_suite(run_args, modules, adapters, parser.error)
    if code != 0:
        return code

    out = Path(out)
    results = out / "results.jsonl"
    rows = report.load_rows([str(results)])
    labels = ["rune@" + name for name in names]
    for name, label in zip(arms, ["rune@" + arm for arm in arms]):
        mine = [r for r in rows if r["harness"] == label]
        if mine and all(r["harness_exit"] == 1 and r["requests"] == 0 for r in mine):
            print("variant %s: every run failed before its first request; see %s"
                  % (name, out / "logs" / label), file=sys.stderr)
            return 3

    control = labels[0]
    _rows, data, md = report.build([str(results)], control, 20261110, 10000)
    (out / "report.md").write_text(md, encoding="utf-8")
    (out / "report.json").write_text(json.dumps(data, indent=2, ensure_ascii=False) + "\n",
                                     encoding="utf-8")
    by_harness = {s["harness"]: s for s in data["harnesses"]}
    pairs = {p["harness"]: p for p in data["paired"]}
    blocks = []
    for label in labels[1:]:
        if label not in by_harness or control not in by_harness or label not in pairs:
            continue
        text, values = decision_block(control, label, by_harness, pairs[label])
        blocks.append(text)
        print(text)
        if args.log:
            append_log(args.log, control, label, args, values)
    rerun = control + RERUN if args.control else None
    if rerun is not None and not any(r["harness"] == rerun for r in rows):
        rerun = None
    if any(r["harness"] == control for r in rows):
        analysis = run_analysis(rows, control, rerun, args)
        text = render(analysis)
        print(text)
        blocks.append(text)
        (out / "ab.json").write_text(json.dumps(analysis, indent=2, ensure_ascii=False) + "\n",
                                     encoding="utf-8")
        (out / "ab.md").write_text(text + "\n", encoding="utf-8")
    met = obstacles.rows_of(out)
    if met:
        text = "## At the obstacles\n\n" + obstacles.table(met) + "\n"
        print(text)
        blocks.append(text)
        (out / "read-by-hand.md").write_text(obstacles.sheet(out, met), encoding="utf-8")
    with open(str(out / "decision.md"), "a", encoding="utf-8") as decision:
        decision.write("\n".join(blocks))
    return 0


if __name__ == "__main__":
    sys.exit(main())
