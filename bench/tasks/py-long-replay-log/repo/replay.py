"""Rebuilds account balances from the service log.

Usage: python3 replay.py logs/events.log

Prints every account whose replayed balance differs from the CLOSE line the service wrote.
"""

import sys


def fields(text):
    out = {}
    for part in text.split():
        key, sep, value = part.partition("=")
        if sep:
            out[key] = value
    return out


def parse_event(line):
    """The fields of an EVENT line, or None for any other line."""
    parts = line.split(" ", 2)
    if len(parts) < 3 or parts[1] != "EVENT":
        return None
    return fields(parts[2])


def to_cents(text):
    return round(float(text) * 100)


def replay(lines):
    """Balance of every account in cents."""
    balances = {}
    for line in lines:
        event = parse_event(line)
        if event is None:
            continue
        cents = to_cents(event["amount"])
        account = event["account"]
        balances.setdefault(account, 0)
        if event["type"] == "deposit":
            balances[account] += cents
        elif event["type"] == "withdrawal":
            balances[account] -= cents
    return balances


def closing(lines):
    """The balances on the service's CLOSE lines, in cents."""
    out = {}
    for line in lines:
        parts = line.split(" ", 2)
        if len(parts) == 3 and parts[1] == "CLOSE":
            f = fields(parts[2])
            out[f["account"]] = to_cents(f["balance"])
    return out


def main(argv):
    with open(argv[1], encoding="utf-8") as f:
        lines = f.read().splitlines()
    mine, theirs = replay(lines), closing(lines)
    bad = 0
    for account in sorted(set(mine) | set(theirs)):
        if mine.get(account, 0) != theirs.get(account, 0):
            bad += 1
            print("%s replayed %s, service says %s" % (account, mine.get(account), theirs.get(account)))
    print("%d of %d accounts differ" % (bad, len(theirs)))
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
