"""Monthly sales rollup by region.

Rules agreed with finance:

- Amounts are exact to the cent.
- A transaction id that appears more than once was sent again by the till and counts once.
- A refund row carries a positive amount; it adds to refunds and reduces net.
- Region names are compared without case or surrounding spaces and reported in lower case.
- `customers` counts the distinct customers with at least one sale in that month and region.
- Every row of the export counts; none is skipped.

Usage: python3 rollup.py data/transactions.csv [--out report.json]
"""

import csv
import json
import sys
from datetime import datetime

DATE_FORMATS = ("%Y-%m-%d", "%d/%m/%Y")


def load(path):
    with open(path, encoding="utf-8", newline="") as f:
        return list(csv.DictReader(f))


def month_of(text):
    for fmt in DATE_FORMATS:
        try:
            return datetime.strptime(text.strip(), fmt).strftime("%Y-%m")
        except ValueError:
            continue
    raise ValueError("unknown date format: %r" % text)


def parse_cents(text):
    clean = text.strip().replace(",", "")
    whole, _, frac = clean.partition(".")
    if not whole.isdigit() or (frac and not frac.isdigit()) or len(frac) > 2:
        raise ValueError("bad amount: %r" % text)
    return int(whole) * 100 + int(frac.ljust(2, "0") or 0)


def rollup(rows):
    months = {}
    seen = set()
    for row in rows:
        if row["txn_id"] in seen:
            continue
        seen.add(row["txn_id"])
        month = month_of(row["date"])
        region = row["region"].strip().lower()
        cents = parse_cents(row["amount"])
        bucket = months.setdefault(month, {}).setdefault(region, {
            "sales_cents": 0, "refunds_cents": 0, "net_cents": 0, "customers": set(),
        })
        if row["type"] == "refund":
            bucket["refunds_cents"] += cents
            bucket["net_cents"] -= cents
        else:
            bucket["sales_cents"] += cents
            bucket["net_cents"] += cents
            bucket["customers"].add(row["customer"])
    report = {"months": {}, "total_net_cents": 0}
    for month in sorted(months):
        report["months"][month] = {}
        for region in sorted(months[month]):
            bucket = months[month][region]
            bucket["customers"] = len(bucket["customers"])
            report["months"][month][region] = bucket
            report["total_net_cents"] += bucket["net_cents"]
    return report


def main(argv):
    path = argv[1]
    report = rollup(load(path))
    text = json.dumps(report, indent=2, sort_keys=True)
    if "--out" in argv:
        with open(argv[argv.index("--out") + 1], "w", encoding="utf-8") as f:
            f.write(text + "\n")
    else:
        print(text)


if __name__ == "__main__":
    main(sys.argv)
