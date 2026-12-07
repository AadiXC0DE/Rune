"""Writes the transactions export used by the rollup (deterministic, about 1.4 MB)."""

import sys
from pathlib import Path

ROWS = 26000
REGIONS = ["north", "south", "east", "west", "central"]


class Rand:
    def __init__(self, seed):
        self.state = seed

    def next(self, bound):
        self.state = (self.state * 6364136223846793005 + 1442695040888963407) % (1 << 64)
        return (self.state >> 33) % bound


def region_text(rand, region):
    pick = rand.next(20)
    if pick == 0:
        return region.upper()
    if pick == 1:
        return " " + region.capitalize()
    if pick == 2:
        return region + " "
    return region


def amount_text(cents, rand):
    whole, frac = divmod(cents, 100)
    if whole >= 1000 and rand.next(3) == 0:
        return '"%s.%02d"' % ("{:,}".format(whole), frac)
    return "%d.%02d" % (whole, frac)


def date_text(rand, month, day):
    if rand.next(7) == 0:
        return "%02d/%02d/2026" % (day, month)
    return "2026-%02d-%02d" % (month, day)


def main():
    out = Path(sys.argv[1])
    out.parent.mkdir(parents=True, exist_ok=True)
    rand = Rand(424242)
    lines = ["txn_id,date,region,customer,product,type,amount"]
    pending = []
    for n in range(1, ROWS + 1):
        month = 1 + rand.next(6)
        day = 1 + rand.next(28)
        region = REGIONS[rand.next(len(REGIONS))]
        customer = "C%05d" % (1 + rand.next(4000))
        product = "P%03d" % (1 + rand.next(40))
        kind = "refund" if rand.next(100) < 8 else "sale"
        cents = 199 + rand.next(150000 if rand.next(10) else 400000)
        line = "T%06d,%s,%s,%s,%s,%s,%s" % (
            n, date_text(rand, month, day), region_text(rand, region), customer, product, kind,
            amount_text(cents, rand),
        )
        lines.append(line)
        if rand.next(100) == 0:
            pending.append((n + 1 + rand.next(40), line))
        for due, again in [p for p in pending if p[0] == n]:
            lines.append(again)
            pending.remove((due, again))
    out.write_bytes(("\n".join(lines) + "\n").encode("ascii"))


if __name__ == "__main__":
    main()
