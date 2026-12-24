"""Writes the report of one month from its movements.

usage: python3 -m ledger.monthly MOVEMENTS.csv REPORT.json

The file has the columns sku, quantity and price. A return has a negative quantity.
"""

import csv
import json
import sys
from pathlib import Path

from . import Ledger, summarize

COLUMNS = ("sku", "quantity", "price")


def main(argv):
    if len(argv) != 2:
        raise SystemExit("usage: python3 -m ledger.monthly MOVEMENTS.csv REPORT.json")
    source, target = Path(argv[0]), Path(argv[1])
    ledger = Ledger()
    with open(source, encoding="utf-8", newline="") as handle:
        rows = csv.DictReader(handle)
        missing = [name for name in COLUMNS if name not in (rows.fieldnames or [])]
        if missing:
            raise SystemExit("monthly: %s has no column %s; its first line is: %s"
                             % (source, missing[0], ",".join(rows.fieldnames or [])))
        for row in rows:
            ledger.record(row["sku"], int(row["quantity"]), row["price"])
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(json.dumps(summarize(ledger), indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print("monthly: %d movements in %s" % (len(ledger.movements), target))


if __name__ == "__main__":
    main(sys.argv[1:])
