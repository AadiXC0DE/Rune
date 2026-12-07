#!/usr/bin/env python3
"""Measures how long Rune takes between model steps, and how soon a reply starts.

Runs `rune ask --jsonl` and reads the `t_ms` stamp on its records:

- first delta: from a step's `step_start` to the first text, reasoning or tool
  call record of that step, which is the model's latency as Rune sees it;
- overhead: from the last `tool_result` of a step to the next `step_start`,
  which is the harness's own time between a tool finishing and the next
  request being built and sent.

With no provider options it serves a scripted endpoint itself: `--steps` tool
steps that each read a file, then a final answer, every reply held back by
`--delay-ms`, so the latency is known and the overhead is Rune's alone. With
`--live`, the provider settings come from the environment (`RUNE_PROVIDER`,
`RUNE_MODEL`, a key) and the prompt from `--prompt`.

`--max-overhead-ms N` exits 1 when the median overhead is above N.
"""

from __future__ import annotations

import argparse
import json
import os
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, Dict, List, Optional

ROOT = Path(__file__).resolve().parents[2]


def default_binary() -> Path:
    name = "rune.exe" if sys.platform == "win32" else "rune"
    return ROOT / "target" / "debug" / name


class Scripted:
    """A chat completions endpoint: `steps` file reads, then an answer."""

    def __init__(self, steps: int, delay_ms: int):
        self.steps = steps
        self.delay = delay_ms / 1000.0
        self.requests = 0
        script = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_: Any) -> None:
                pass

            def do_POST(self) -> None:  # noqa: N802 - the server's method name
                length = int(self.headers.get("content-length", "0"))
                self.rfile.read(length)
                index = script.requests
                script.requests += 1
                time.sleep(script.delay)
                body = script.reply(index)
                self.send_response(200)
                self.send_header("content-type", "text/event-stream")
                self.send_header("content-length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self._server.serve_forever, daemon=True).start()

    @property
    def base_url(self) -> str:
        host, port = self._server.server_address[:2]
        return f"http://{host}:{port}/v1"

    def reply(self, index: int) -> bytes:
        def chunk(delta: Dict[str, Any], finish: Optional[str] = None) -> str:
            event = {"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
            return "data: " + json.dumps(event) + "\n\n"

        if index < self.steps:
            call = {
                "index": 0,
                "id": f"call_{index}",
                "type": "function",
                "function": {
                    "name": "read_file",
                    "arguments": json.dumps({"path": f"file_{index}.txt"}),
                },
            }
            parts = [chunk({"role": "assistant"}), chunk({"tool_calls": [call]}),
                     chunk({}, "tool_calls")]
        else:
            parts = [chunk({"role": "assistant"}), chunk({"content": "Read them all."}),
                     chunk({}, "stop")]
        usage = {"choices": [], "usage": {"prompt_tokens": 100, "completion_tokens": 5}}
        parts.append("data: " + json.dumps(usage) + "\n\n")
        parts.append("data: [DONE]\n\n")
        return "".join(parts).encode()

    def close(self) -> None:
        self._server.shutdown()
        self._server.server_close()


def measure(records: List[Dict[str, Any]]) -> Dict[str, Any]:
    """Per-step first-delta latency and between-step overhead, in milliseconds."""
    starts: Dict[int, int] = {}
    first: Dict[int, int] = {}
    last_result: Dict[int, int] = {}
    for record in records:
        kind = record.get("type")
        step = record.get("step")
        at = record.get("t_ms")
        if step is None or at is None:
            continue
        if kind == "step_start":
            starts.setdefault(step, at)
        elif kind in ("text_delta", "reasoning", "tool_call"):
            first.setdefault(step, at)
        elif kind == "tool_result":
            last_result[step] = at
    latency = [first[step] - starts[step] for step in sorted(first) if step in starts]
    overhead = [
        starts[step + 1] - last_result[step]
        for step in sorted(last_result)
        if step + 1 in starts
    ]
    return {
        "steps": len(starts),
        "first_delta_ms": latency,
        "overhead_ms": overhead,
        "median_first_delta_ms": statistics.median(latency) if latency else None,
        "median_overhead_ms": statistics.median(overhead) if overhead else None,
    }


def run(binary: Path, env: Dict[str, str], prompt: str, cwd: Path, timeout: int) -> List[Dict[str, Any]]:
    result = subprocess.run(
        [str(binary), "ask", "--jsonl", "--no-save", prompt],
        cwd=cwd,
        env=env,
        capture_output=True,
        timeout=timeout,
        check=False,
    )
    records = []
    for line in result.stdout.decode("utf-8", "replace").splitlines():
        line = line.strip()
        if line.startswith("{"):
            records.append(json.loads(line))
    if result.returncode != 0:
        raise RuntimeError(
            f"rune exited {result.returncode}: {result.stderr.decode('utf-8', 'replace')[-2000:]}"
        )
    return records


def base_env(home: Path) -> Dict[str, str]:
    env = {
        "RUNE_HOME": str(home / "state"),
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(home / "config"),
        "PATH": os.environ.get("PATH", ""),
    }
    for name in ("SYSTEMROOT", "SystemRoot", "TEMP", "TMP", "USERPROFILE", "APPDATA",
                 "LOCALAPPDATA"):
        if name in os.environ:
            env[name] = os.environ[name]
    return env


def scripted(binary: Path, steps: int, delay_ms: int, timeout: int) -> Dict[str, Any]:
    endpoint = Scripted(steps, delay_ms)
    try:
        with tempfile.TemporaryDirectory() as raw:
            home = Path(raw)
            work = home / "work"
            work.mkdir()
            for index in range(steps):
                (work / f"file_{index}.txt").write_text(f"line {index}\n", encoding="utf-8")
            env = base_env(home)
            env.update({
                "RUNE_PROVIDER": "chat_completions",
                "RUNE_BASE_URL": endpoint.base_url,
                "RUNE_MODEL": "scripted",
                "RUNE_API_KEY_ENV": "RUNE_OVERHEAD_KEY",
                "RUNE_OVERHEAD_KEY": "scripted",
            })
            records = run(binary, env, "Read every file_N.txt in turn.", work, timeout)
    finally:
        endpoint.close()
    report = measure(records)
    report["delay_ms"] = delay_ms
    return report


def live(binary: Path, prompt: str, timeout: int) -> Dict[str, Any]:
    with tempfile.TemporaryDirectory() as raw:
        work = Path(raw)
        env = dict(os.environ)
        return measure(run(binary, env, prompt, work, timeout))


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--binary", type=Path, help="defaults to RUNE_BINARY, else the debug build")
    parser.add_argument("--steps", type=int, default=5)
    parser.add_argument("--delay-ms", type=int, default=50)
    parser.add_argument("--live", action="store_true")
    parser.add_argument("--prompt", default="List the files here, then say done.")
    parser.add_argument("--timeout", type=int, default=120)
    parser.add_argument("--max-overhead-ms", type=float)
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args(argv)
    named = os.environ.get("RUNE_BINARY")
    binary = args.binary or (Path(named) if named else default_binary())
    if not binary.is_file():
        print(f"no rune binary at {binary}; build it or pass --binary", file=sys.stderr)
        return 2
    report = live(binary, args.prompt, args.timeout) if args.live else scripted(
        binary, args.steps, args.delay_ms, args.timeout)
    if args.json:
        print(json.dumps(report, indent=2))
    else:
        print(f"steps                {report['steps']}")
        print(f"first delta (ms)     median {report['median_first_delta_ms']}  all {report['first_delta_ms']}")
        print(f"overhead (ms)        median {report['median_overhead_ms']}  all {report['overhead_ms']}")
    limit = args.max_overhead_ms
    median = report["median_overhead_ms"]
    if limit is not None and median is not None and median > limit:
        print(f"median overhead {median} ms is above {limit} ms", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
