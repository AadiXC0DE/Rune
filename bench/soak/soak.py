#!/usr/bin/env python3
"""A long scripted run that watches rune's memory for growth.

    python3 bench/soak/soak.py [--steps N] [--window TOKENS] [--out FILE]

A local endpoint answers from a script: each step asks for a slice of a large
file or for a command with a large output, and the context window is small, so
the run compacts again and again. While it runs, the resident memory of the
rune process is sampled twice a second. The report gives the peak, the slope
over the second half of the run (growth that compaction does not bring back is
a leak), and a verdict against the limits below.

Standard library only; works on Linux, macOS and Windows. The binary is
RUNE_BINARY, else the debug build under CARGO_TARGET_DIR or target/. The
endpoint is the one of `bench/nomodel.py`.
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Callable, Dict, List, Optional, Tuple

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "bench"))

import nomodel  # noqa: E402

# Limits the verdict holds the run to.
PEAK_LIMIT_MIB = 64.0
# Growth over the second half, in MiB per thousand steps, that counts as a leak. A turn keeps
# about 2 KiB of each call for the result it reports at its end.
SLOPE_LIMIT_MIB_PER_KSTEP = 3.0
SAMPLE_INTERVAL = 0.5
# With the default window a run of this many steps has to compact.
MIN_STEPS = 100


def binary() -> str:
    named = os.environ.get("RUNE_BINARY")
    if named:
        return str(Path(named).resolve())
    target = Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target")
    return str(target / "debug" / ("rune.exe" if os.name == "nt" else "rune"))


# --- the script --------------------------------------------------------------


def step_call(step: int, lines: int) -> dict:
    """The tool call the model makes at one step."""
    if step % 5 == 0:
        # About 20 KiB of output, above the share of a result that is kept.
        python = Path(sys.executable).as_posix()
        return {"name": "shell", "arguments": {"action": "run", "command": '"%s" big.py' % python}}
    start = (step * 37) % max(lines - 60, 1) + 1
    return {
        "name": "read_file",
        "arguments": {"path": "data.txt", "start_line": start, "line_count": 50},
    }


def script(steps: int, lines: int) -> Callable[[int], Optional[Tuple[str, dict]]]:
    """What the model asks for at each step; nothing once the steps are done."""
    def next_call(step: int) -> Optional[Tuple[str, dict]]:
        if step > steps:
            return None
        call = step_call(step, lines)
        return call["name"], call["arguments"]
    return next_call


# --- analysis ----------------------------------------------------------------


def slope(points: List[Tuple[float, float]]) -> float:
    """Least-squares slope of y over x; zero for fewer than two distinct x."""
    if len(points) < 2:
        return 0.0
    n = float(len(points))
    mean_x = sum(x for x, _ in points) / n
    mean_y = sum(y for _, y in points) / n
    spread = sum((x - mean_x) ** 2 for x, _ in points)
    if spread == 0:
        return 0.0
    return sum((x - mean_x) * (y - mean_y) for x, y in points) / spread


def analyse(samples: List[Tuple[float, int, int]], steps: int) -> Dict[str, object]:
    """Peak, second-half slope in MiB per thousand steps, and a verdict.

    Each sample is (seconds, steps answered, resident bytes)."""
    mib = [(step, rss / 1048576.0) for _, step, rss in samples]
    peak = max((value for _, value in mib), default=0.0)
    half = [point for point in mib if point[0] >= steps / 2]
    growth = slope(half) * 1000.0
    failures = []
    if peak > PEAK_LIMIT_MIB:
        failures.append("peak %.1f MiB is over %.0f MiB" % (peak, PEAK_LIMIT_MIB))
    if growth > SLOPE_LIMIT_MIB_PER_KSTEP:
        failures.append("memory grew %.2f MiB per thousand steps in the second half" % growth)
    return {"peak_mib": round(peak, 2), "second_half_mib_per_kstep": round(growth, 3),
            "samples": len(samples), "failures": failures, "passed": not failures}


# --- the run -----------------------------------------------------------------


def run(steps: int, window: int, timeout: float) -> Dict[str, object]:
    lines = 4000
    with nomodel.own_folder("rune-soak-") as root:
        workspace = root / "work"
        workspace.mkdir()
        (workspace / "big.py").write_text(
            "for i in range(100):\n    print('row %d ' % i + 'y' * 200)\n", encoding="utf-8")
        (workspace / "data.txt").write_text(
            "".join("line %05d %s\n" % (n, "z" * 90) for n in range(1, lines + 1)),
            encoding="utf-8")
        config = root / "config" / "rune"
        config.mkdir(parents=True)
        (config / "config.toml").write_text(
            "auto_upgrade = \"off\"\n[models.chat_completions]\nid = \"%s\"\n"
            "context_window = %d\n" % (nomodel.MODEL, window), encoding="utf-8")
        endpoint = nomodel.ScriptedModel(script(steps, lines))
        env = nomodel.rune_env(root, endpoint.url)
        started = time.monotonic()
        # Files rather than pipes: a pipe nobody reads until the end fills up
        # and stops the run that writes to it.
        stdout_file = open(root / "stdout.txt", "w+b")
        stderr_file = open(root / "stderr.txt", "w+b")
        process = subprocess.Popen(
            [binary(), "--permission-mode", "full-access", "--allow-unsandboxed",
             "ask", "--json", "--no-save", "Work through the data file and the commands."],
            cwd=workspace, env=env, stdin=subprocess.DEVNULL,
            stdout=stdout_file, stderr=stderr_file)
        samples: List[Tuple[float, int, int]] = []
        while process.poll() is None:
            if time.monotonic() - started > timeout:
                process.kill()
                break
            value = nomodel.memory(process)
            if value:
                samples.append((time.monotonic() - started, endpoint.steps, value[0]))
            time.sleep(SAMPLE_INTERVAL)
        process.wait()
        stdout_file.seek(0)
        stderr_file.seek(0)
        stdout, stderr = stdout_file.read(), stderr_file.read()
        stdout_file.close()
        stderr_file.close()
        endpoint.close()
        elapsed = time.monotonic() - started
        try:
            result = json.loads(stdout.decode("utf-8", "replace"))
        except ValueError:
            result = {"error": stderr.decode("utf-8", "replace")[-2000:]}
        report = analyse(samples, steps)
        report.update({
            "steps": steps, "context_window": window, "elapsed_s": round(elapsed, 1),
            "exit_code": process.returncode, "requests": endpoint.steps,
            "summaries": endpoint.summaries,
            "compactions": (result.get("counters") or {}).get("compactions", 0),
            "stop_reason": result.get("stop_reason"),
            "platform": "%s %s" % (platform.system(), platform.machine()),
            "series": [[round(t, 1), step, rss] for t, step, rss in samples[:: max(1, len(samples) // 400)]],
        })
        if process.returncode != 0:
            report["error"] = result.get("error") or stderr.decode("utf-8", "replace")[-2000:]
            report["passed"] = False
            report["failures"] = list(report["failures"]) + ["rune exited %s" % process.returncode]
        elif endpoint.steps != steps + 1:
            report["passed"] = False
            report["failures"] = list(report["failures"]) + [
                "rune made %d requests for %d steps" % (endpoint.steps, steps)]
        # A run that never made its history smaller says nothing about what that gives back.
        if steps >= MIN_STEPS and not report["compactions"]:
            report["passed"] = False
            report["failures"] = list(report["failures"]) + ["the run never compacted"]
        return report


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--steps", type=int, default=3000)
    parser.add_argument("--window", type=int, default=32000)
    parser.add_argument("--timeout", type=float, default=7200.0)
    parser.add_argument("--out", help="write the report as JSON to this file")
    args = parser.parse_args(argv)
    report = run(args.steps, args.window, args.timeout)
    text = json.dumps(report, indent=2)
    if args.out:
        Path(args.out).write_text(text + "\n", encoding="utf-8")
    summary = {key: report[key] for key in ("steps", "requests", "summaries", "compactions",
                                            "elapsed_s", "peak_mib",
                                            "second_half_mib_per_kstep", "passed", "failures")}
    print(json.dumps(summary, indent=2))
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    sys.exit(main())
