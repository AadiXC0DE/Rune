#!/usr/bin/env python3
"""Compares what the meter counted with what the provider charged.

  bill.py RESULTS_DIR --billed USD [--within PERCENT]
  bill.py RESULTS_DIR --input N --cache-write N --cache-read N --output N [--within PERCENT]

Give a round its own API key, so that the provider's usage page can show that key alone. Tokens
are the better check: the page counts them exactly, while an amount under a dollar is rounded to
the cent. `--input` is what was neither read from the cache nor written to it.

Every request of the round counts, those of runs that were made again included. The result is
written to `bill.json` beside the results. Exits 1 when the two differ by more than `--within`
percent (2 by default) or when a request could not be priced.
"""

import argparse
import json
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import kit  # noqa: E402


def metered(results, path=""):
    """The totals of every request the meters of a round logged, or of those to one path."""
    total = {"requests": 0, "unpriced": 0, "usd": 0.0, "input": 0, "cache_write": 0, "cache_read": 0, "output": 0}
    logs = sorted((Path(results) / "logs").rglob("requests.jsonl"))
    if not logs:
        raise SystemExit("bill.py: no request logs under %s" % results)
    for log in logs:
        for row in kit.read_rows(log):
            if not row.get("paid") or not row["path"].split("?", 1)[0].endswith(path):
                continue
            total["requests"] += 1
            total["unpriced"] += bool(row.get("usage_problem"))
            total["usd"] += row.get("cost_usd") or 0.0
            read, written = row["cached_tokens"], row["cache_write_tokens"]
            total["input"] += row["input_tokens"] - read - written
            total["cache_write"] += written
            total["cache_read"] += read
            total["output"] += row["output_tokens"]
    total["usd"] = round(total["usd"], 6)
    return total


def compare(total, billed, within):
    """One line per given number: (name, metered, billed, difference in percent, close enough)."""
    lines = []
    for name, theirs in billed.items():
        ours = total[name]
        off = 0.0 if ours == theirs else 100.0 * (ours - theirs) / theirs if theirs else float("inf")
        lines.append({"name": name, "metered": ours, "billed": theirs, "off_percent": round(off, 3),
                      "ok": abs(off) <= within})
    return lines


def main(argv=None):
    p = argparse.ArgumentParser(prog="bill.py", description="Compares the meter with the provider's bill.")
    p.add_argument("results")
    p.add_argument("--billed", type=float, metavar="USD", dest="usd")
    for name in ("input", "cache-write", "cache-read", "output"):
        p.add_argument("--" + name, type=int, metavar="TOKENS")
    p.add_argument("--within", type=float, default=2.0, metavar="PERCENT")
    args = p.parse_args(argv)
    names = ("usd", "input", "cache_write", "cache_read", "output")
    billed = {name: getattr(args, name) for name in names if getattr(args, name) is not None}
    if not billed:
        p.error("give what the provider's usage page says: --billed, or the token counts")
    total = metered(args.results)
    lines = compare(total, billed, args.within)
    good = all(line["ok"] for line in lines) and not total["unpriced"]
    for line in lines:
        print("%-12s metered %-14s billed %-14s %+.2f%%  %s" % (
            line["name"], line["metered"], line["billed"], line["off_percent"], "ok" if line["ok"] else "OFF"))
    if total["unpriced"]:
        print("%d of %d requests could not be priced" % (total["unpriced"], total["requests"]))
    print("the meter and the bill agree within %g%%" % args.within if good
          else "do not use these results: the meter and the bill do not agree within %g%%" % args.within)
    record = {"checked_utc": kit.utc_now(), "within_percent": args.within, "ok": good, "metered": total,
              "lines": lines}
    (Path(args.results) / "bill.json").write_text(json.dumps(record, indent=2) + "\n", encoding="utf-8")
    return 0 if good else 1


if __name__ == "__main__":
    sys.exit(main())
