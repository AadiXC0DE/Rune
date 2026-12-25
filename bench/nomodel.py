#!/usr/bin/env python3
"""Eight numbers about a coding agent that need no model, no key and no network.

    python3 bench/nomodel.py [BINARY] [--archive FILE] [--agent NAME[=PATH]] [--out DIR]

BINARY is the program to measure, `rune` on PATH without one. A server on this machine plays
the model from a fixed script, so every run asks for the same work. Each run starts with an
empty home folder. Needs Python 3.8 or later, git and the program, nothing else.

  A1  size of the download and of what it unpacks to
  A2  time from starting the program to its first request, small project
  A3  the same in a project with many files (--files)
  A4  memory of an open session with nothing to do
  A5  peak memory over a long run (--steps)
  A6  size of the first request: what is sent before any work
  A7  bytes sent over ten small file reads, and whether each request extends the last
  A8  taking back a command that rewrote many files (--rewrites): exact, and how fast

It prints one table and writes every single measurement as JSON beside it. Before each group of
timed runs it looks at how busy the machine is, and says so when the times mean nothing.

A4, A5, A7 and A8 need to know the program's own tools and commands, so they are measured for
Rune only. `--agent` adds another program to A1, A2, A3 and A6, started the way
`bench/kit/adapters` starts it, as it is installed: `--agent fx` or `--agent fx=/opt/fx/fx`.

Exits 1 when a number could not be measured or a file was not restored exactly.
"""

import argparse
import contextlib
import ctypes
import datetime
import hashlib
import importlib.util
import json
import os
import platform
import shutil
import stat
import statistics
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import zipfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

SCHEMA = "rune-nomodel/1"
NUMBERS = ("A1", "A2", "A3", "A4", "A5", "A6", "A7", "A8")
MIB = 1048576.0
MODEL = "m"
PROMPT = "Work through the files."
READS = 10
# Share of the processor in use while this program waits, and how much slower the slowest of a
# few equal pieces of work may be than the median one, before the times are called unusable.
BUSY_CPU = 0.15
BUSY_SPREAD = 1.3
# Processes that take longer than this are stuck.
RUN_LIMIT_S = 900.0


class Failed(Exception):
    """A number that could not be measured."""


# --- the scripted model ------------------------------------------------------

SUMMARY = (
    "## Goal\n- work through the files\n## Constraints\n- none\n## Decisions\n- none\n"
    "## State\n### Done\n- the earlier parts were read\n### In progress\n- the next part\n"
    "### Blocked\n- none\n## Next steps\n- keep reading\n## Files that matter\n- big.txt\n"
    "## Facts to keep\n- none")


def asks_for_summary(body):
    """Whether a request is Rune asking for a summary of the conversation so far: over a
    transcript of it, behind the conversation itself, or once more after a wrong answer."""
    messages = body.get("messages") or [{}]
    last = json.dumps(messages[-1]).lower()
    return any(sign in last for sign in ("<transcript>", "exactly these headings", "required headings"))


class ScriptedModel:
    """A Chat Completions server that follows a script.

    `script(n)` answers the n-th request, counted from 1 without summaries: a tool call as
    (name, arguments), or None for a closing answer. `log` holds (time, size, body) of each.
    """

    def __init__(self, script):
        self.script = script
        self.log = []
        self.summaries = 0
        self.lock = threading.Lock()
        model = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def reply(self, kind, body):
                self.send_response(200)
                self.send_header("content-type", kind)
                self.send_header("content-length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_GET(self):  # noqa: N802 - the server's method name
                listing = {"object": "list", "data": [{"id": MODEL, "object": "model"}]}
                self.reply("application/json", json.dumps(listing).encode())

            def do_POST(self):  # noqa: N802
                arrived = time.perf_counter()
                raw = self.rfile.read(int(self.headers.get("content-length", 0)))
                body = json.loads(raw or b"{}")
                self.reply("text/event-stream", model.answer(arrived, len(raw), body))

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.origin = "http://127.0.0.1:%d" % self.server.server_address[1]
        self.url = self.origin + "/v1"

    @property
    def steps(self):
        """Requests answered so far, summaries left out."""
        return len(self.log) - self.summaries

    def answer(self, arrived, size, body):
        summary = asks_for_summary(body)
        with self.lock:
            self.log.append((arrived, size, body))
            self.summaries += summary
            number = self.steps
        call = None if summary else self.script(number)
        if call:
            function = {"name": call[0], "arguments": json.dumps(call[1])}
            entry = {"index": 0, "id": "call_%d" % number, "type": "function", "function": function}
            middle, finish = {"tool_calls": [entry]}, "tool_calls"
        else:
            middle, finish = {"content": SUMMARY if summary else "Done."}, "stop"
        frames = [
            {"choices": [{"index": 0, "delta": delta, "finish_reason": end}]}
            for delta, end in (({"role": "assistant"}, None), (middle, None), ({}, finish))
        ]
        # A fixed four bytes per token: the window has to fill at the same step in every run.
        usage = {"prompt_tokens": size // 4, "completion_tokens": 20, "total_tokens": size // 4 + 20}
        frames.append({"choices": [], "usage": usage})
        text = ""
        for frame in frames:
            head = {"id": "c", "object": "chat.completion.chunk", "model": MODEL}
            text += "data: %s\n\n" % json.dumps(dict(head, **frame))
        return (text + "data: [DONE]\n\n").encode()

    def close(self):
        self.server.shutdown()
        self.server.server_close()


def clean_env(home):
    """This environment without keys and settings of the person who runs the script, with every
    folder a program keeps things in moved under `home`."""
    home = Path(home)
    keep = {}
    for name, value in os.environ.items():
        upper = name.upper()
        secret = upper.endswith(("_KEY", "_TOKEN", "_SECRET", "_PASSWORD"))
        if not secret and not upper.startswith(("RUNE_", "ANTHROPIC_", "OPENAI_")):
            keep[name] = value
    keep.update({
        "HOME": str(home), "USERPROFILE": str(home),
        "APPDATA": str(home / "roaming"), "LOCALAPPDATA": str(home / "local"),
        "XDG_CONFIG_HOME": str(home / "config"), "XDG_DATA_HOME": str(home / "data"),
        "XDG_STATE_HOME": str(home / "state"), "XDG_CACHE_HOME": str(home / "cache"),
    })
    return keep


def rune_env(home, url):
    """What points Rune at the scripted model."""
    env = clean_env(home)
    env.update({
        "RUNE_HOME": str(Path(home) / "rune"), "RUNE_PROVIDER": "chat_completions",
        "RUNE_BASE_URL": url, "RUNE_MODEL": MODEL, "RUNE_API_KEY_ENV": "SCRIPTED_KEY",
        "SCRIPTED_KEY": "none",
        # Nothing answers there, so a run never looks for a newer release.
        "RUNE_RELEASES_API": "http://127.0.0.1:9/none",
    })
    return env


# --- processes, memory and load ----------------------------------------------


class _WindowsMemory(ctypes.Structure):
    _fields_ = [("cb", ctypes.c_uint32), ("faults", ctypes.c_uint32), ("peak", ctypes.c_size_t),
                ("now", ctypes.c_size_t)] + [(n, ctypes.c_size_t) for n in "abcdef"]


def memory(process):
    """(resident now, highest so far) of a running process in bytes, or None. macOS tells the
    highest only when a process ends (see `ended`); there both are the current value."""
    if sys.platform.startswith("linux"):
        try:
            text = Path("/proc/%d/status" % process.pid).read_text()
        except OSError:
            return None
        found = dict(line.split(":", 1) for line in text.splitlines() if ":" in line)
        if "VmRSS" not in found:
            return None
        return tuple(int(found[key].split()[0]) * 1024 for key in ("VmRSS", "VmHWM"))
    if os.name == "nt":
        counters = _WindowsMemory()
        counters.cb = ctypes.sizeof(counters)
        read = ctypes.WinDLL("psapi").GetProcessMemoryInfo
        if read(ctypes.c_void_p(int(process._handle)), ctypes.byref(counters), counters.cb):
            return counters.now, counters.peak
        return None
    shown = subprocess.run(["ps", "-o", "rss=", "-p", str(process.pid)],
                           capture_output=True, text=True, check=False).stdout.strip()
    return (int(shown) * 1024,) * 2 if shown.isdigit() else None


def processor_times():
    """(idle, total) processor time since the machine started, in any unit, or None."""
    if sys.platform.startswith("linux"):
        values = [int(v) for v in Path("/proc/stat").read_text().split("\n", 1)[0].split()[1:9]]
        return values[3] + values[4], sum(values)
    if os.name == "nt":
        idle, kernel, user = (ctypes.c_uint64() for _ in range(3))
        if ctypes.WinDLL("kernel32").GetSystemTimes(
                ctypes.byref(idle), ctypes.byref(kernel), ctypes.byref(user)):
            # Kernel time includes idle time.
            return idle.value, kernel.value + user.value
    return None


def processor_share(seconds=1.0):
    """Share of all processors in use while this program sleeps, 0 to 1."""
    before = processor_times()
    if before is None:
        # macOS: the load average over the last minute, which includes our own runs.
        return min(os.getloadavg()[0] / (os.cpu_count() or 1), 1.0)
    time.sleep(seconds)
    after = processor_times()
    total = after[1] - before[1]
    return 1.0 - (after[0] - before[0]) / total if total else 0.0


def work_spread(pieces=15):
    """The slowest of several equal pieces of work over the median one: 1 on a quiet machine."""
    data, times = b"x" * 1000000, []
    for _ in range(pieces):
        started = time.perf_counter()
        for _ in range(10):
            hashlib.sha256(data).digest()
        times.append(time.perf_counter() - started)
    return max(times) / statistics.median(times)


class Load:
    """How busy the machine was before each group of timed runs."""

    def __init__(self):
        self.samples = []

    def look(self, before):
        self.samples.append({"before": before, "processor": round(processor_share(), 3),
                             "spread": round(work_spread(), 2)})

    def verdict(self):
        """(whether the times can be used, one sentence)."""
        if not self.samples:
            return True, "No times were measured."
        share = max(s["processor"] for s in self.samples)
        spread = max(s["spread"] for s in self.samples)
        seen = "%d%% of the processor in use before a group of runs at worst, equal work up to " \
               "%.2f times slower" % (round(share * 100), spread)
        if share > BUSY_CPU or spread > BUSY_SPREAD:
            return False, "THIS MACHINE WAS BUSY (%s): do not use the times. Sizes, bytes and " \
                          "the restore check are not affected." % seen
        text = "The machine was quiet (%s)." % seen
        if "microsoft" in platform.release().lower():
            text = "Nothing else was seen running (%s), but this Linux runs inside Windows and " \
                   "cannot see what Windows was doing." % seen
        return True, text


def ended(process):
    """Whether a process has ended. On macOS its highest memory is read at that moment, the only
    one at which the system tells it."""
    if sys.platform != "darwin" or process.returncode is not None:
        return process.poll() is not None
    pid, status, usage = os.wait4(process.pid, os.WNOHANG)
    if not pid:
        return False
    process.returncode = os.WEXITSTATUS(status) if os.WIFEXITED(status) else -os.WTERMSIG(status)
    process.peak = usage.ru_maxrss
    return True


def remove(folder):
    """Deletes a folder, the read-only files git writes included."""
    def allow(delete, path, _error):
        with contextlib.suppress(OSError):
            os.chmod(path, stat.S_IRWXU)
            delete(path)

    handler = {"onexc" if sys.version_info >= (3, 12) else "onerror": allow}
    shutil.rmtree(str(folder), **handler)


@contextlib.contextmanager
def own_folder(prefix="nomodel-home-"):
    folder = Path(tempfile.mkdtemp(prefix=prefix)).resolve()
    try:
        yield folder
    finally:
        remove(folder)


def git(folder, *args):
    subprocess.run(
        ["git", "-c", "user.name=bench", "-c", "user.email=bench@localhost",
         "-c", "core.autocrlf=false", "-c", "commit.gpgsign=false", *args],
        cwd=str(folder), check=True, stdin=subprocess.DEVNULL, capture_output=True)


def make_project(folder, files):
    """A committed project of `files` small text files, 200 in a folder."""
    folder.mkdir(parents=True)
    for i in range(files):
        inside = folder / ("m%03d" % (i // 200))
        if i % 200 == 0:
            inside.mkdir()
        (inside / ("f%05d.txt" % i)).write_bytes(b"line %d\n" % i * 20)
    git(folder, "init", "-q")
    git(folder, "add", "-A")
    git(folder, "commit", "-qm", "start")
    return folder


def digest(folder):
    """One hash over the path and the content of every file outside .git."""
    total = hashlib.sha256()
    for path in sorted(folder.rglob("*")):
        inside = path.relative_to(folder)
        if ".git" not in inside.parts and path.is_file():
            total.update(inside.as_posix().encode() + b"\0" + path.read_bytes() + b"\0")
    return total.hexdigest()


# --- programs ----------------------------------------------------------------


class Rune:
    """How Rune is started and what it can be asked to do."""

    name = "rune"
    other = False

    def __init__(self, path):
        self.path = str(path)

    def command(self, home, model, *flags, save=False):
        argv = [self.path, "--permission-mode", "full-access", "--allow-unsandboxed",
                "ask", *([] if save else ["--no-save"]), *flags, PROMPT]
        return argv, rune_env(home, model.url)


class Other:
    """Another agent, started by its adapter from the kit. Its command line and settings are
    the ones its own documentation gives for a provider of one's own."""

    other = True

    def __init__(self, name, path):
        place = Path(__file__).resolve().parent / "kit" / "adapters" / (name.replace("-", "_") + ".py")
        if not place.is_file():
            raise Failed("there is no adapter %s; --agent takes the names in %s" % (name, place.parent))
        spec = importlib.util.spec_from_file_location("nomodel_adapter", str(place))
        self.adapter = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.adapter)
        if "chat" not in getattr(self.adapter, "DIALECTS", ["chat"]):
            raise Failed("%s does not speak Chat Completions, which is all the scripted model does" % name)
        found = path or shutil.which(self.adapter.BIN)
        if not found or not os.path.isfile(found):
            raise Failed("%s is not installed" % name)
        self.name, self.path = name, os.path.abspath(found)

    def command(self, home, model, *_flags, save=False):
        launch = self.adapter.prepare({
            "bin": self.path, "cmd": [self.path], "home": home, "workspace": None, "task_dir": None,
            "proxy_url": model.origin, "model": MODEL, "key": "none", "prompt": PROMPT, "timeout_s": 60,
            "effort": None, "served": {"chat"},
        })
        for name, text in (launch.get("files") or {}).items():
            target = Path(home) / name
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(text, encoding="utf-8")
        return launch["argv"], dict(clean_env(home), **(launch.get("env") or {}))


def installed_bytes(program):
    """Bytes a program takes on disk: its file, or its whole package folder for one from npm."""
    real = Path(os.path.realpath(program.path))
    if "node_modules" in real.parts:
        top = Path(*real.parts[:len(real.parts) - real.parts[::-1].index("node_modules")])
        inside = real.relative_to(top).parts
        package = top.joinpath(*inside[:2 if inside[0].startswith("@") else 1])
        return folder_bytes(package), "its npm package, without Node itself"
    return real.stat().st_size, "one file"


def shorten(text):
    """The last line of an output that says something, cut to a length for one line."""
    lines = [line.strip() for line in text.splitlines() if line.strip()]
    told = [line for line in lines if "error" in line.lower() or "invalid" in line.lower()]
    return (told or lines or ["it printed nothing"])[-1][:300]


def folder_bytes(folder):
    return sum(p.stat().st_size for p in Path(folder).rglob("*") if p.is_file() and not p.is_symlink())


def version_of(program):
    done = subprocess.run([program.path, "--version"], stdin=subprocess.DEVNULL, capture_output=True,
                          env=clean_env(tempfile.gettempdir()), timeout=60, check=False)
    lines = done.stdout.decode("utf-8", "replace").strip().splitlines()
    return lines[0] if lines else "unknown"


def start_time(program, home):
    """Milliseconds to start the program, print its version and end."""
    env = clean_env(home)
    started = time.perf_counter()
    subprocess.run([program.path, "--version"], stdin=subprocess.DEVNULL, capture_output=True,
                   env=env, timeout=60, check=False)
    return 1000 * (time.perf_counter() - started)


def run_once(program, folder, script, *flags, home=None, sample=None, save=False):
    """One whole run. Returns the milliseconds to the first request, the log of the model, the
    seconds it took and, with `sample`, memory readings that many seconds apart."""
    if home is None:
        with own_folder() as made:
            return run_once(program, folder, script, *flags, home=made, sample=sample, save=save)
    model = ScriptedModel(script)
    try:
        argv, env = program.command(home, model, *flags, save=save)
        with tempfile.TemporaryFile() as out:
            started = time.perf_counter()
            process = subprocess.Popen(argv, cwd=str(folder), env=env, stdin=subprocess.DEVNULL,
                                       stdout=out, stderr=subprocess.STDOUT)
            readings, peak = [], 0
            try:
                while not ended(process):
                    seen = memory(process) if sample else None
                    if seen:
                        readings.append((model.steps, seen[0]))
                        peak = max(peak, seen[1])
                    if time.perf_counter() - started > RUN_LIMIT_S:
                        raise Failed("%s did not end within %d s" % (program.name, RUN_LIMIT_S))
                    time.sleep(sample or 0.002)
                seconds = time.perf_counter() - started
                # Windows keeps the counters of an ended process while its handle is open.
                if sample and os.name == "nt":
                    seen = memory(process)
                    peak = max(peak, seen[1] if seen else 0)
                peak = max(peak, getattr(process, "peak", 0) if sample else 0)
            finally:
                if process.returncode is None:
                    process.kill()
                    process.wait()
            out.seek(0)
            text = out.read().decode("utf-8", "replace")
        if process.returncode:
            raise Failed("%s ended with %s: %s" % (program.name, process.returncode, shorten(text)))
        if not model.log:
            raise Failed("%s sent no request: %s" % (program.name, shorten(text)))
        return {"first_ms": 1000 * (model.log[0][0] - started), "log": model.log, "seconds": seconds,
                "readings": readings, "peak": peak, "summaries": model.summaries}
    finally:
        model.close()


# --- the numbers -------------------------------------------------------------


def answer_at_once(_number):
    return None


def ten_reads(number):
    return ("read_file", {"path": "r%d.txt" % (number - 1)}) if number <= READS else None


def small_project(root):
    folder = make_project(root / "small", 12)
    for i in range(READS):
        (folder / ("r%d.txt" % i)).write_bytes(b"line %d\n" % i * 40)
    return folder


def idle_memory(program, folder, seconds=3.0):
    """Resident bytes of an editor session (`rune acp`) that was opened and left alone."""
    with own_folder() as home:
        model = ScriptedModel(answer_at_once)
        process = subprocess.Popen(
            [program.path, "acp"], cwd=str(folder), env=rune_env(home, model.url),
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        # A program that never answers must not hold the script up.
        stop = threading.Timer(120, process.kill)
        stop.start()
        try:
            for number, method, params in (
                    (1, "initialize", {"protocolVersion": 1, "clientCapabilities": {}}),
                    (2, "session/new", {"cwd": str(folder), "mcpServers": []})):
                call = {"jsonrpc": "2.0", "id": number, "method": method, "params": params}
                process.stdin.write(json.dumps(call).encode() + b"\n")
                process.stdin.flush()
                answer = {}
                while answer.get("id") != number:
                    line = process.stdout.readline()
                    if not line:
                        raise Failed("rune acp ended before it answered %s" % method)
                    answer = json.loads(line)
                if "error" in answer:
                    raise Failed("rune acp refused %s: %s" % (method, answer["error"]))
            time.sleep(seconds)
            seen = memory(process)
            if not seen:
                raise Failed("the memory of rune acp could not be read")
            return seen[0]
        finally:
            stop.cancel()
            process.kill()
            process.wait()
            process.stdin.close()
            process.stdout.close()
            model.close()


def long_run(program, folder, steps):
    """`steps` reads of a large file. Returns (peak bytes, growth over the second half, run)."""
    def script(number):
        if number > steps:
            return None
        return "read_file", {"path": "big.txt", "start_line": number * 37 % 3900 + 1, "line_count": 50}

    run = run_once(program, folder, script, sample=0.05)
    if len(run["log"]) - run["summaries"] != steps + 1:
        raise Failed("the long run made %d steps, not %d" % (len(run["log"]) - run["summaries"] - 1, steps))
    late = [bytes_ for step, bytes_ in run["readings"] if step > steps / 2]
    if not late:
        raise Failed("the long run was too short to read its memory")
    return run["peak"], late[-1] - late[0], run


def take_back(program, folder, before):
    """One rewrite of every file and its restore. `before` is the digest to come back to."""
    command = '"%s" change.py' % Path(sys.executable).as_posix()

    def script(number):
        return ("shell", {"action": "run", "command": command}) if number == 1 else None

    plain = run_once(program, folder, script)["seconds"]
    git(folder, "checkout", "-q", "--", ".")
    if digest(folder) != before:
        raise Failed("git did not bring the project back between two runs")
    with own_folder() as home:
        kept = run_once(program, folder, script, "--checkpoints", home=home, save=True)["seconds"]
        # Without this, a command that did nothing would count as a perfect restore.
        if digest(folder) == before:
            raise Failed("the command changed no file, so there was nothing to take back")
        started = time.perf_counter()
        done = subprocess.run(
            [program.path, "session", "restore", "last", "--turn", "1", "--json"], cwd=str(folder),
            env=rune_env(home, "http://127.0.0.1:9/v1"), stdin=subprocess.DEVNULL,
            capture_output=True, check=False, timeout=RUN_LIMIT_S)
        seconds = time.perf_counter() - started
    if done.returncode:
        raise Failed("rune session restore ended with %s: %s"
                     % (done.returncode, shorten((done.stdout + done.stderr).decode("utf-8", "replace"))))
    return {"restore_ms": 1000 * seconds, "added_ms": 1000 * (kept - plain),
            "exact": digest(folder) == before}


class Bench:
    def __init__(self, programs, options, root):
        self.programs, self.options, self.root = programs, options, root
        self.rows, self.load, self.failures = [], Load(), []

    def add(self, number, name, unit, values, program, note, exact=False, digits=0):
        self.rows.append({"number": number, "name": name, "program": program.name, "unit": unit,
                          "values": values, "median": statistics.median(values), "low": min(values),
                          "high": max(values), "runs": len(values), "exact": exact, "digits": digits,
                          "note": note})
        print("  %s %s: done" % (number, program.name), file=sys.stderr, flush=True)

    def wanted(self, *numbers):
        return any(n in self.options.only for n in numbers)

    def sizes(self, program, archive):
        if archive and not program.other:
            size = Path(archive).stat().st_size
            self.add("A1", "Download", "MiB", [size / MIB], program,
                     "%s, %d bytes" % (Path(archive).name, size), True, 2)
        size, what = installed_bytes(program)
        self.add("A1", "Installed", "MiB", [size / MIB], program, "%s, %d bytes" % (what, size), True, 2)

    def first_requests(self, small):
        projects = [("A2", "Start to first request, small project", small)]
        if self.wanted("A3"):
            large = make_project(self.root / "large", self.options.files)
            projects.append(("A3", "Start to first request, %s files" % format(self.options.files, ","), large))
        projects = [p for p in projects if self.wanted(p[0])]
        times = {(p, program.name): [] for p, _, _ in projects for program in self.programs}
        bare = {program.name: [] for program in self.programs}
        for program in self.programs:
            for _, _, folder in projects:
                run_once(program, folder, answer_at_once)
        self.load.look("A2, A3")
        with own_folder() as home:
            # Every program and project takes its turn in each round, so a slow minute of the
            # machine falls on all of them.
            for _ in range(self.options.repeats):
                for program in self.programs:
                    bare[program.name].append(start_time(program, home))
                    for number, _, folder in projects:
                        times[number, program.name].append(run_once(program, folder, answer_at_once)["first_ms"])
        self.load.look("the end of A2, A3")
        for number, name, _ in projects:
            for program in self.programs:
                self.add(number, name, "ms", times[number, program.name], program,
                         "files already in the disk cache; the bare program start is %.0f of it"
                         % statistics.median(bare[program.name]))

    def requests(self, small):
        for program in self.programs:
            if self.wanted("A6"):
                # Twice: a size that is not the same again is no exact number.
                runs = [run_once(program, small, answer_at_once)["log"][0] for _ in range(2)]
                tools = runs[0][2].get("tools") or []
                size = len(json.dumps(tools, separators=(",", ":"), ensure_ascii=False).encode())
                self.add("A6", "First request", "bytes", [r[1] for r in runs], program,
                         "%d of them describe %d tools; includes the path of the folder" % (size, len(tools)), True)
            if self.wanted("A7") and not program.other:
                totals = []
                for _ in range(2):
                    log = run_once(program, small, ten_reads)["log"]
                    if len(log) != READS + 1:
                        raise Failed("ten reads took %d requests" % len(log))
                    totals.append(sum(entry[1] for entry in log))
                pairs = [(a[2], b[2]) for a, b in zip(log, log[1:])]
                grows = sum(new["messages"][:len(old["messages"])] == old["messages"]
                            and new.get("tools") == old.get("tools") for old, new in pairs)
                self.add("A7", "Sent over ten small reads", "bytes", totals, program,
                         "%d requests; %d of %d extend the one before, so a provider can cache it"
                         % (len(log), grows, len(pairs)), True)

    def memories(self, program, small):
        if self.wanted("A4"):
            values = [idle_memory(program, small) / MIB for _ in range(3)]
            self.add("A4", "Memory, open session, idle", "MiB", values, program,
                     "an editor session after 3 s, not the terminal screen", digits=1)
        if self.wanted("A5"):
            lines = "".join("line %05d %s\n" % (i, "z" * 90) for i in range(4000))
            (small / "big.txt").write_bytes(lines.encode())
            found = [long_run(program, small, self.options.steps) for _ in range(3)]
            grown = statistics.median(growth for _, growth, _ in found) / MIB
            self.add("A5", "Peak memory, %d steps" % self.options.steps, "MiB",
                     [peak / MIB for peak, _, _ in found], program,
                     "%+.1f MiB over the second half; summaries on the way: %d; shows large leaks only"
                     % (grown, min(run["summaries"] for _, _, run in found)), digits=1)

    def restores(self, program):
        folder = make_project(self.root / "restore", self.options.rewrites)
        (folder / "change.py").write_bytes(
            b"import pathlib\nfor f in pathlib.Path('.').glob('m*/f*.txt'):\n"
            b"    f.write_text('changed ' + f.name)\n")
        git(folder, "add", "-A")
        git(folder, "commit", "-qm", "the command")
        before = digest(folder)
        self.load.look("A8")
        runs = []
        for _ in range(self.options.restores):
            runs.append(take_back(program, folder, before))
            if not runs[-1]["exact"]:
                self.failures.append("A8: a file was not restored exactly")
                break
        self.load.look("the end of A8")
        self.add("A8", "Take back a command that rewrote %s files" % format(self.options.rewrites, ","),
                 "ms", [r["restore_ms"] for r in runs], program,
                 "%d of %d exact to the byte; keeping the copies (--checkpoints) added %.0f ms to the turn"
                 % (sum(r["exact"] for r in runs), len(runs), statistics.median(r["added_ms"] for r in runs)))

    def measure(self, archive):
        rune = [p for p in self.programs if not p.other]
        steps = []
        for program in self.programs:
            steps.append(("A1", lambda p=program: self.sizes(p, archive)))
        small = small_project(self.root)
        if self.wanted("A2", "A3"):
            steps.append((None, lambda: self.first_requests(small)))
        steps.append((None, lambda: self.requests(small)))
        for program in rune:
            steps.append((None, lambda p=program: self.memories(p, small)))
            steps.append(("A8", lambda p=program: self.restores(p)))
        for number, step in steps:
            if number is None or self.wanted(number):
                try:
                    step()
                except (Failed, OSError, subprocess.SubprocessError) as error:
                    self.failures.append(str(error))
        self.rows.sort(key=lambda row: row["number"])


def show(value, digits):
    return format(round(value, digits) if digits else int(round(value)), ",.%df" % digits)


def table(rows):
    several = len({row["program"] for row in rows}) > 1
    head = ["", "Number", *(["Program"] if several else []), "Median", "Lowest to highest", "Unit", "Runs", "Note"]
    lines = ["| %s |" % " | ".join(head), "|%s" % (" --- |" * len(head))]
    for row in rows:
        low, high = show(row["low"], row["digits"]), show(row["high"], row["digits"])
        # An exact number that came out twice the same has no spread to show.
        spread = "exact" if row["exact"] and low == high else "%s to %s" % (low, high)
        cells = [row["number"], row["name"], *([row["program"]] if several else []),
                 show(row["median"], row["digits"]), spread, row["unit"], str(row["runs"]), row["note"]]
        lines.append("| %s |" % " | ".join(cells))
    return "\n".join(lines)


def processor_name():
    try:
        if sys.platform.startswith("linux"):
            for line in Path("/proc/cpuinfo").read_text().splitlines():
                if line.startswith("model name"):
                    return line.split(":", 1)[1].strip()
        if sys.platform == "darwin":
            return subprocess.run(["sysctl", "-n", "machdep.cpu.brand_string"], capture_output=True,
                                  text=True, check=True).stdout.strip()
        if os.name == "nt":
            import winreg
            with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE,
                                r"HARDWARE\DESCRIPTION\System\CentralProcessor\0") as key:
                return winreg.QueryValueEx(key, "ProcessorNameString")[0].strip()
    except (OSError, subprocess.SubprocessError):
        pass
    return platform.processor() or platform.machine()


def system_name():
    if sys.platform == "darwin":
        return "macOS " + platform.mac_ver()[0]
    if sys.platform.startswith("linux"):
        try:
            for line in Path("/etc/os-release").read_text().splitlines():
                if line.startswith("PRETTY_NAME="):
                    inside = " inside Windows (WSL)" if "microsoft" in platform.release().lower() else ""
                    return line.split("=", 1)[1].strip('"') + inside
        except OSError:
            pass
    return "%s %s" % (platform.system(), platform.version())


def unpack(archive, folder):
    """The released archive unpacked, and the program inside it."""
    folder.mkdir()
    if str(archive).endswith(".zip"):
        with zipfile.ZipFile(str(archive)) as packed:
            packed.extractall(str(folder))
    else:
        with tarfile.open(str(archive)) as packed:
            safe = {"filter": "data"} if hasattr(tarfile, "data_filter") else {}
            packed.extractall(str(folder), **safe)
    for path in folder.rglob("*"):
        if path.is_file() and path.name in ("rune", "rune.exe"):
            return path
    raise Failed("there is no rune in %s" % archive)


def parse(argv):
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("binary", nargs="?", help="the program to measure (default: rune on PATH)")
    p.add_argument("--archive", help="a released archive: its size is A1, and the program in it is "
                                     "the one measured unless BINARY is given")
    p.add_argument("--agent", action="append", default=[], metavar="NAME[=PATH]",
                   help="also measure this agent, for A1, A2, A3 and A6")
    p.add_argument("--only", default=",".join(NUMBERS), help="numbers to measure, such as A6,A7")
    p.add_argument("--repeats", type=int, default=20, help="runs behind each time of A2 and A3")
    p.add_argument("--files", type=int, default=20000, help="files in the project of A3")
    p.add_argument("--steps", type=int, default=500, help="steps of the long run, A5")
    p.add_argument("--rewrites", type=int, default=1000, help="files the command of A8 rewrites")
    p.add_argument("--restores", type=int, default=5, help="runs behind A8")
    p.add_argument("--out", default=".", help="folder for the JSON file (default: this one)")
    options = p.parse_args(argv)
    options.only = [n.strip().upper() for n in options.only.split(",") if n.strip()]
    unknown = [n for n in options.only if n not in NUMBERS]
    if unknown or not options.only:
        p.error("--only takes %s" % ", ".join(NUMBERS))
    for name in ("repeats", "files", "steps", "rewrites", "restores"):
        if getattr(options, name) < 1:
            p.error("--%s takes a number above zero" % name)
    return options


def main(argv=None):
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8")
    options = parse(argv)
    began, when = time.time(), datetime.datetime.now(datetime.timezone.utc)
    root = Path(tempfile.mkdtemp(prefix="nomodel-")).resolve()
    try:
        path = options.binary or (unpack(options.archive, root / "archive") if options.archive
                                  else shutil.which("rune"))
        if not path or not os.path.isfile(str(path)):
            raise Failed("no program to measure: %s" % (path or "rune is not on PATH, name its file"))
        programs = [Rune(os.path.abspath(str(path)))]
        for entry in options.agent:
            name, _, place = entry.partition("=")
            programs.append(Other(name, place))
        bench = Bench(programs, options, root)
        versions = {p.name: version_of(p) for p in programs}
        bench.measure(options.archive)
        hashes = {p.name: hashlib.sha256(Path(os.path.realpath(p.path)).read_bytes()).hexdigest()
                  for p in programs}
    except Failed as error:
        print("nomodel.py: %s" % error, file=sys.stderr)
        return 1
    finally:
        remove(root)
    usable, load = bench.load.verdict()
    machine = {"system": system_name(), "architecture": platform.machine(), "processor": processor_name(),
               "processors": os.cpu_count(), "python": platform.python_version()}
    text = table(bench.rows)
    record = {"schema": SCHEMA, "started_utc": when.strftime("%Y-%m-%dT%H:%M:%SZ"),
              "seconds": round(time.time() - began, 1), "machine": machine, "versions": versions,
              "sha256": hashes, "times_usable": usable, "load": bench.load.samples, "load_text": load,
              "options": {k: v for k, v in vars(options).items() if k not in ("binary", "archive", "agent", "out")},
              "rows": bench.rows, "failures": bench.failures, "table": text}
    for name, version in versions.items():
        print("%s: %s" % (name, version) if len(versions) > 1 else version)
    print("%s, %s, %s with %s threads, Python %s, %s UTC" % (
        machine["system"], machine["architecture"], machine["processor"], machine["processors"],
        machine["python"], when.strftime("%Y-%m-%d %H:%M")))
    print(load + "\n\n" + text)
    for failure in bench.failures:
        print("\nNOT MEASURED: %s" % failure)
    out = Path(options.out)
    out.mkdir(parents=True, exist_ok=True)
    target = out / ("nomodel-%s-%s.json" % (platform.system().lower(), when.strftime("%Y%m%dT%H%M%SZ")))
    target.write_text(json.dumps(record, indent=1, ensure_ascii=False) + "\n", encoding="utf-8")
    print("\nEvery measurement: %s (%.0f s)" % (target, record["seconds"]))
    return 1 if bench.failures else 0


if __name__ == "__main__":
    sys.exit(main())
