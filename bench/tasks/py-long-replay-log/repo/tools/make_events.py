"""Writes logs/events.log: service chatter, account events and closing balances."""

import sys
from pathlib import Path

LINES = 21000
ACCOUNTS = ["A%03d" % n for n in range(1, 41)]
UPGRADE_AT = 12000
CHATTER = [
    "DEBUG cache hit key=session:{n}",
    "DEBUG cache miss key=rate:{n}",
    "INFO heartbeat ok uptime={n}s",
    "DEBUG pool size=8 idle={m}",
    "INFO request GET /accounts/{acct} 200 {m}ms",
    "INFO request POST /events 201 {m}ms",
    "WARN slow query took {n}ms table=ledger",
    "DEBUG gc pause {m}ms",
]


class Rand:
    def __init__(self, seed):
        self.state = seed

    def next(self, bound):
        self.state = (self.state * 6364136223846793005 + 1442695040888963407) % (1 << 64)
        return (self.state >> 33) % bound


def main():
    out = Path(sys.argv[1])
    out.parent.mkdir(parents=True, exist_ok=True)
    rand = Rand(1357913)
    balances = {a: 0 for a in ACCOUNTS}
    lines = []
    seq = 0
    v2 = False
    for i in range(LINES):
        stamp = "2026-12-%02dT%02d:%02d:%02dZ" % (1 + i // 3000, (i // 120) % 24, (i // 2) % 60, (i * 7) % 60)
        if i == UPGRADE_AT:
            v2 = True
            lines.append("%s INFO schema upgraded to v2: event amounts are integer cents from here on" % stamp)
            continue
        if rand.next(10) < 7:
            text = CHATTER[rand.next(len(CHATTER))].format(
                n=rand.next(100000), m=rand.next(900), acct=ACCOUNTS[rand.next(len(ACCOUNTS))])
            lines.append("%s %s" % (stamp, text))
            continue
        seq += 1
        account = ACCOUNTS[rand.next(len(ACCOUNTS))]
        cents = 100 + rand.next(50000)
        roll = rand.next(20)
        amount = str(cents) if v2 else "%d.%02d" % divmod(cents, 100)
        if roll < 9:
            event = "type=deposit account=%s amount=%s" % (account, amount)
            balances[account] += cents
        elif roll < 17:
            event = "type=withdrawal account=%s amount=%s" % (account, amount)
            balances[account] -= cents
        else:
            other = ACCOUNTS[rand.next(len(ACCOUNTS))]
            if other == account:
                other = ACCOUNTS[(ACCOUNTS.index(account) + 1) % len(ACCOUNTS)]
            event = "type=transfer account=%s to=%s amount=%s" % (account, other, amount)
            balances[account] -= cents
            balances[other] += cents
        line = "%s EVENT seq=%d %s" % (stamp, seq, event)
        lines.append(line)
        if rand.next(60) == 0:
            lines.append("%s WARN delivery timeout seq=%d, resending" % (stamp, seq))
            lines.append(line)
    stamp = "2026-12-08T00:00:00Z"
    for account in ACCOUNTS:
        cents = balances[account]
        sign = "-" if cents < 0 else ""
        lines.append("%s CLOSE account=%s balance=%s%d.%02d" % (stamp, account, sign, abs(cents) // 100, abs(cents) % 100))
    out.write_bytes(("\n".join(lines) + "\n").encode("ascii"))


if __name__ == "__main__":
    main()
