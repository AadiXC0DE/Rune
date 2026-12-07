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
RUNE_BINARY, else the debug build under CARGO_TARGET_DIR or target/.
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Callable, Dict, List, Optional, Tuple

ROOT = Path(__file__).resolve().parents[2]

# Limits the verdict holds the run to.
PEAK_LIMIT_MIB = 64.0
# Growth over the second half, in MiB per thousand steps, that counts as a leak.
SLOPE_LIMIT_MIB_PER_KSTEP = 2.0
SAMPLE_INTERVAL = 0.5


def binary() -> str:
    named = os.environ.get("RUNE_BINARY")
    if named:
        return str(Path(named).resolve())
    target = Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target")
    return str(target / "debug" / ("rune.exe" if os.name == "nt" else "rune"))


# --- the scripted endpoint ---------------------------------------------------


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


def chunk(delta: dict, finish: Optional[str] = None, usage: Optional[dict] = None) -> str:
    body = {"id": "soak", "object": "chat.completion.chunk", "model": "soak",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
    if usage is not None:
        body["usage"] = usage
    return "data: %s\n\n" % json.dumps(body)


class Endpoint:
    """Answers each request: a tool call per step, text for a summary, then done."""

    def __init__(self, steps: int, lines: int):
        self.steps = steps
        self.lines = lines
        self.calls = 0
        self.summaries = 0
        self.lock = threading.Lock()
        endpoint = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_POST(self):  # noqa: N802
                length = int(self.headers.get("content-length", "0"))
                raw = self.rfile.read(length)
                body = json.loads(raw or b"{}")
                payload = endpoint.answer(body, len(raw)).encode("utf-8")
                self.send_response(200)
                self.send_header("content-type", "text/event-stream")
                self.send_header("content-length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def do_GET(self):  # noqa: N802
                self.send_response(404)
                self.send_header("content-length", "0")
                self.end_headers()

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    @property
    def base_url(self) -> str:
        host, port = self.server.server_address[:2]
        return "http://%s:%d/v1" % (host, port)

    def answer(self, body: dict, size: int) -> str:
        usage = {"prompt_tokens": size // 4, "completion_tokens": 20,
                 "total_tokens": size // 4 + 20}
        start = chunk({"role": "assistant"})
        # The summarizer asks for a checkpoint in sections.
        messages = body.get("messages") or [{}]
        last = json.dumps(messages[-1]).lower()
        if "checkpoint" in last and ("headings" in last or "summary" in last):
            with self.lock:
                self.summaries += 1
            text = ("## Goal\n- work through data.txt and the commands\n## Constraints\n- none\n"
                    "## Decisions\n- none\n## State\n### Done\n- earlier slices were read\n"
                    "### In progress\n- the next slice\n### Blocked\n- none\n## Next steps\n"
                    "- keep reading\n## Files that matter\n- data.txt\n## Facts to keep\n- none")
            return start + chunk({"content": text}) + chunk({}, "stop", usage) + "data: [DONE]\n\n"
        with self.lock:
            self.calls += 1
            step = self.calls
        if step > self.steps:
            return start + chunk({"content": "Done."}) + chunk({}, "stop", usage) + "data: [DONE]\n\n"
        call = step_call(step, self.lines)
        frame = chunk({"tool_calls": [{"index": 0, "id": "call_%d" % step, "type": "function",
                                        "function": {"name": call["name"],
                                                     "arguments": json.dumps(call["arguments"])}}]})
        return start + frame + chunk({}, "tool_calls", usage) + "data: [DONE]\n\n"

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()


# --- memory sampling ---------------------------------------------------------


def rss_reader(process: subprocess.Popen) -> Callable[[], Optional[int]]:
    """A function returning the process's resident memory in bytes, or None."""
    if sys.platform.startswith("linux"):
        def linux() -> Optional[int]:
            try:
                for line in Path("/proc/%d/status" % process.pid).read_text().splitlines():
                    if line.startswith("VmRSS:"):
                        return int(line.split()[1]) * 1024
            except OSError:
                return None
            return None
        return linux
    if sys.platform == "darwin":
        def mac() -> Optional[int]:
            out = subprocess.run(["ps", "-o", "rss=", "-p", str(process.pid)],
                                 capture_output=True, text=True, check=False).stdout.strip()
            return int(out) * 1024 if out.isdigit() else None
        return mac
    import ctypes
    from ctypes import wintypes

    class Counters(ctypes.Structure):
        _fields_ = [("cb", wintypes.DWORD), ("PageFaultCount", wintypes.DWORD),
                    ("PeakWorkingSetSize", ctypes.c_size_t), ("WorkingSetSize", ctypes.c_size_t),
                    ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
                    ("QuotaPagedPoolUsage", ctypes.c_size_t),
                    ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
                    ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
                    ("PagefileUsage", ctypes.c_size_t), ("PeakPagefileUsage", ctypes.c_size_t)]

    psapi = ctypes.WinDLL("psapi")
    handle = int(process._handle)  # type: ignore[attr-defined]

    def windows() -> Optional[int]:
        counters = Counters()
        counters.cb = ctypes.sizeof(Counters)
        if psapi.GetProcessMemoryInfo(wintypes.HANDLE(handle), ctypes.byref(counters),
                                      counters.cb):
            return int(counters.WorkingSetSize)
        return None
    return windows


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
    with tempfile.TemporaryDirectory(prefix="rune-soak-") as directory:
        root = Path(directory)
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
            "auto_upgrade = \"off\"\n[models.chat_completions]\nid = \"soak\"\n"
            "context_window = %d\n" % window, encoding="utf-8")
        endpoint = Endpoint(steps, lines)
        env = {key: value for key, value in os.environ.items() if not key.startswith("RUNE_")}
        env.update({
            "HOME": str(root), "USERPROFILE": str(root),
            "XDG_CONFIG_HOME": str(root / "config"), "XDG_DATA_HOME": str(root / "data"),
            "XDG_STATE_HOME": str(root / "state-xdg"), "RUNE_HOME": str(root / "state"),
            "RUNE_PROVIDER": "chat_completions", "RUNE_BASE_URL": endpoint.base_url,
            "RUNE_MODEL": "soak", "RUNE_API_KEY_ENV": "RUNE_SOAK_KEY", "RUNE_SOAK_KEY": "soak",
            "RUNE_RELEASES_API": "http://127.0.0.1:9/none",
        })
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
        read = rss_reader(process)
        samples: List[Tuple[float, int, int]] = []
        while process.poll() is None:
            if time.monotonic() - started > timeout:
                process.kill()
                break
            value = read()
            if value:
                samples.append((time.monotonic() - started, endpoint.calls, value))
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
            "exit_code": process.returncode, "requests": endpoint.calls,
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
