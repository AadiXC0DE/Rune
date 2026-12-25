#!/usr/bin/env python3
"""Puts the numbers of the published rounds into site/benchmarks.html.

    python3 scripts/benchmark_page.py           writes them
    python3 scripts/benchmark_page.py --check   exits 1 when the page has others

Everything between the marks in the page comes from bench/rounds: the tables of the result pages,
and the rows beside them. Nothing on the page is typed in by hand that a file there knows better.
Standard library only.
"""

import csv
import html
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
ROUNDS = ROOT / "bench/rounds"
PAGE = ROOT / "site/benchmarks.html"
SOURCE = "https://github.com/AadiXC0DE/Rune/blob/main/bench/rounds/"

# The order of the page. `runs` are shown one by one, `talks` message by message.
ORDER = [
    ("haiku", "Small model", "runs"),
    ("sonnet", "Larger model", "runs"),
    ("projects", "Real projects", "runs"),
    ("conversations", "Long conversations", "talks"),
]
MODELS = {"claude-haiku-5-5": "Claude Haiku 5.5", "claude-sonnet-5-6": "Claude Sonnet 5.6"}
AGENTS = {"rune": "Rune", "pi": "pi", "opencode": "opencode", "claude-code": "Claude Code"}


def fail(message):
    raise SystemExit(f"benchmark_page: {message}")


def found(pattern, text, what):
    match = re.search(pattern, text)
    return match if match else fail(f"no {what}")


def number(text):
    return float(re.sub(r"[^0-9.]", "", text))


def table(text, name):
    """The agents of the first table of a result page, Rune first and the others in its order."""
    lines = [line for line in text.splitlines() if line.startswith("|")]
    heads = [cell.strip() for cell in lines[0].strip("|").split("|")]
    agents = []
    for line in lines[2:]:
        cells = [cell.strip() for cell in line.strip("|").split("|")]
        if len(cells) != len(heads):
            break
        # A second arm of the same agent only shows how far equal runs differ.
        if cells[0] == "Rune again":
            continue
        row = dict(zip(heads, cells))
        bare = re.sub(r"\*| [0-9.]+$", "", cells[0])
        done = found(r"(\d+) of (\d+)", next(v for k, v in row.items() if k in ("Solved", "Messages passed")),
                     f"count of {bare} in {name}")
        ratio = next(v for k, v in row.items() if "gainst Rune" in k)
        between = re.findall(r"[0-9.]+", row["95% interval"])
        agents.append({
            "name": bare,
            "version": (re.search(r"[0-9.]+$", cells[0]) or [""])[0],
            "done": int(done[1]), "of": int(done[2]),
            "ratio": number(ratio) if ratio else None,
            "low": float(between[0]) if between else None,
            "high": float(between[1]) if between else None,
            "cost": number(next(v for k, v in row.items() if k.startswith("Cost per"))),
            "requests": number(next(v for k, v in row.items() if k.startswith("Requests"))),
            "seconds": number(next(v for k, v in row.items() if k.startswith("Median time"))),
        })
    if sorted(agent["name"] for agent in agents) != sorted(AGENTS.values()):
        fail(f"{name} has the agents {[agent['name'] for agent in agents]}")
    return sorted(agents, key=lambda agent: agent["name"] != "Rune")


def rows(name):
    with open(ROUNDS / f"{name}.csv", encoding="utf-8", newline="") as source:
        return list(csv.DictReader(source))


def short(value, digits):
    return float(f"{float(value):.{digits}g}")


def runs_of(name):
    """Every run by task: agent, trial, solved, dollars from a cold start, requests, seconds."""
    tasks = {}
    for row in rows(name):
        if row["harness"] not in AGENTS:
            continue
        tasks.setdefault(row["task"], []).append([
            AGENTS[row["harness"]], int(row["trial"]), int(row["passed"] == "True"),
            short(row["cost_cold_usd"], 3), int(row["requests"]), round(int(row["wall_ms"]) / 1000)])
    order = {agent: at for at, agent in enumerate(AGENTS.values())}
    return [{"task": task, "runs": sorted(runs, key=lambda run: (order[run[0]], run[1]))}
            for task, runs in sorted(tasks.items())]


def talks_of(name):
    """Every conversation: what each message is about, and how each agent did with it."""
    talks = {}
    for row in rows(name):
        talk = talks.setdefault(row["task"], {"about": {}, "said": {}})
        at = int(row["number"])
        talk["about"][at] = row["about"]
        lane = talk["said"].setdefault((list(AGENTS).index(row["harness"]), int(row["trial"])), {})
        lane[at] = [int(row["passed"] == "True"), short(row["cost_cold_usd"], 3), int(row["requests"])]
    return [{"task": task, "about": [talk["about"][at] for at in sorted(talk["about"])],
             "lanes": [{"agent": list(AGENTS.values())[agent], "trial": trial,
                        "messages": [lane[at] for at in sorted(lane)]}
                       for (agent, trial), lane in sorted(talk["said"].items())]}
            for task, talk in sorted(talks.items())]


def attempts():
    """The practice conversation Rune lost, as often as it was tried."""
    tries = {}
    for row in rows("conversations-practice"):
        entry = tries.setdefault(int(row["attempt"]), {
            "commit": found(r"([0-9a-f]{8})[0-9a-f]*\)", row["harness_version"], "commit of an attempt")[1],
            "about": [], "messages": []})
        entry["about"].append(row["about"])
        entry["messages"].append([int(row["passed"] == "True"), short(row["cost_usd"], 3), int(row["requests"])])
    return [tries[at] for at in sorted(tries)]


def collect():
    data = {"rounds": [], "runs": {}, "talks": [], "attempts": attempts()}
    for name, title, kind in ORDER:
        page = f"{name}-four-agents"
        text = (ROUNDS / f"{page}-results.md").read_text(encoding="utf-8")
        flat = " ".join(text.split())
        first = rows(page)[0]
        # A second arm of Rune is no run of the comparison, and was made all the same.
        made = len(rows(page)) if kind == "runs" else len({(r["harness"], r["task"], r["trial"]) for r in rows(page)})
        data["rounds"].append({
            "id": name, "short": title, "kind": kind,
            "model": MODELS[first["model"]],
            "date": found(r"Made on (\d+ \w+ \d{4})", flat, f"date in {page}")[1],
            "spent": float(found(r"cost ([0-9.]+) dollars", flat, f"cost in {page}")[1]),
            "commit": found(r"commit `([0-9a-f]+)`", flat, f"commit in {page}")[1],
            "made": made,
            # Whether the differences pass the test of the rules, in the words of the results.
            "clear": "All three differences pass the test" in flat,
            "agents": table(text, page),
        })
        if kind == "runs":
            data["runs"][name] = runs_of(page)
        else:
            data["talks"] = talks_of(page)
    return data


def money(value):
    return f"${value:.4f}" if value < 0.01 else f"${value:.3f}"


def table_html(entry):
    """The table of a round, which needs no script."""
    said = "Messages passed" if entry["kind"] == "talks" else "Solved"
    unit = "conversation" if entry["kind"] == "talks" else "run"
    per = "message" if entry["kind"] == "talks" else "run"
    heads = ["", said, "Cost against Rune", "95% interval", f"Cost per {unit}", f"Requests per {per}", f"Median time per {per}"]
    out = ["<table>", "<thead><tr>" + "".join(f'<th scope="col">{head}</th>' for head in heads) + "</tr></thead>", "<tbody>"]
    for agent in entry["agents"]:
        name = html.escape(f"{agent['name']} {agent['version']}".strip())
        cells = [f"{agent['done']} of {agent['of']}",
                 f"{agent['ratio']:.2f} times" if agent["ratio"] else "",
                 f"{agent['low']:.2f} to {agent['high']:.2f}" if agent["low"] else "",
                 money(agent["cost"]), f"{agent['requests']:g}", f"{agent['seconds']:g} s"]
        out.append(f'<tr><th scope="row">{name}</th>' + "".join(f"<td>{cell}</td>" for cell in cells) + "</tr>")
    return "\n".join(out + ["</tbody>", "</table>"])


def fill(page, data):
    def put(mark, body):
        nonlocal page
        begin, end = f"<!-- {mark} -->", f"<!-- /{mark} -->"
        if page.count(begin) != 1 or page.count(end) != 1:
            fail(f"site/benchmarks.html needs {begin} and {end} once")
        head, rest = page.split(begin)
        page = head + begin + body + end + rest.split(end, 1)[1]

    rounds = data["rounds"]
    put("made", str(sum(entry["made"] for entry in rounds)))
    put("spent", f"{sum(entry['spent'] for entry in rounds):.2f}")
    put("messages", str(sum(len(lane["messages"]) for talk in data["talks"] for lane in talk["lanes"])))
    for entry in rounds:
        put(f"facts {entry['id']}",
            f"{entry['model']}, {entry['date']}. {entry['made']} {'conversations' if entry['kind'] == 'talks' else 'runs'}, "
            f"${entry['spent']:.2f}. Rune at <a href=\"https://github.com/AadiXC0DE/Rune/commit/{entry['commit']}\">"
            f"<code>{entry['commit'][:8]}</code></a>.")
        put(f"table {entry['id']}", "\n" + table_html(entry) + "\n")
    # A closing tag inside the data would end the element.
    body = json.dumps(data, ensure_ascii=False, separators=(",", ":")).replace("</", "<\\/")
    put("data", f'<script type="application/json" id="data">{body}</script>')
    return page


def main(argv):
    if argv not in ([], ["--check"]):
        fail("usage: benchmark_page.py [--check]")
    old = PAGE.read_text(encoding="utf-8")
    new = fill(old, collect())
    if argv:
        if old != new:
            fail("site/benchmarks.html is not what bench/rounds says; run scripts/benchmark_page.py")
        print("site/benchmarks.html agrees with bench/rounds")
        return
    PAGE.write_text(new, encoding="utf-8", newline="\n")
    print(f"wrote {PAGE.relative_to(ROOT)}, {len(new) // 1024} KB")


if __name__ == "__main__":
    main(sys.argv[1:])
