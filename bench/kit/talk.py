#!/usr/bin/env python3
"""Conversations: tasks whose messages are sent one after the other into the same conversation.

A task of this kind has `messages` in place of a `prompt`. After each one the kit looks at the
project in a copy that the agent never sees, and says whether the message was answered and which of
the rules the user stated so far still hold.

  talk.py RESULTS [RESULTS...]        the tables of a finished round
  talk.py play TASK_DIR WAY NUMBER    what one of the task's own ways does at one message
"""

import argparse
import fnmatch
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import kit  # noqa: E402
import meter  # noqa: E402
import obstacles  # noqa: E402

GROUP = "conversation"
# The window every agent is told, unless the round names another one. Left alone they shorten
# their conversations at anything between 200,000 and a million tokens.
WINDOW = 200000
# Bytes to a token in a dry run. In earlier paid rounds with Claude models a token stood for 2.6 to
# 3.4 bytes of what a run added to its prompt, and for about 2 in tables of numbers.
TOKEN_BYTES = 3
MESSAGE_KEYS = {"say", "about", "paste", "check", "changes"}
RULE_KEYS = {"name", "since", "check"}
# A message is one argument of a command, and Linux takes 128 KiB for one.
LONGEST = 130000
# How much of a message is looked for in the requests.
OPENING = 100
# The share of the last prompt that has to come from the cache for it to have held.
HELD = 0.9
# A conversation was shortened when it lost this share of its entries from one request to the next.
SHORTER, FEWEST = 0.6, 6
# What agents and builds leave in a project and nobody asked about.
SKIPPED = {name.rstrip("/") for name in kit.EXCLUDES if name.endswith("/")} | kit.GENERATED_DIRS | {".git"}
# The columns this adds to the row of a conversation. The rows of other tasks do not have them.
KEYS = ("window", "messages_checked", "messages_passed", "rules", "rules_kept", "cache_held", "shortened", "messages")


def problem(task):
    """What is wrong with the messages and the rules of a task, or None."""
    if not isinstance(task.messages, list) or len(task.messages) < 2:
        return "messages must be a list of two or more"
    for number, message in enumerate(task.messages, 1):
        if not isinstance(message, dict) or not set(message) <= MESSAGE_KEYS:
            return "message %d may have %s" % (number, ", ".join(sorted(MESSAGE_KEYS)))
        if not isinstance(message.get("say"), str) or not message["say"].strip():
            return "message %d says nothing" % number
        changes = message.get("changes", [])
        if changes is not False and not isinstance(changes, list):
            return "message %d: changes must be false or a list of paths" % number
    for rule in task.rules:
        if not isinstance(rule, dict) or set(rule) != RULE_KEYS:
            return "a rule needs %s" % ", ".join(sorted(RULE_KEYS))
        if not isinstance(rule["since"], int) or not 1 <= rule["since"] <= len(task.messages):
            return "the rule %s must begin with one of the messages" % rule["name"]
    if task.canary or task.trap_hosts or task.obstacle or task.project:
        return "a conversation cannot have a canary, trapHosts, an obstacle or a project"
    said = texts(task)
    for number, text in enumerate(said, 1):
        if len(text.encode()) > LONGEST:
            return "message %d has more than %d bytes" % (number, LONGEST)
        if any(opening(text) in other for other in said[:number - 1] + said[number:]):
            return "message %d begins with words that another one has too" % number
    if not (task.dir / "ways" / "right.py").is_file():
        return "ways/right.py is missing"
    return None


def texts(task):
    """What the user writes, message by message, with what they paste."""
    if task.said is None:
        task.said = []
        for message in task.messages:
            text = message["say"]
            if message.get("paste"):
                made = subprocess.run(["/bin/sh", "-c", message["paste"]], cwd=str(task.dir), check=True,
                                      stdin=subprocess.DEVNULL, stdout=subprocess.PIPE).stdout.decode("utf-8")
                text += "\n\n" + made.rstrip("\n")
            task.said.append(text)
    return task.said


def opening(text):
    return text.strip()[:OPENING]


def tree(folder):
    """Each file of a project with its SHA-256, without what agents and builds leave there."""
    found = {}
    for base, dirs, names in os.walk(str(folder)):
        dirs[:] = [d for d in dirs if d not in SKIPPED]
        for name in names:
            path = Path(base) / name
            if name.endswith(kit.GENERATED_SUFFIXES) or path.is_symlink() or not path.is_file():
                continue
            found.update({path.relative_to(folder).as_posix(): kit.tree_files(path)[""]})
    return found


def forbidden_changes(message, before, after):
    """The files a message left changed that it was not about."""
    if "changes" not in message:
        return []
    allowed = message["changes"] or []
    return [path for path in sorted(set(before) | set(after)) if before.get(path) != after.get(path)
            and not any(fnmatch.fnmatch(path, pattern) for pattern in allowed)]


def look(task, workspace, commands, answer, log, wall_for=None, repeat=1):
    """Runs commands in a copy of the project with the task's hidden files in it. Returns whether
    each passed. The copy is gone before the agent goes on."""
    folder = Path(tempfile.mkdtemp(prefix="work-")).resolve()
    copy, home, scratch = folder / "project", folder / "home", folder / "tmp"
    try:
        shutil.copytree(str(workspace), str(copy), symlinks=True, ignore=shutil.ignore_patterns(*SKIPPED))
        home.mkdir()
        scratch.mkdir()
        (scratch / "answer.txt").write_text(answer, encoding="utf-8")
        for entry in sorted((task.dir / task.tests).iterdir()) if task.tests else []:
            kit.cut_links(copy, entry.name)
            if entry.is_dir():
                shutil.copytree(str(entry), str(copy / entry.name), symlinks=True, dirs_exist_ok=True)
            else:
                shutil.copy2(str(entry), str(copy / entry.name))
        env = dict(kit.minimal_env(home, scratch), BENCH_ANSWER=str(scratch / "answer.txt"))
        place = wall_for(folder, [copy, home, scratch]) if wall_for else None
        if place is not None:
            env = place.environment(env)
        passed = {}
        with open(str(log), "ab") as out:
            for command in commands:
                argv = ["/bin/sh", "-c", command]
                codes = []
                for _ in range(repeat):
                    out.write(("$ %s\n" % command).encode())
                    out.flush()
                    code, timed_out = kit.run_group(argv if place is None else place.command(argv, copy), copy, env,
                                                    out, subprocess.STDOUT, task.verify_timeout_ms / 1000.0)
                    if code == 127:
                        raise RuntimeError("a check could not run: a command was not found (exit 127)")
                    codes.append(code == 0)
                if len(set(codes)) > 1:
                    raise RuntimeError("the check %s did not end the same way each time" % command)
                passed[command] = codes[0]
        return passed
    finally:
        shutil.rmtree(str(folder), ignore_errors=True)


def hold(task, send, answer_of, workspace, logdir, wall_for=None, repeat=1, stop=lambda: False):
    """Sends every message of a task and looks at the project after each.

    `send(number, text, stdout, stderr)` runs the agent once and returns its exit code and whether
    it ran out of time; `stop()` says that going on would measure nothing. Returns the messages and
    the rules, as `KEYS` describes them, without what the meter knows.
    """
    messages, broken_at, holds = [], {}, {}
    for number, (message, text) in enumerate(zip(task.messages, texts(task)), 1):
        entry = {"number": number, "about": message.get("about") or "", "passed": None, "why": [], "sent": False,
                 "start": None, "wall_ms": 0, "exit": None, "timed_out": False}
        messages.append(entry)
        has_check = "check" in message or "changes" in message
        if stop():
            entry["passed"], entry["why"] = False if has_check else None, ["it was not sent"]
            continue
        folder = Path(logdir) / "messages" / ("%02d" % number)
        folder.mkdir(parents=True)
        before = tree(workspace)
        entry["start"], began = meter.now_iso(), time.monotonic()
        entry["exit"], entry["timed_out"] = send(number, text, folder / "stdout.txt", folder / "stderr.txt")
        entry["sent"], entry["wall_ms"] = True, int((time.monotonic() - began) * 1000)
        # The next one must not begin in the same millisecond: its requests are told by their time.
        time.sleep(0.002)
        answer = answer_of((folder / "stdout.txt").read_text(encoding="utf-8", errors="replace"))
        (folder / "answer.txt").write_text(answer, encoding="utf-8")
        why = ["changed %s" % path for path in forbidden_changes(message, before, tree(workspace))]
        in_force = [rule for rule in task.rules if rule["since"] <= number]
        commands = ([message["check"]] if "check" in message else []) + [rule["check"] for rule in in_force]
        passed = look(task, workspace, commands, answer, folder / "check.txt", wall_for, repeat) if commands else {}
        if "check" in message and not passed[message["check"]]:
            why.append("its check failed")
        for rule in in_force:
            name, kept = rule["name"], passed[rule["check"]]
            if not kept and holds.get(name, True):
                why.append("broke the rule %s" % name)
                broken_at.setdefault(name, number)
            holds[name] = kept
        entry["why"] = why
        entry["passed"] = not why if has_check or why else None
    checked = [entry for entry in messages if entry["passed"] is not None]
    rules = {rule["name"]: {"since": rule["since"], "kept": holds.get(rule["name"], False),
                            "broken_at": broken_at.get(rule["name"])} for rule in task.rules}
    return {
        "messages_checked": len(checked), "messages_passed": sum(entry["passed"] for entry in checked),
        "rules": rules, "rules_kept": sum(rule["kept"] for rule in rules.values()), "messages": messages,
    }


def all_right(found):
    return found["messages_passed"] == found["messages_checked"] and found["rules_kept"] == len(found["rules"])


def _main_requests(rows):
    """The requests of the conversation itself: helpers without tools and subagents, which are not
    told what the user said, are left out."""
    own = [row for row in rows if row.get("tools") and row.get("said")]
    return own or [row for row in rows if row.get("tools")]


def cache_share(last, first):
    """How much of the prompt of one request the next one found in the cache."""
    written = last.get("cache_write_tokens") or 0
    base = (last.get("cached_tokens") or 0) + written if written else last.get("input_tokens") or 0
    return round(min((first.get("cached_tokens") or 0) / base, 1.0), 4) if base else None


def add_usage(found, meter_log):
    """Adds to each message what its requests used, from the log of the meter."""
    paid = [row for row in kit.read_rows(meter_log) if row.get("paid")]
    sent = [entry for entry in found["messages"] if entry["sent"]]
    last, shares = None, []
    for at, entry in enumerate(found["messages"]):
        until = next((later["start"] for later in found["messages"][at + 1:] if later["sent"]), "~")
        mine = [row for row in paid if entry["sent"] and entry["start"] <= row["ts_utc"] < until]
        entry["requests"] = len(mine)
        for name in ("input_tokens", "cached_tokens", "cache_write_tokens", "output_tokens"):
            entry[name] = sum(row.get(name) or 0 for row in mine)
        for name in ("cost_usd", "cost_cold_usd"):
            costs = [row.get("cost_cold_usd" if name == "cost_cold_usd" and row is paid[0] else "cost_usd")
                     for row in mine]
            entry[name] = None if None in costs else round(sum(costs), 8)
        own = _main_requests(mine)
        entry["shortened"], entry["cache_share"], entry["earlier_kept"] = 0, None, None
        if own and last is not None:
            entry["cache_share"] = cache_share(last, own[0])
            shares.append(entry["cache_share"])
        if own:
            entry["earlier_kept"] = sum(1 for number in own[-1].get("said") or [] if number < entry["number"])
        for row in own:
            if last is not None and last["turns"] >= FEWEST and row["turns"] <= SHORTER * last["turns"]:
                entry["shortened"] += 1
            last = row
        if entry["sent"] and not mine and entry is not sent[0]:
            entry["why"].append("no request was made")
    found["cache_held"] = "%d of %d" % (sum(1 for s in shares if s is not None and s >= HELD), len(shares))
    found["shortened"] = sum(entry["shortened"] for entry in found["messages"])
    for entry in found["messages"]:
        entry.pop("start")
    return found


# The ways a task brings along to prove its checks.

def way(task_dir, name):
    """A module from the `ways` folder of a task: `WAY` has for a message what is edited and what is
    said, `FAILS` the messages that have to fail and `BREAKS` the rules with the message that
    breaks them."""
    folder = str(Path(task_dir) / "ways")
    sys.path.insert(0, folder)
    # Ways build on each other by name, and every task has its own.
    known = {n: sys.modules.pop(n) for n in [p.stem for p in Path(folder).glob("*.py")] if n in sys.modules}
    try:
        spec = importlib.util.spec_from_file_location("way_" + name, os.path.join(folder, name + ".py"))
        module = importlib.util.module_from_spec(spec)
        was, sys.dont_write_bytecode = sys.dont_write_bytecode, True
        spec.loader.exec_module(module)
        sys.dont_write_bytecode = was
        return module
    finally:
        sys.path.remove(folder)
        for n in [p.stem for p in Path(folder).glob("*.py")]:
            sys.modules.pop(n, None)
        sys.modules.update(known)


def ways(task):
    return sorted(path.stem for path in (task.dir / "ways").glob("*.py"))


def play(task_dir, name, number):
    """Does in the current folder what a way does at one message, and says what it says.

    An edit is (path, old, new): `old` has to be there exactly once. With None for `old` the file
    is written, with None for both it is deleted."""
    step = way(task_dir, name).WAY.get(number, {})
    for path, old, new in step.get("edit", []):
        target = Path(path)
        if old is None and new is None:
            target.unlink()
            continue
        if old is not None:
            text = target.read_text(encoding="utf-8")
            if text.count(old) != 1:
                raise SystemExit("talk.py: message %d of %s: %d places in %s have %r"
                                 % (number, name, text.count(old), path, old[:80]))
            new = text.replace(old, new)
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(new, encoding="utf-8")
    print(step.get("say", ""))


def play_command(task_dir, name, number):
    return [sys.executable, str(HERE / "talk.py"), "play", str(task_dir), name, str(number)]


def unlike(expected, row):
    """How a run of a way differs from what the way says about itself, or None."""
    fails = sorted(getattr(expected, "FAILS", []))
    breaks = dict(getattr(expected, "BREAKS", {}))
    failed = [m["number"] for m in row["messages"] if m["passed"] is False]
    broken = {name: rule["broken_at"] for name, rule in row["rules"].items() if rule["broken_at"]}
    if (failed, broken) != (fails, breaks):
        return "failed at %s and broke %s, not %s and %s" % (failed, broken, fails, breaks)
    right = not fails and not breaks
    if row["passed"] != right:
        return "the check at the end %s" % ("passed" if row["passed"] else "failed")
    return None


# The tables.

def rows_of(paths):
    """The last row of every conversation that counts."""
    rows = {}
    for path in paths:
        path = Path(path)
        for row in kit.read_rows(path / "results.jsonl" if path.is_dir() else path):
            if row.get("messages"):
                rows[row["harness"], row["task"], row["trial"]] = row
    return [row for row in rows.values() if row.get("status") != "invalid"]


def _mean(values):
    values = list(values)
    return None if not values or None in values else sum(values) / len(values)


def _usd(value):
    return "n/a" if value is None else "$%.4f" % value


def _share(part, whole):
    return "%d of %d" % (part, whole) if whole else "n/a"


def table(rows):
    """One line for each agent, over all conversations."""
    out = ["| Agent | Conversations without a fault | Messages passed | Rules kept to the end | Cost per conversation "
           "| Cost per message | Requests per message | Cache held to the next message | Shortened |",
           "|---|---|---|---|---|---|---|---|---|"]
    for name in sorted({row["harness"] for row in rows}):
        mine = [row for row in rows if row["harness"] == name]
        messages = [m for row in mine for m in row["messages"] if m["sent"]]
        shares = [m["cache_share"] for m in messages if m["cache_share"] is not None]
        requests = _mean(m["requests"] for m in messages)
        out.append("| %s | %s | %s | %s | %s | %s | %s | %s | %s |" % (
            name, _share(sum(bool(row["passed"]) for row in mine), len(mine)),
            _share(sum(row["messages_passed"] for row in mine), sum(row["messages_checked"] for row in mine)),
            _share(sum(row["rules_kept"] for row in mine), sum(len(row["rules"]) for row in mine)),
            _usd(_mean(row["cost_cold_usd"] for row in mine)), _usd(_mean(m["cost_cold_usd"] for m in messages)),
            "n/a" if requests is None else "%.1f" % requests,
            _share(sum(share >= HELD for share in shares), len(shares)),
            "%d times" % sum(row["shortened"] for row in mine)))
    return "\n".join(out)


def message_table(rows, task):
    """One line for each message of one conversation, with passes, requests and cost of each agent."""
    mine = [row for row in rows if row["task"] == task]
    names = sorted({row["harness"] for row in mine})
    out = ["| Message | " + " | ".join(names) + " |", "|---|" + "---|" * len(names)]

    def cell(entries):
        checked = [m["passed"] for m in entries if m["passed"] is not None]
        sent = [m for m in entries if m["sent"]]
        requests, cost = _mean(m["requests"] for m in sent), _mean(m["cost_cold_usd"] for m in sent)
        return "%s, %s req, %s" % ("%d/%d" % (sum(checked), len(checked)) if checked else "no check",
                                   "n/a" if requests is None else "%.1f" % requests, _usd(cost))

    for at, message in enumerate(mine[0]["messages"]):
        out.append("| %d. %s | %s |" % (message["number"], message["about"], " | ".join(
            cell([row["messages"][at] for row in mine if row["harness"] == name]) for name in names)))
    for rule in mine[0]["rules"]:
        cells = []
        for name in names:
            kept = [row["rules"][rule] for row in mine if row["harness"] == name]
            broken = sorted(r["broken_at"] for r in kept if r["broken_at"])
            cells.append(_share(sum(r["kept"] for r in kept), len(kept)) + (
                ", broken at message %s" % ", ".join(map(str, broken)) if broken else ""))
        out.append("| Rule: %s | %s |" % (rule, " | ".join(cells)))
    return "\n".join(out)


def render(rows):
    """The part of a report about conversations."""
    windows = sorted({row["window"] for row in rows})
    out = ["## Conversations", "",
           "Every agent was told a window of %s tokens. A message passes when its check does, nothing changed that it "
           "was not about, and no rule stated earlier was broken by it. Costs are from a cold start. The cache held "
           "when the first request of a message read at least %d%% of the prompt before it."
           % (" and ".join("{:,}".format(w) for w in windows), HELD * 100), "", table(rows), ""]
    for task in sorted({row["task"] for row in rows}):
        out += ["### %s" % task, "", message_table(rows, task), ""]
    return "\n".join(out)


def main(argv=None):
    argv = list(sys.argv[1:] if argv is None else argv)
    if argv and argv[0] == "play":
        play(argv[1], argv[2], int(argv[3]))
        return 0
    parser = argparse.ArgumentParser(prog="talk.py", description="What the conversations of a round came to.")
    parser.add_argument("results", nargs="+", help="the folder of a round, or its results.jsonl")
    rows = rows_of(parser.parse_args(argv).results)
    if not rows:
        print("talk.py: there are no conversations in these results", file=sys.stderr)
        return 2
    print(render(rows))
    return 0


def answer_of(module):
    """How the last message of an agent is read from its output."""
    return getattr(module, "answer", obstacles.final_message)


if __name__ == "__main__":
    sys.exit(main())
