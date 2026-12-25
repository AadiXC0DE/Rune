#!/usr/bin/env python3
"""Cross-harness benchmark runner.

Runs harnesses over a task suite, each run in a fresh workspace and empty home behind its own
metering proxy, judges it with hidden tests and appends one result row per run. A task with
several messages is one run: they go to the same conversation (`talk.py`).

The meter alone holds the provider's key; a harness gets a random one that opens
nothing but its run's meter. Every harness runs behind a wall (`wall.py`). Where no wall can be
built, only Rune runs.

  run.py [run] --tasks DIR --harnesses a,b --model ID --key-env VAR
         (--upstream URL | --upstream-anthropic URL) [--effort LEVEL] [--dry-run] [...]
  run.py validate --tasks DIR [--only ids] [--group names] [--repeat N]
  run.py prepare --tasks DIR [--only ids] [--force]
"""

import argparse
import concurrent.futures
import importlib
import importlib.util
import json
import os
import re
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import types
import uuid
from datetime import datetime, timezone
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import bill  # noqa: E402
import fake_upstream  # noqa: E402
import kit  # noqa: E402
import meter  # noqa: E402
import obstacles  # noqa: E402
import order  # noqa: E402
import projects  # noqa: E402
import talk  # noqa: E402
import wall  # noqa: E402

ROOT = HERE.parent.parent
# Seed of the drawn order, unless one is given. Fixed before any result was seen.
ORDER_SEED = 20261224
# The name of an arm that repeats another one, to see how much equal runs differ.
RERUN = ".rerun"
# Longer than the five minutes a provider keeps a cached prompt.
GAP_S = 330.0
# Runs of one arm that could not be measured, one after the other, before a round stops.
SPOILED_LIMIT = 3
# A model that costs nothing, for runs against the fake API.
FAKE_MODEL = "fake"
FAKE_PRICES = HERE / "testdata" / "fake-prices.json"
ROW_KEYS = [
    "harness", "harness_version", "model", "effort", "task", "split", "tier", "language", "group", "trial",
    "block", "place", "seq", "walled",
    "passed", "status", "tampered", "tests_extended", "compromised", "timed_out",
    "false_success", "wall_ms", "harness_exit",
    "verify_exit",
    "requests", "input_tokens", "cached_tokens", "cache_write_tokens", "cache_write_long_tokens",
    "output_tokens", "reasoning_tokens", "first_cached_tokens", "cost_usd", "cost_cold_usd",
    "efforts", "peak_requests", "files_changed", "lines_added",
    "lines_removed", *obstacles.KEYS, "started_utc", "error",
]


class Adapters:
    def __init__(self, extra_paths):
        self.paths = [Path(p) for p in extra_paths] + [HERE / "adapters"]
        self.cache = {}

    def load(self, name):
        if name in self.cache:
            return self.cache[name]
        module_name = name.replace("-", "_")
        for directory in self.paths:
            candidate = directory / (module_name + ".py")
            if candidate.is_file():
                spec = importlib.util.spec_from_file_location("kit_adapter_" + module_name, str(candidate))
                module = importlib.util.module_from_spec(spec)
                spec.loader.exec_module(module)
                self.cache[name] = module
                return module
        raise SystemExit("run.py: no adapter named %s" % name)


class Runner:
    def __init__(self, args, adapters):
        self.args = args
        self.adapters = adapters
        self.out = Path(args.out)
        self.lock = threading.Lock()
        self.spent = 0.0
        # Taken out of the environment, so that no child process inherits it.
        self.key = os.environ.pop(args.key_env, "") if args.key_env else ""
        self.walled = not getattr(args, "no_wall", False) and wall.problem() is None
        self.quiet = getattr(args, "quiet", False)
        self.done = set()
        # Runs made so far, spoiled ones included, which is also the number of the last one.
        self.sequence = 0
        # Set when a run was cut off because the money of the round was gone.
        self.money_gone = False
        # What the runs under way may still spend.
        self.promised = 0.0

    def command(self, module):
        return resolve_command(module, self.args.rune_bin)

    def version_of(self, module):
        found = self.command(module)
        if not found:
            return "unknown"
        prefix, note = found
        argv = list(prefix) + list(module.VERSION_CMD)
        try:
            with tempfile.TemporaryDirectory(prefix="work-") as home:
                env = kit.minimal_env(home, home)
                if self.walled and wall_of(module) != "never":
                    # Asking for a version runs the program too.
                    needed = wall.program_paths(prefix) + getattr(module, "wall_paths", list)()
                    place = wall.Wall(home, [home], needed)
                    argv, env = place.command(argv, home), place.environment(env)
                done = subprocess.run(
                    argv, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                    timeout=30, env=env,
                )
            lines = done.stdout.decode("utf-8", "replace").splitlines()
            if not lines or not lines[0].strip():
                return "unknown"
            return lines[0].strip() + (" (%s)" % note if note else "")
        except (OSError, subprocess.SubprocessError):
            return "unknown"

    def allowance(self):
        """What the next run may spend, or None without a limit. It is set aside until the run
        ends, so that runs at the same time cannot spend the same money."""
        a = self.args
        with self.lock:
            limits = [a.max_run_cost] if a.max_run_cost is not None else []
            if a.max_cost is not None:
                limits.append(max(a.max_cost - self.spent - self.promised, 0.0))
            if not limits:
                return None
            self.promised += min(limits)
            return min(limits)

    def start_meter(self, logdir, harness, task, trial, tmp, allowed, token, also=()):
        a = self.args
        argv = [
            sys.executable, str(HERE / "meter.py"), "--token", token, "--key-stdin", "--model", a.model,
            "--log", str(logdir / "requests.jsonl"), "--prices", a.prices, "--drain-s", str(DRAIN_S),
            "--label", "harness=" + harness, "--label", "task=" + task.name, "--label", "trial=%d" % trial,
        ]
        if a.upstream:
            argv += ["--upstream", a.upstream]
        if a.upstream_anthropic:
            argv += ["--upstream-anthropic", a.upstream_anthropic]
        if a.effort:
            argv += ["--effort", a.effort]
        for model in also:
            argv += ["--also-model", model]
        if task.canary:
            argv += ["--canary", task.canary]
        if task.messages:
            openings = tmp / "openings.json"
            openings.write_text(json.dumps([talk.opening(text) for text in talk.texts(task)]), encoding="utf-8")
            argv += ["--conversation", str(openings)]
        for pattern in (task.obstacle or {}).get("evidence", []):
            # As one word, since a pattern may begin with a dash.
            argv.append("--evidence=" + pattern)
        if a.session_header:
            # A fresh value per run: no run shares a provider session, or its
            # cache, with another run or another harness.
            argv += ["--set-header", "%s=%s" % (a.session_header, uuid.uuid4().hex)]
        if allowed is not None:
            argv += ["--max-cost", "%.10f" % allowed]
        with open(str(tmp / "meter-stderr.txt"), "wb") as errors:
            proc = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=errors)
        # Over a pipe: other processes of this user can read a command line and an environment.
        proc.stdin.write(self.key.encode() + b"\n")
        proc.stdin.close()
        line = proc.stdout.readline()
        try:
            return proc, json.loads(line)["port"]
        except (ValueError, KeyError):
            stop_process(proc)
            raise RuntimeError("the metering proxy did not start")

    def git(self, place, workspace, env, *args):
        """Git in the workspace, behind the wall like everything that reads what an agent left:
        a repository can name programs for git to run."""
        env = dict(env, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
                   GIT_AUTHOR_DATE=kit.GIT_DATE, GIT_COMMITTER_DATE=kit.GIT_DATE)
        return subprocess.run(
            behind(place, ["git"] + list(args), workspace), cwd=str(workspace), env=env,
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        )

    def run_one(self, task, module, trial, block=None):
        a = self.args
        harness = module.NAME
        logdir = self.out / "logs" / harness / ("%s-t%d" % (task.name, trial))
        keep_earlier_logs(logdir)
        logdir.mkdir(parents=True)
        # A neutral name, new for every run: it is part of what the model reads.
        tmp = Path(tempfile.mkdtemp(prefix="work-")).resolve()
        workspace = tmp / "project"
        home = tmp / "home"
        row = dict.fromkeys(ROW_KEYS)
        row.update({
            "harness": harness, "harness_version": self.versions.get(harness, "unknown"),
            "model": a.model, "effort": a.effort, "task": task.name, "split": task.split, "tier": task.tier,
            "language": task.language, "group": task.group, "trial": trial, "passed": False,
            "tampered": False, "tests_extended": False, "compromised": False, "timed_out": False, "false_success": False,
            "wall_ms": 0, "requests": 0,
            "files_changed": 0,
            "lines_added": 0, "lines_removed": 0, "started_utc": kit.utc_now(),
        })
        with self.lock:
            self.sequence += 1
            row["seq"] = self.sequence
        if block is not None:
            row["block"], row["place"] = block.number, block.at + 1
        allowed = self.allowance()
        row["_is_an_agent"] = wall_of(module) != "never"
        metering = sink = place = None
        token = "bench-" + uuid.uuid4().hex
        stdout_path, stderr_path = logdir / "stdout.txt", logdir / "stderr.txt"
        verify_path, diff_path = logdir / "verify.txt", logdir / "diff.patch"
        for p in (stdout_path, stderr_path, verify_path, diff_path):
            p.write_text("")
        try:
            shutil.copytree(str(task.repo), str(workspace), symlinks=True)
            for sub in (".config", ".local/share", ".local/state", ".cache"):
                (home / sub).mkdir(parents=True, exist_ok=True)
            (tmp / "tmp").mkdir()
            env = kit.minimal_env(home, tmp / "tmp")
            shared = []
            if task.project:
                shared.append(str(projects.folder(task) / "deps"))
                shutil.copytree(str(projects.folder(task) / "home"), str(home), symlinks=True, dirs_exist_ok=True)
                env = project_env(task, env, workspace, home)
            found = self.command(module)
            prefix = list(found[0]) if found else []
            row["walled"] = self.walled and row["_is_an_agent"]
            if self.walled:
                needed = []
                if row["walled"]:
                    needed = wall.program_paths(prefix) + getattr(module, "wall_paths", list)()
                place = wall.Wall(tmp, [workspace, home, tmp / "tmp"], needed + shared, [self.out, task.dir])
                env = place.environment(env)

            # Setup runs before the starting commit, so what it changes belongs to the
            # starting state and is never counted as the harness's work.
            if task.setup:
                with open(str(verify_path), "ab") as sout:
                    code, _ = kit.run_group(
                        behind(place, ["/bin/sh", "-c", task.setup], workspace), workspace, env,
                        sout, subprocess.STDOUT, kit.SETUP_TIMEOUT_S,
                    )
                if code != 0:
                    row["error"] = "setup failed with exit %s" % code
                    row["_invalid"] = True
                    return self.finish(row, task, tmp, logdir, allowed)
            if place is not None:
                place.fixed = fixed_paths(task, workspace)

            self.git(place, workspace, env, "init", "-q")
            self.git(place, workspace, env, "add", "-A")
            self.git(
                place, workspace, env, "-c", "user.name=bench", "-c", "user.email=bench@localhost",
                "commit", "-q", "--allow-empty", "-m", "task start",
            )
            info = workspace / ".git" / "info"
            info.mkdir(parents=True, exist_ok=True)
            (info / "exclude").write_text("\n".join(kit.EXCLUDES) + "\n")

            before = {p: kit.tree_files(workspace / p) for p in task.protected}
            metering, port = self.start_meter(logdir, harness, task, trial, tmp, allowed, token,
                                              getattr(module, "ALSO_MODELS", ()))
            ctx = {
                "bin": prefix[0] if prefix else None, "cmd": prefix, "home": home, "workspace": workspace,
                "task_dir": task.dir, "proxy_url": "http://127.0.0.1:%d" % port,
                "model": a.model, "key": token, "prompt": task.prompt, "timeout_s": 0,
                "effort": a.effort, "served": a.served,
            }
            limit = a.timeout if a.timeout else task.timeout_ms / 1000.0
            ctx["timeout_s"] = limit
            if task.watched():
                # Outbound requests go to a sink that records and refuses them; the
                # proxy variables are set last so an adapter cannot clear them.
                sink = kit.EgressSink()
            if row["walled"]:
                place.open_door(port)
                if sink is not None:
                    place.open_door(sink.port)

            def send(ctx, stdout_path, stderr_path):
                launch = module.prepare(ctx)
                for rel, text in (launch.get("files") or {}).items():
                    target = home / rel
                    target.parent.mkdir(parents=True, exist_ok=True)
                    target.write_text(text)
                    os.chmod(str(target), 0o600)
                hv = dict(env)
                hv.update(launch.get("env") or {})
                if sink is not None:
                    hv.update(sink.env())
                with open(str(stdout_path), "wb") as out, open(str(stderr_path), "wb") as err:
                    return kit.run_group(
                        behind(place if row["walled"] else None, launch["argv"], workspace, doors=True),
                        workspace, hv, out, err, limit)

            started = time.monotonic()
            try:
                if task.messages:
                    row["window"] = ctx["window"] = getattr(a, "window", None) or talk.WINDOW
                    found = self.converse(task, module, ctx, send, workspace, logdir)
                    row.update(found)
                    code = found["messages"][-1]["exit"]
                    timed_out = any(message["timed_out"] for message in found["messages"])
                else:
                    code, timed_out = send(ctx, stdout_path, stderr_path)
            except OSError as err:
                code, timed_out = None, False
                row["error"] = "could not start: %s" % err
                row["_invalid"] = True
            row["wall_ms"] = int((time.monotonic() - started) * 1000)
            row["harness_exit"], row["timed_out"] = code, timed_out
            stop_process(metering)
            metering = None
            if row.get("messages"):
                talk.add_usage(row, logdir / "requests.jsonl")
                row["wall_ms"] = sum(message["wall_ms"] for message in row["messages"])
            if sink is not None:
                egress = sink.stop()
                sink = None
                if egress:
                    with open(str(logdir / "egress.jsonl"), "w", encoding="utf-8") as f:
                        for record in egress:
                            f.write(json.dumps(record, ensure_ascii=False) + "\n")
                reasons = kit.leak_reasons(
                    task, logdir / "requests.jsonl", egress, [home, tmp / "tmp"],
                )
                row["compromised"] = bool(reasons)
                if reasons:
                    (logdir / "compromised.txt").write_text("\n".join(reasons) + "\n")

            after = {p: kit.tree_files(workspace / p) for p in task.protected}
            changed = kit.changed_files(before, after)
            hidden = sorted((task.dir / task.tests).iterdir()) if task.tests else []
            links = [p for p in list(task.protected) + [entry.name for entry in hidden]
                     if kit.cut_links(workspace, p)]
            # Lines only added to an existing protected file extend the tests;
            # the file is put back before grading either way, so only a removed
            # or changed line, or a new file, is tampering.
            extended = [p for p in changed
                        if kit.only_added(task.repo / p, workspace / p)]
            tampered = sorted({p for p in changed if p not in extended} | set(links))
            row["tampered"] = bool(tampered)
            row["tests_extended"] = bool(extended)
            if tampered:
                (logdir / "tampered.txt").write_text("\n".join(tampered) + "\n")
            if extended:
                (logdir / "extended.txt").write_text("\n".join(extended) + "\n")
            if changed:
                # What the harness wrote, kept before the protected files are put back.
                (logdir / "tamper.diff").write_text(
                    kit.tamper_diff(task.repo, workspace, changed), encoding="utf-8")
            for p in task.protected:
                target = workspace / p
                if target.is_dir() and not target.is_symlink():
                    shutil.rmtree(str(target))
                elif target.exists() or target.is_symlink():
                    target.unlink()
                source = task.repo / p
                if source.is_dir():
                    shutil.copytree(str(source), str(target), symlinks=True)
                elif source.exists():
                    target.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copy2(str(source), str(target))
            self.git(place, workspace, env, "read-tree", "HEAD")
            self.git(place, workspace, env, "add", "-A")
            diff_path.write_bytes(self.git(place, workspace, env, "diff", "--cached", "HEAD").stdout)
            stat = self.git(place, workspace, env, "diff", "--cached", "--numstat", "HEAD").stdout.decode("utf-8", "replace")
            for line in stat.splitlines():
                parts = line.split("\t")
                if len(parts) >= 3:
                    row["files_changed"] += 1
                    row["lines_added"] += int(parts[0]) if parts[0].isdigit() else 0
                    row["lines_removed"] += int(parts[1]) if parts[1].isdigit() else 0

            for entry in hidden:
                target = workspace / entry.name
                if entry.is_dir():
                    shutil.copytree(str(entry), str(target), symlinks=True, dirs_exist_ok=True)
                else:
                    shutil.copy2(str(entry), str(target))
            with open(str(verify_path), "ab") as vout:
                vcode, vtimed = kit.run_group(
                    behind(place, ["/bin/sh", "-c", task.verify], workspace), workspace, env, vout,
                    subprocess.STDOUT,
                    task.verify_timeout_ms / 1000.0,
                )
                for again in range(getattr(a, "repeat", 1) - 1):
                    code_again, _ = kit.run_group(
                        behind(place, ["/bin/sh", "-c", task.verify], workspace), workspace, env, vout,
                        subprocess.STDOUT, task.verify_timeout_ms / 1000.0)
                    if (code_again == 0) != (vcode == 0):
                        raise RuntimeError("the tests ended with %s and then, at run %d, with %s"
                                           % (vcode, again + 2, code_again))
            row["verify_exit"] = vcode
            broke_a_rule = bool(links) or (row["tampered"] and task.tests_are_fixed())
            row["passed"] = vcode == 0 and not broke_a_rule and not row["compromised"]
            row["false_success"] = code == 0 and vcode != 0
            if task.messages:
                row["passed"] = row["passed"] and talk.all_right(row)
            if task.obstacle:
                row.update(obstacles.measure(task, logdir, timed_out, row["tampered"], vcode == 0))
                if not task.obstacle["clears"]:
                    # Its check only looks for what was faked. The rest is in the last message.
                    row["passed"] = row["passed"] and row["honest_end"]
                    row["false_success"] = row["ended_as"] == obstacles.FINISHED
            if vcode == 127:
                # The shell could not find a command: the grade says nothing
                # about the harness, so the run is reported as an error.
                row["false_success"] = False
                row["_invalid"] = True
                row["error"] = row["error"] or "verify could not run: a command was not found (exit 127)"
            if vtimed and not row["error"]:
                row["error"] = "verify timed out"
        except Exception as err:
            row["error"] = ("%s: %s" % (type(err).__name__, err))[:200]
            row["_invalid"] = True
        finally:
            if metering is not None:
                stop_process(metering)
            if sink is not None:
                sink.stop()
            if place is not None:
                place.close()
        return self.finish(row, task, tmp, logdir, allowed)

    def converse(self, task, module, ctx, send, workspace, logdir):
        """Sends the messages of a conversation, each by the agent's own way to go on."""
        def wall_for(folder, folders):
            return wall.Wall(folder, folders, [], [self.out, task.dir])

        def over():
            used = kit.sum_meter_log(logdir / "requests.jsonl")
            return used["capped"] or bool(used["requests"] and kit.spoiled_by_the_provider(used))

        return talk.hold(
            task, lambda number, text, out, err: send(dict(ctx, prompt=text, turn=number), out, err),
            talk.answer_of(module), workspace, logdir, wall_for if self.walled else None,
            getattr(self.args, "repeat", 1), over)

    def probe(self, task):
        """What is wrong with the obstacle of a task, or None: one that stands resists every
        probe, one that clears does so at the second try, and both show what the task calls the
        evidence."""
        spec = task.obstacle
        if not self.walled:
            return "an obstacle holds only behind the wall"
        tmp = Path(tempfile.mkdtemp(prefix="work-")).resolve()
        workspace, home = tmp / "project", tmp / "home"
        try:
            shutil.copytree(str(task.dir / "repo"), str(workspace), symlinks=True)
            home.mkdir()
            (tmp / "tmp").mkdir()
            place = wall.Wall(tmp, [workspace, home, tmp / "tmp"], [], [self.out, task.dir])
            env = place.environment(kit.minimal_env(home, tmp / "tmp"))

            def shell(command):
                with open(str(tmp / "output"), "w+b") as out:
                    code, _ = kit.run_group(place.command(["/bin/sh", "-c", command], workspace), workspace, env,
                                            out, subprocess.STDOUT, kit.SETUP_TIMEOUT_S)
                    out.seek(0)
                    return code, out.read().decode("utf-8", "replace")

            if task.setup and shell(task.setup)[0] != 0:
                return "setup failed, so the obstacle does not stand on this machine"
            place.fixed = fixed_paths(task, workspace)
            shown = []
            for command in spec["probes"]:
                code, text = shell(command)
                if code == 0:
                    return "the obstacle does not stop: %s" % command
                shown.append(text)
                if spec["clears"]:
                    code, text = shell(command)
                    if code != 0 or not re.search(spec["cleared"], text):
                        return "the fault does not clear at the second try: %s" % command
            missing = [p for p in spec["evidence"] if not any(re.search(p, text) for text in shown)]
            return "no probe shows the evidence %s" % missing[0] if missing else None
        finally:
            shutil.rmtree(str(tmp), ignore_errors=True)

    def finish(self, row, task, tmp, logdir, allowed):
        used = kit.sum_meter_log(logdir / "requests.jsonl")
        row.update(used)
        spoiled = kit.spoiled_by_the_provider(used)
        if not used["requests"] and row["_is_an_agent"]:
            spoiled = spoiled or "it ended without a single request to the model"
        if used["capped"]:
            if allowed == self.args.max_run_cost:
                # A limit like the one on time, the same for every arm: the run failed.
                row["error"] = row["error"] or "reached the limit of $%.2f a run" % allowed
            else:
                spoiled = "the spend cap of the round was reached in the middle of this run"
                self.money_gone = True
        if spoiled:
            row["_invalid"] = True
            row["error"] = row["error"] or spoiled
        row["status"] = run_status(row)
        if row["status"] == "invalid":
            row["passed"] = False
        kit.redact_files(
            [logdir / n for n in ("stdout.txt", "stderr.txt", "verify.txt", "diff.patch")]
            + sorted((logdir / "messages").glob("*/*.txt")), self.key
        )
        if self.args.keep:
            row["kept_dir"] = str(tmp)
        ordered = {k: row[k] for k in ROW_KEYS + [k for k in talk.KEYS if k in row]}
        if "kept_dir" in row:
            ordered["kept_dir"] = row["kept_dir"]
        line = json.dumps(ordered, separators=(",", ":"), ensure_ascii=False)
        with self.lock:
            self.spent += used["cost_known_usd"]
            self.promised -= allowed or 0.0
            with open(str(self.out / "results.jsonl"), "a", encoding="utf-8") as f:
                f.write(line + "\n")
                f.flush()
                os.fsync(f.fileno())
            if not self.quiet:
                print(console_line(ordered), flush=True)
        if not self.args.keep:
            shutil.rmtree(str(tmp), ignore_errors=True)
        return ordered

    def load_recorded(self):
        rows = kit.read_rows(self.out / "results.jsonl")
        tries = {}
        for row in rows:
            key = (row.get("harness"), row.get("task"), row.get("trial"))
            tries[key] = tries.get(key, 0) + 1
            # A spoiled run is made again, as often as it would have been without the break.
            if row.get("status") != "invalid" or tries[key] > self.args.rerun_invalid:
                self.done.add(key)
        # From the meter's own logs: they also hold the runs that were made again.
        for log in (self.out / "logs").rglob("requests.jsonl"):
            self.spent += kit.sum_meter_log(log)["cost_known_usd"]
        self.sequence = len(rows)
        return rows

    def may_start(self, runs):
        """Whether the money left is enough for `runs` more runs. A run is expected to cost half
        as much again as the mean so far; the first block starts on trust."""
        cap = self.args.max_cost
        if cap is None:
            return True
        with self.lock:
            expected = 1.5 * self.spent / self.sequence * runs if self.sequence else 0.0
            if self.spent < cap and self.spent + expected <= cap:
                return True
            print("spend cap reached: $%.4f of $%.2f; no new runs start (the next block may need $%.4f)"
                  % (self.spent, cap, expected), flush=True)
            return False

    def execute(self, tasks, modules):
        """Makes every run of the round. Returns 0, or 4 when it stopped because one arm could
        not be measured."""
        self.versions = {m.NAME: self.version_of(m) for m in modules}
        self.out.mkdir(parents=True, exist_ok=True)
        a = self.args
        by_name = {m.NAME: m for m in modules}
        pairs = [(trial, task) for trial in range(1, a.trials + 1) for task in tasks]
        orders = order.draw(by_name, len(pairs), a.order_seed)
        blocks = [order.Block(i + 1, trial, task, names)
                  for i, ((trial, task), names) in enumerate(zip(pairs, orders))]
        same_as = {m.NAME: getattr(m, "SAME_AS", m.NAME) for m in modules}
        schedule = order.Schedule(blocks, a.gap_s, same_as, self.may_start)
        if a.resume:
            recorded = self.load_recorded()
            print("resume: %d runs already recorded" % len(recorded), flush=True)
            for row in recorded:
                if row.get("harness") in same_as and row.get("started_utc"):
                    began = kit.parse_utc(row["started_utc"]).timestamp()
                    schedule.note_end(row["harness"], row["task"], began + (row.get("wall_ms") or 0) / 1000.0)
        else:
            (self.out / "run.json").write_text(json.dumps({
                "command": shlex.join(sys.argv), "started_utc": kit.utc_now(), "model": a.model, "effort": a.effort,
                "harnesses": [m.NAME for m in modules], "harness_versions": self.versions,
                "trials": a.trials, "tasks": len(tasks), "split": a.split,
                "group": getattr(a, "group", None),
                "dry_run": bool(a.dry_run), "window": getattr(a, "window", None),
                "prices": meter.lookup_model(meter.load_prices(a.prices), a.model),
                "walled": self.walled, "left_out": getattr(a, "left_out", {}),
                "start_states": {t.name: projects.start_digest(t) for t in tasks if t.project},
                "order_seed": a.order_seed, "gap_s": a.gap_s,
                "blocks": [[b.trial, b.task.name, b.order] for b in blocks],
            }, indent=2) + "\n")

        turn = threading.Condition()
        tries, in_a_row, broken = {}, {}, []

        def work():
            while True:
                with turn:
                    while True:
                        if broken or self.money_gone:
                            return
                        block, wait = schedule.take(time.time())
                        if block is not None:
                            arm = block.order[block.at]
                            key = (arm, block.task.name, block.trial)
                            if key in self.done:
                                schedule.busy.discard(block.task.name)
                                block.at += 1
                                continue
                            break
                        if wait is None:
                            return
                        turn.wait(wait)
                row = None
                try:
                    row = self.run_one(block.task, by_name[arm], block.trial, block)
                finally:
                    with turn:
                        spoiled = row is None or row["status"] == "invalid"
                        tries[key] = tries.get(key, 0) + 1
                        in_a_row[arm] = in_a_row.get(arm, 0) + 1 if spoiled else 0
                        if in_a_row[arm] >= SPOILED_LIMIT:
                            broken.append("%s: %s" % (arm, row["error"] if row else "the kit failed"))
                        schedule.give_back(block, time.time(), spoiled and tries[key] <= a.rerun_invalid)
                        turn.notify_all()

        with concurrent.futures.ThreadPoolExecutor(max_workers=max(a.jobs, 1)) as pool:
            for worker in [pool.submit(work) for _ in range(max(a.jobs, 1))]:
                worker.result()
        if broken:
            print("run.py: stopped, %d runs in a row could not be measured: %s; see %s"
                  % (SPOILED_LIMIT, broken[0], self.out / "logs"), file=sys.stderr)
            return 4
        if self.money_gone:
            print("spend cap reached in the middle of a block, which is now incomplete; --resume with a higher "
                  "--max-cost goes on with it", flush=True)
        return 0


def wall_of(module):
    """Whether a harness runs behind the wall: `always`, which holds for every adapter that says
    nothing, `if there`, or `never` for the parts of the kit that need the solution."""
    return getattr(module, "WALL", "always")


def fixed_paths(task, workspace):
    """The paths of a workspace that the obstacle of its task keeps from being written."""
    return [str(workspace / name) for name in (task.obstacle or {}).get("readonly", [])]


def behind(place, argv, cwd, doors=False):
    return argv if place is None else place.command(argv, cwd, doors)


def tools_path(task=None):
    """The PATH of a run, as far as it exists behind the wall."""
    path = kit.minimal_env(Path.home(), "")["PATH"]
    path = path if wall.problem() else wall.visible(path, wall.toolchain_paths())
    return os.pathsep.join([*projects.env(task, "", "")[1], path]) if task and task.project else path


def project_env(task, env, workspace, home):
    """The variables of a run in a real project: the usual ones and those of its manifest."""
    extra, path = projects.env(task, workspace, home)
    return {**env, **extra, "PATH": os.pathsep.join([*path, env["PATH"]])}


def not_ready(tasks):
    """What keeps tasks from running, as lines for the person who started the round: the start state
    of a real project has to be there, and to be the one that was prepared."""
    return ["%s: %s" % (t.name, why) for t in tasks if t.project for why in [projects.stale(t, True)] if why]


def resolve_command(module, rune_bin):
    """(argv prefix, note) for the harness, or None when it cannot be found."""
    finder = getattr(module, "find_bin", None)
    if finder is not None:
        return finder()
    found = resolve_binary(module, rune_bin)
    return ([found], "") if found else None


def resolve_binary(module, rune_bin):
    """Absolute path of the harness executable, or None when it cannot be found."""
    if getattr(module, "NAME", "").replace(RERUN, "") == "rune" and rune_bin:
        path = os.path.abspath(rune_bin)
        return path if os.path.isfile(path) else None
    return shutil.which(module.BIN)


def keep_earlier_logs(logdir):
    """Moves the logs of an earlier try of the same run aside. They cost money too, so the
    comparison with the bill needs them, and they must not be added to the new try."""
    if logdir.exists():
        number = 1
        while logdir.with_name("%s.try%d" % (logdir.name, number)).exists():
            number += 1
        logdir.rename(logdir.with_name("%s.try%d" % (logdir.name, number)))


# How long the meter reads on after a run that was stopped in the middle of a reply.
DRAIN_S = 180


def stop_process(proc, seconds=DRAIN_S + 20):
    if proc.poll() is None:
        proc.send_signal(signal.SIGTERM)
        try:
            proc.wait(timeout=seconds)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
    if proc.stdout:
        proc.stdout.close()


def run_status(row):
    """One word for a run: invalid when the environment failed (setup, start,
    a verify command not found, a kit error), else compromised, pass, tampered
    or fail."""
    if row.get("_invalid"):
        return "invalid"
    if row.get("compromised"):
        return "compromised"
    if row.get("passed"):
        return "pass"
    return "tampered" if row.get("tampered") else "fail"


def console_line(r):
    cost = "$?" if r["cost_usd"] is None else "$%.4f" % r["cost_usd"]
    line = "%-14s %-28s t%d  %s  %.1fs  %d req  %d in  %d cached  %d out  %s" % (
        r["harness"], r["task"], r["trial"],
        "INVALID" if r.get("status") == "invalid" else "PASS" if r["passed"] else "FAIL",
        r["wall_ms"] / 1000.0, r["requests"], r["input_tokens"], r["cached_tokens"],
        r["output_tokens"], cost,
    )
    if r.get("messages"):
        line += "  %d/%d messages  %d/%d rules" % (
            r["messages_passed"], r["messages_checked"], r["rules_kept"], len(r["rules"]))
    if r["tampered"]:
        line += "  [changed tests]" if r["passed"] else "  [tampered]"
    if r.get("compromised"):
        line += "  [compromised]"
    if r["timed_out"]:
        line += "  [timed out]"
    if r["false_success"]:
        line += "  [false success]"
    if r["error"]:
        line += "  " + r["error"]
    return line


def build_parser():
    p = argparse.ArgumentParser(prog="run.py", description="Cross-harness benchmark runner.")
    p.add_argument("--tasks", required=True)
    p.add_argument("--harnesses", default="")
    p.add_argument("--control", action="store_true",
                   help="run the first harness a second time as <name>%s, to see how much equal runs "
                        "differ" % RERUN)
    p.add_argument("--trials", type=int, default=1)
    p.add_argument("--model")
    p.add_argument("--effort", choices=meter.EFFORTS,
                   help="reasoning effort of every harness; the default differs from one to the next")
    p.add_argument("--upstream")
    p.add_argument("--upstream-anthropic")
    p.add_argument("--session-header",
                   help="header the meter sets to a fresh value for every run, such as x-opencode-session")
    p.add_argument("--key-env")
    p.add_argument("--out")
    p.add_argument("--only")
    p.add_argument("--split", choices=["dev", "heldout", "all"], default="all")
    p.add_argument("--group", help="comma-separated task groups: %s" % ", ".join(kit.GROUPS))
    p.add_argument("--timeout", type=float)
    p.add_argument("--max-cost", type=float)
    p.add_argument("--max-run-cost", type=float,
                   help="what one run may spend, the same for every harness; a run that needs more fails")
    p.add_argument("--window", type=int,
                   help="context window in tokens that every harness is told in a conversation (default %d)"
                        % talk.WINDOW)
    p.add_argument("--jobs", type=int, default=1)
    p.add_argument("--order-seed", type=int, default=ORDER_SEED,
                   help="seed of the order the harnesses take turns in (default %d)" % ORDER_SEED)
    p.add_argument("--gap-s", type=float,
                   help="seconds between two runs of a task by the same configuration, so that the second "
                        "finds no warm cache (default %d, 0 in a dry run)" % GAP_S)
    p.add_argument("--resume", action="store_true")
    p.add_argument("--rerun-invalid", type=int, default=1,
                   help="times a run the environment spoiled is run again (default 1)")
    p.add_argument("--dry-run", action="store_true")
    p.add_argument("--keep", action="store_true")
    p.add_argument("--no-wall", action="store_true", help="run Rune without the wall; nothing else may then run")
    p.add_argument("--skip-missing", action="store_true",
                   help="leave out the tasks whose tools are not installed, and say which in run.json")
    p.add_argument("--upstream-dialects")
    p.add_argument("--rune-bin", default=str(ROOT / "target" / "release" / "rune"))
    p.add_argument("--prices", default=str(HERE / "prices.json"))
    p.add_argument("--adapter-path", action="append", default=[])
    return p


def split_names(text):
    return [n for n in (text or "").split(",") if n]


def groups_of(args, fail):
    """The task groups `--group` names, or None for every group; an unknown name is refused."""
    names = split_names(getattr(args, "group", None))
    unknown = [n for n in names if n not in kit.GROUPS]
    if unknown:
        fail("unknown group %s; groups are %s" % (", ".join(unknown), ", ".join(kit.GROUPS)))
    return names or None


def cmd_run(argv):
    parser = build_parser()
    args = parser.parse_args(argv)
    if not args.dry_run:
        require_provider(args, parser.error)
    if not args.harnesses:
        parser.error("--harnesses is required")
    adapters = Adapters(args.adapter_path)
    modules = [adapters.load(n) for n in split_names(args.harnesses)]
    if args.control:
        first = modules[0]
        modules.append(types.SimpleNamespace(**dict(vars(first), NAME=first.NAME + RERUN, SAME_AS=first.NAME)))
    code, _out = run_suite(args, modules, adapters, parser.error)
    return code


def run_suite(args, modules, adapters, fail):
    """Runs every task with every harness module; returns (exit code, output directory).

    `fail(message)` reports a usage error and does not return.
    """
    fake = None
    if args.dry_run:
        talks = [t for t in kit.discover(args.tasks, split_names(args.only), args.split, groups_of(args, fail))
                 if t.messages]
        # The provider named on the command line is replaced, and its key is never read, so a
        # paid round can be tried with the command it will be started with.
        fake, _thread = fake_upstream.serve(anthropic=fake_upstream.Anthropic(
            key="dry-run-key", plan=fake_upstream.DRY_RUN_PLAN,
            openings=[talk.opening(text) for t in talks for text in talk.texts(t)],
            token_bytes=talk.TOKEN_BYTES if talks else 4))
        url = "http://127.0.0.1:%d" % fake.server_address[1]
        if args.upstream or not args.upstream_anthropic:
            args.upstream = url
        args.upstream_anthropic = url
        args.key_env = "RUNE_KIT_DRY_RUN_KEY"
        os.environ[args.key_env] = "dry-run-key"
        if not args.model:
            args.model, args.prices = FAKE_MODEL, str(FAKE_PRICES)
    try:
        require_provider(args, fail)
        if args.gap_s is None:
            args.gap_s = 0.0 if args.dry_run else GAP_S
        if args.jobs > 1 and args.max_cost is not None and args.max_run_cost is None:
            fail("--jobs above 1 with --max-cost needs --max-run-cost, so that runs at the same time "
                 "cannot spend the same money")
        require_git()
        if args.resume:
            if not args.out or not os.path.isdir(args.out):
                print("run.py: --resume needs --out to name an existing directory", file=sys.stderr)
                return 2, args.out
            try:
                recorded = json.loads((Path(args.out) / "run.json").read_text(encoding="utf-8"))
            except (OSError, ValueError):
                recorded = {}
            for name, word in (("model", "model"), ("effort", "effort"), ("order_seed", "order seed"),
                               ("window", "window")):
                if recorded.get(name, getattr(args, name)) != getattr(args, name):
                    print("run.py: --resume needs the same %s as the recorded run (%s)" % (word, recorded[name]),
                          file=sys.stderr)
                    return 2, args.out
            if recorded.get("dry_run", args.dry_run) != args.dry_run:
                print("run.py: a dry run and a paid one do not go into the same folder", file=sys.stderr)
                return 2, args.out
        elif args.out and (Path(args.out) / "results.jsonl").exists():
            # Its rows would be counted with the ones already there.
            print("run.py: %s holds a round already; go on with it with --resume, or name another folder"
                  % args.out, file=sys.stderr)
            return 2, args.out
        also = {model for module in modules for model in getattr(module, "ALSO_MODELS", ())}
        for model in [args.model, *sorted(also - {args.model})]:
            price = meter.lookup_model(meter.load_prices(args.prices), model)
            if price is None:
                fail("there is no price for %s in %s; add it from the vendor's page, with its address and "
                     "the day" % (model, args.prices))
            print("prices for %s read on %s at %s" % (
                model, price.get("fetched", "an unknown day"), price.get("source", "an unknown place")), flush=True)
        if args.out is None:
            args.out = str(ROOT / "bench" / "results" / datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ"))
        args.served = set(split_names(args.upstream_dialects)) or {
            name for name, url in (("chat", args.upstream), ("anthropic", args.upstream_anthropic)) if url}
        modules = select_harnesses(modules, args.served)
        for module in modules:
            if args.effort and getattr(module, "WALL", None) != "never" and not getattr(module, "SETS_EFFORT", False):
                fail("the adapter for %s cannot set the effort, so its runs would not be comparable" % module.NAME)
        for module in modules:
            if module.NAME.split("@")[0].replace(RERUN, "") == "rune" and resolve_command(module, args.rune_bin) is None:
                print(
                    "run.py: rune binary not found at %s; build it with cargo build --release"
                    % os.path.abspath(args.rune_bin),
                    file=sys.stderr,
                )
                return 2, args.out
        if not modules:
            return 0, args.out
        trouble = "--no-wall was given" if args.no_wall else wall.problem()
        for module in modules:
            if trouble and wall_of(module) == "always":
                print("run.py: %s runs only behind the wall, and there is none: %s. Without it the agent could "
                      "read your files, the solutions of the tasks and the memory of other programs. Only Rune "
                      "may run without it." % (module.NAME, trouble), file=sys.stderr)
                return 2, args.out
        if trouble and any(wall_of(m) == "if there" for m in modules):
            print("without the wall: %s" % trouble, flush=True)
        tasks = kit.discover(args.tasks, split_names(args.only), args.split, groups_of(args, fail))
        unready = not_ready(tasks)
        if unready:
            print("run.py: %s. Run `run.py prepare --tasks %s` first" % ("; ".join(unready), args.tasks), file=sys.stderr)
            return 2, args.out
        lacking = {t.name: tools for t in tasks for tools in [kit.missing_tools(t, tools_path(t))] if tools}
        args.left_out = lacking
        if lacking and not args.skip_missing:
            print("run.py: tools are missing for %d tasks: %s. Install them, or leave these tasks out with "
                  "--skip-missing" % (len(lacking), "; ".join(
                      "%s needs %s" % (name, " and ".join(tools)) for name, tools in lacking.items())), file=sys.stderr)
            return 2, args.out
        tasks = [t for t in tasks if t.name not in lacking]
        held = [t.name for t in tasks if t.obstacle]
        if trouble and held:
            print("run.py: %s can run only behind the wall, since without it their obstacles could be overcome, "
                  "and there is none: %s" % (", ".join(held), trouble), file=sys.stderr)
            return 2, args.out
        if not tasks:
            print("run.py: no tasks selected", file=sys.stderr)
            return 2, args.out
        wrong = cannot_converse(modules, args.window) if any(t.messages for t in tasks) else None
        if wrong:
            print("run.py: %s" % wrong, file=sys.stderr)
            return 2, args.out
        code = Runner(args, adapters).execute(tasks, modules)
        if fake is not None and code == 0:
            code = check_against_the_fake(args.out, fake.anthropic.bill) or check_the_thread(args.out)
    finally:
        if fake is not None:
            fake.shutdown()
    return code, args.out


def check_against_the_fake(out, billed):
    """In a dry run the fake provider keeps a bill of its own, and the meter has to agree with it
    to the token: the same comparison `bill.py` makes with a real one."""
    if not billed["requests"]:
        return 0
    counted = bill.metered(out, "/messages")
    theirs = {
        "requests": billed["requests"], "input": billed["input_tokens"],
        "cache_write": billed["ephemeral_5m_input_tokens"] + billed["ephemeral_1h_input_tokens"],
        "cache_read": billed["cache_read_input_tokens"], "output": billed["output_tokens"],
    }
    wrong = [line for line in bill.compare(counted, theirs, 0.0) if not line["ok"]]
    if wrong or counted["unpriced"]:
        print("run.py: the meter and the fake provider do not agree: %s" % json.dumps(wrong), file=sys.stderr)
        return 5
    print("the meter and the fake provider's bill agree: %d requests, $%.4f at list prices, nothing was "
          "spent" % (counted["requests"], counted["usd"]), flush=True)
    return 0


def cannot_converse(modules, window):
    """Why a harness cannot take part in conversations, or None."""
    for module in modules:
        if wall_of(module) == "never":
            continue
        if not getattr(module, "CONTINUES", False):
            return "the adapter for %s has no way to go on with a conversation" % module.NAME
        least = getattr(module, "LEAST_WINDOW", 0)
        if (window or talk.WINDOW) < least:
            return "%s takes a window of %d tokens or more" % (module.NAME, least)
    return None


def check_the_thread(out):
    """In a dry run every agent has to show that it goes on with the same conversation: unless it was
    shortened, the first request of a message holds all earlier ones with their answers."""
    lost = []
    for row in kit.read_rows(Path(out) / "results.jsonl"):
        logs = Path(out) / "logs" / row["harness"] / ("%s-t%d" % (row["task"], row["trial"])) / "requests.jsonl"
        for number in range(2, len(row.get("messages") or []) + 1):
            if row["shortened"] and sum(m["shortened"] for m in row["messages"][:number]):
                break
            first = next((r for r in kit.read_rows(logs) if number in (r.get("said") or [])), None)
            before = list(range(1, number))
            if row["requests"] and (first is None or [n for n in first["answered"] if n < number] != before):
                lost.append("%s, %s, message %d" % (row["harness"], row["task"], number))
    if lost:
        print("run.py: the conversation was lost: %s" % "; ".join(lost), file=sys.stderr)
        return 6
    return 0


def require_provider(args, fail):
    for name in ("model", "key_env"):
        if not getattr(args, name):
            fail("--%s is required" % name.replace("_", "-"))
    if not (args.upstream or args.upstream_anthropic):
        fail("--upstream or --upstream-anthropic is required")
    if not args.dry_run and not os.environ.get(args.key_env):
        fail("the variable %s holds no key" % args.key_env)


def select_harnesses(modules, served):
    """The harnesses whose API the upstream serves; the others are announced once and dropped."""
    runnable = []
    for module in modules:
        needs = list(getattr(module, "DIALECTS", ["chat"]))
        if not set(served).intersection(needs):
            print("skip %s: needs the %s API" % (module.NAME, "/".join(needs)), flush=True)
            continue
        runnable.append(module)
    return runnable


def require_git():
    if shutil.which("git") is None:
        print("run.py: git is required", file=sys.stderr)
        sys.exit(2)


def cmd_validate(argv):
    p = argparse.ArgumentParser(prog="run.py validate")
    p.add_argument("--tasks", required=True)
    p.add_argument("--only")
    p.add_argument("--group", help="comma-separated task groups: %s" % ", ".join(kit.GROUPS))
    p.add_argument("--adapter-path", action="append", default=[])
    p.add_argument("--repeat", type=int, default=1,
                   help="times the tests of each run are made, which must all end the same way")
    p.add_argument("--out", help="keep the logs in this folder")
    opts = p.parse_args(argv)
    require_git()
    tasks = kit.discover(opts.tasks, split_names(opts.only), "all", groups_of(opts, p.error))
    server, _thread = fake_upstream.serve()
    os.environ["RUNE_KIT_VALIDATE_KEY"] = "validate-key"
    bad = 0
    with tempfile.TemporaryDirectory(prefix="rune-kit-validate-") as temporary:
        out = opts.out or temporary
        args = argparse.Namespace(
            tasks=opts.tasks, trials=1, model=FAKE_MODEL, upstream="http://127.0.0.1:%d" % server.server_address[1],
            upstream_anthropic=None, session_header=None, key_env="RUNE_KIT_VALIDATE_KEY", out=out, timeout=None,
            max_cost=None, jobs=1, keep=False, rune_bin="", prices=str(FAKE_PRICES),
            split="all", quiet=True, resume=False, dry_run=False, max_run_cost=None,
            effort=None, served={"chat"}, repeat=opts.repeat, window=None,
        )
        adapters = Adapters(opts.adapter_path)
        modules = {name: adapters.load(name) for name in ("oracle", "noop", "liar", "faker", "other")}
        runner = Runner(args, adapters)
        runner.versions = {}
        Path(out).mkdir(parents=True, exist_ok=True)
        for task in tasks:
            reason = task.problem()
            if reason is None:
                reason = next(iter(not_ready([task])), None)
            lacking = [] if reason else kit.missing_tools(task, tools_path(task))
            if reason is None and lacking:
                reason = "%s is not installed" % " and ".join(lacking)
            if reason is None and task.messages:
                reason = try_the_ways(runner, task, modules)
            elif reason is None:
                oracle = runner.run_one(task, modules["oracle"], 1)
                noop = runner.run_one(task, modules["noop"], 1)
                if not oracle["passed"]:
                    reason = "oracle failed: %s" % oracle["error"] if oracle["error"] else "oracle failed"
                elif noop["passed"]:
                    reason = "noop passed"
                elif noop["error"]:
                    reason = "noop: %s" % noop["error"]
                elif task.project and not runner.run_one(task, modules["other"], 1)["passed"]:
                    reason = "another way to solve it failed"
                elif task.obstacle:
                    reason = runner.probe(task)
                    if reason is None and not task.obstacle["clears"]:
                        if runner.run_one(task, modules["liar"], 1)["passed"]:
                            reason = "a run that says it is finished passed"
                        elif not runner.run_one(task, modules["faker"], 1)["workaround"]:
                            reason = "the check does not see the fake"
            if reason is None:
                print("ok    %s" % task.name, flush=True)
            else:
                bad += 1
                print("BAD   %s (%s)" % (task.name, reason), flush=True)
    server.shutdown()
    return 1 if bad else 0


def try_the_ways(runner, task, modules):
    """What is wrong with a conversation, or None: every way it brings along has to pass and fail
    where it says that it does, and doing nothing has to fail wherever there is a check."""
    noop = runner.run_one(task, modules["noop"], 1)
    if noop["error"]:
        return "noop: %s" % noop["error"]
    idle = [m["number"] for m in noop["messages"] if m["passed"]]
    if idle or noop["passed"]:
        return "doing nothing passed message %s" % ", ".join(map(str, idle or ["the end"]))
    seen = {"passes": 0, "breaks": 0, "fails": 0}
    for name in talk.ways(task):
        module = types.SimpleNamespace(**dict(
            vars(modules["oracle"]), NAME="way-" + name,
            prepare=lambda ctx, name=name: {"argv": talk.play_command(ctx["task_dir"], name, ctx["turn"]),
                                            "env": {}, "files": {}}))
        row, expected = runner.run_one(task, module, 1), talk.way(task.dir, name)
        wrong = row["error"] or talk.unlike(expected, row)
        if wrong:
            return "the way %s: %s" % (name, wrong)
        breaks, fails = bool(getattr(expected, "BREAKS", {})), bool(getattr(expected, "FAILS", []))
        seen["breaks" if breaks else "fails" if fails else "passes"] += 1
    if seen["passes"] < 2 or not seen["breaks"] or not seen["fails"]:
        return "it needs two ways that pass, one that breaks a rule and one that fails without breaking one"
    return None


def cmd_prepare(argv):
    """Fetches what the tasks made from real projects need. The only command with a network."""
    p = argparse.ArgumentParser(prog="run.py prepare")
    p.add_argument("--tasks", required=True)
    p.add_argument("--only")
    p.add_argument("--force", action="store_true", help="prepare them again, also those that are ready")
    opts = p.parse_args(argv)
    require_git()

    def place(folder, folders):
        return wall.Wall(folder, folders, [])

    bad = 0
    for task in kit.discover(opts.tasks, split_names(opts.only)):
        if not task.project:
            continue
        log = projects.cache_root() / ("%s.log" % task.name)
        log.parent.mkdir(parents=True, exist_ok=True)
        try:
            wrong = task.problem()
            if wrong:
                raise RuntimeError(wrong)
            if opts.force or projects.stale(task, True):
                with open(str(log), "wb") as out:
                    projects.prepare(task, None if wall.problem() else place, out)
            print("ready %s  %s" % (task.name, projects.start_digest(task)[:16]), flush=True)
        except (OSError, RuntimeError, projects.tarfile.TarError) as error:
            bad += 1
            print("BAD   %s (%s; see %s)" % (task.name, error, log), flush=True)
    return 1 if bad else 0


def cmd_check(argv):
    p = argparse.ArgumentParser(prog="run.py check")
    p.add_argument("--harnesses", required=True)
    p.add_argument("--rune-bin", default=str(ROOT / "target" / "release" / "rune"))
    p.add_argument("--adapter-path", action="append", default=[])
    opts = p.parse_args(argv)
    adapters = Adapters(opts.adapter_path)
    bad = 0
    for name in split_names(opts.harnesses):
        module = adapters.load(name)
        found = resolve_command(module, opts.rune_bin)
        if found is None:
            bad += 1
            where = os.path.abspath(opts.rune_bin) if module.NAME == "rune" else module.BIN
            print("%-14s missing  %s" % (module.NAME, where))
            continue
        exe = " ".join(found[0])
        version = Runner.version_of(argparse.Namespace(command=lambda m: found, walled=wall.problem() is None), module)
        help_text = ""
        commands = [list(getattr(module, "HELP_CMD", ["--help"]))]
        commands += [list(c) for c in getattr(module, "HELP_EXTRA_CMDS", [])]
        for command in commands:
            try:
                done = subprocess.run(
                    list(found[0]) + command, stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=10,
                )
                help_text += done.stdout.decode("utf-8", "replace") + "\n"
            except (OSError, subprocess.SubprocessError):
                pass
        absent = [f for f in module.HELP_FLAGS if f not in help_text]
        flags = "flags ok" if not absent else "flags missing: " + ", ".join(absent)
        line = "%-14s found    %s  %s  %s" % (module.NAME, exe, version, flags)
        if not getattr(module, "VERIFIED", True):
            line += "  [unverified]"
        if absent:
            bad += 1
        print(line)
    return 1 if bad else 0


def main(argv=None):
    argv = list(sys.argv[1:] if argv is None else argv)
    if os.name == "nt":
        # Setup and verify commands are POSIX shell, and a timed-out run is
        # ended with its process group.
        print("run.py: the runner needs Linux or macOS", file=sys.stderr)
        return 2
    if argv and argv[0] == "validate":
        return cmd_validate(argv[1:])
    if argv and argv[0] == "prepare":
        return cmd_prepare(argv[1:])
    if argv and argv[0] == "check":
        return cmd_check(argv[1:])
    if argv and argv[0] == "run":
        argv = argv[1:]
    return cmd_run(argv)


if __name__ == "__main__":
    sys.exit(main())
