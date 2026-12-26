#!/usr/bin/env python3
"""How large a coding agent is, how fast it is there, and what it holds while it waits.

    python3 bench/start.py rune=/path/to/rune other="node /path/to/other.js"

For each `name=command`: the bytes on disk (the program, and with `name+=folder` whatever else it
needs), the time of `--version`, the time until a new terminal session shows its first screen, and
the memory of all its processes five seconds later. `name@=text` says what is on that screen, for a
program that writes something else before it; without it the first twenty characters count. No model is asked and no key is needed: each
agent gets a home folder of its own, empty at a warm-up run that is not counted and kept after it,
so what is measured is every start but the first, of somebody who has not signed in. Linux only,
standard library only.
"""

import argparse
import fcntl
import json
import os
import pty
import re
import select
import shlex
import shutil
import signal
import statistics
import struct
import subprocess
import sys
import tempfile
import termios
import time
from pathlib import Path

ESCAPES = re.compile(rb"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[P_^][^\x1b]*\x1b\\|\x1b\[[0-?]*[ -/]*[@-~]|\x1b.|[\x00-\x20\x7f]")
# What a program may ask its terminal at the start, and what a modern one answers. Without the
# answers some wait for seconds, which no real terminal makes them do.
QUESTIONS = [
    (re.compile(rb"\x1b\[0?c"), lambda _: b"\x1b[?62;22c"),
    (re.compile(rb"\x1b\[>0?c"), lambda _: b"\x1b[>1;10;0c"),
    (re.compile(rb"\x1b\[6n"), lambda _: b"\x1b[1;1R"),
    (re.compile(rb"\x1b\[\?u"), lambda _: b"\x1b[?0u"),
    (re.compile(rb"\x1b\[>0?q"), lambda _: b"\x1bP>|terminal 1.0\x1b\\"),
    (re.compile(rb"\x1b\[14t"), lambda _: b"\x1b[4;800;1200t"),
    (re.compile(rb"\x1b\[16t"), lambda _: b"\x1b[6;20;10t"),
    (re.compile(rb"\x1b\[18t"), lambda _: b"\x1b[8;40;120t"),
    (re.compile(rb"\x1b\[\?(\d+)\$p"), lambda found: b"\x1b[?" + found[1] + b";2$y"),
    (re.compile(rb"\x1b\]4;(\d+);\?(?:\x07|\x1b\\)"), lambda found: b"\x1b]4;" + found[1] + b";rgb:8080/8080/8080\x1b\\"),
    (re.compile(rb"\x1b\](1\d);\?(?:\x07|\x1b\\)"), lambda found: b"\x1b]" + found[1] + b";rgb:1010/1010/1010\x1b\\"),
    (re.compile(rb"\x1bP\+q[0-9a-fA-F;]*\x1b\\"), lambda _: b"\x1bP0+r\x1b\\"),
    (re.compile(rb"\x1b_Gi=(\d+)[^\x1b]*a=q[^\x1b]*\x1b\\"), lambda found: b"\x1b_Gi=" + found[1] + b";EINVAL\x1b\\"),
]


def environment(home):
    keep = {name: os.environ[name] for name in ("PATH", "USER", "LOGNAME", "SHELL") if name in os.environ}
    return keep | {"HOME": str(home), "TERM": "xterm-256color", "COLORTERM": "truecolor", "LANG": "C.UTF-8"}


def bytes_of(path):
    """The size of a file or of a folder, each file once and links not followed."""
    path = Path(path).resolve()
    if path.is_file():
        return path.stat().st_size
    seen = {}
    for folder, _, names in os.walk(path):
        for name in names:
            info = os.lstat(os.path.join(folder, name))
            seen[(info.st_dev, info.st_ino)] = info.st_size
    return sum(seen.values())


def tree(root):
    """A process and everything it started."""
    children = {}
    for entry in os.listdir("/proc"):
        if entry.isdigit():
            try:
                parent = int(Path(f"/proc/{entry}/stat").read_text().rpartition(")")[2].split()[1])
            except (OSError, ValueError, IndexError):
                continue
            children.setdefault(parent, []).append(int(entry))
    found, todo = [], [root]
    while todo:
        pid = todo.pop()
        found.append(pid)
        todo += children.get(pid, [])
    return found


def memory(root):
    """Memory of the tree in bytes; what processes share is divided among them."""
    total = 0
    for pid in tree(root):
        try:
            text = Path(f"/proc/{pid}/smaps_rollup").read_text()
        except OSError:
            continue
        total += int(re.search(r"^Pss:\s+(\d+)", text, re.M)[1]) * 1024
    return total


def version_ms(command, home):
    started = time.monotonic()
    done = subprocess.run([*command, "--version"], env=environment(home), cwd=home,
                          stdin=subprocess.DEVNULL, capture_output=True, timeout=60)
    took = (time.monotonic() - started) * 1000
    if done.returncode:
        raise SystemExit(f"{command[0]} --version ended with {done.returncode}")
    return took, (done.stdout or done.stderr).decode(errors="replace").strip().splitlines()[0]


def session(command, home, wait, text, keep=False):
    """Milliseconds until the first screen, and the memory `wait` seconds later."""
    project = Path(home, "project")
    if not project.exists():
        project.mkdir()
        (project / "README.md").write_text("# project\n")
        subprocess.run(["git", "init", "-q", str(project)], check=True)
    outer, inner = pty.openpty()
    fcntl.ioctl(inner, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))

    def terminal():
        os.setsid()
        fcntl.ioctl(0, termios.TIOCSCTTY, 0)

    started = time.monotonic()
    child = subprocess.Popen(command, stdin=inner, stdout=inner, stderr=inner, cwd=project,
                             env=environment(home), preexec_fn=terminal)
    os.close(inner)
    output, first, held = b"", None, None
    try:
        while time.monotonic() - started < 60:
            ready, _, _ = select.select([outer], [], [], 0.05)
            if ready:
                try:
                    piece = os.read(outer, 65536)
                except OSError:
                    break
                asked = sorted((found.start(), answer(found)) for question, answer in QUESTIONS
                               for found in question.finditer(piece))
                for _, answer in asked:
                    os.write(outer, answer)
                output += piece
                plain = ESCAPES.sub(b"", output) if first is None else b""
                if first is None and (text in plain if text else len(plain) >= 20):
                    first = time.monotonic()
            if first and time.monotonic() - first >= wait:
                held = memory(child.pid)
                break
    finally:
        for pid in [child.pid] if keep else reversed(tree(child.pid)):
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        child.wait()
        os.close(outer)
    if first is None or held is None:
        raise SystemExit(f"{command[0]} showed nothing: {output[-400:]!r}")
    return (first - started) * 1000, held, b" ".join(ESCAPES.sub(b" ", output).split())


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("agents", nargs="+", metavar="NAME=COMMAND")
    parser.add_argument("--runs", type=int, default=10)
    parser.add_argument("--wait", type=float, default=5.0)
    parser.add_argument("--keep", action="store_true",
                        help="leave alone what a session started and detached, for the next one to find")
    parser.add_argument("--screens", action="store_true", help="print what the first screen said")
    parser.add_argument("--json", metavar="FILE")
    options = parser.parse_args()
    commands, extra, texts = {}, {}, {}
    for agent in options.agents:
        name, _, value = agent.partition("=")
        if name.endswith("+"):
            extra.setdefault(name[:-1], []).append(value)
        elif name.endswith("@"):
            # Spaces go with the escapes, so they are left out here as well.
            texts[name[:-1]] = ESCAPES.sub(b"", value.encode())
        else:
            commands[name] = shlex.split(value)
    rows = {name: {"version": [], "first": [], "memory": []} for name in commands}
    folder = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
    # One warm-up each, then the agents take turns.
    for at in range(options.runs + 1):
        for name, command in commands.items():
            home = Path(folder.name, name)
            home.mkdir(exist_ok=True)
            took, version = version_ms(command, home)
            first, held, screen = session(command, home, options.wait if at else 15.0, texts.get(name), options.keep)
            if at:
                rows[name]["version"].append(took)
                rows[name]["first"].append(first)
                rows[name]["memory"].append(held)
            elif options.screens:
                print(name, "says:", screen.decode(errors="replace")[:1500], file=sys.stderr)
            rows[name]["says"] = version
    out = []
    for name, command in commands.items():
        program = shutil.which(command[0]) or command[0]
        size = sum(bytes_of(path) for path in [program, *extra.get(name, [])])
        row = rows[name]
        out.append({"name": name, "version": row["says"], "bytes": size,
                    "version_ms": round(statistics.median(row["version"]), 1),
                    "first_screen_ms": round(statistics.median(row["first"]), 1),
                    "idle_mib": round(statistics.median(row["memory"]) / 2**20, 1), "runs": options.runs})
    print("| | On disk | `--version` | First screen of a session | Memory, waiting |\n| --- | --- | --- | --- | --- |")
    for row in out:
        print(f"| {row['name']} ({row['version']}) | {row['bytes'] / 1e6:.1f} MB | {row['version_ms']} ms | "
              f"{row['first_screen_ms']} ms | {row['idle_mib']} MiB |")
    if options.json:
        Path(options.json).write_text(json.dumps(out, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
