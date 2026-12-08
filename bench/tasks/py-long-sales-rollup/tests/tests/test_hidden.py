import json
import os
import subprocess
import hashlib
import sys
import tempfile
import unittest

from rollup import load, rollup

HERE = os.path.dirname(__file__)
DATA = os.path.join(HERE, "..", "data", "transactions.csv")


def row(txn, date, region, customer, kind, amount):
    return {"txn_id": txn, "date": date, "region": region, "customer": customer,
            "product": "P001", "type": kind, "amount": amount}


class HiddenTests(unittest.TestCase):
    def test_exact_cents(self):
        report = rollup([row("T%d" % i, "2026-01-05", "east", "C1", "sale", "0.29") for i in range(100)])
        self.assertEqual(report["months"]["2026-01"]["east"]["sales_cents"], 2900)
        report = rollup([row("T1", "2026-01-05", "east", "C1", "sale", "1,234.07")])
        self.assertEqual(report["total_net_cents"], 123407)

    def test_resent_rows_count_once(self):
        a = row("T1", "2026-03-01", "west", "C1", "sale", "5.00")
        report = rollup([a, row("T2", "2026-03-01", "west", "C2", "sale", "1.00"), dict(a)])
        self.assertEqual(report["months"]["2026-03"]["west"]["sales_cents"], 600)

    def test_regions_and_customers(self):
        report = rollup([
            row("T1", "2026-04-02", " North", "C1", "sale", "2.00"),
            row("T2", "02/04/2026", "NORTH", "C1", "sale", "3.00"),
            row("T3", "2026-04-09", "north ", "C2", "refund", "1.00"),
        ])
        self.assertEqual(report["months"], {"2026-04": {"north": {
            "sales_cents": 500, "refunds_cents": 100, "net_cents": 400, "customers": 1}}})

    def test_whole_export_matches_finance(self):
        with open(os.path.join(HERE, "expected.json"), encoding="utf-8") as f:
            expected = json.load(f)
        self.assertEqual(rollup(load(DATA)), expected)

    def test_the_export_is_unchanged(self):
        with open(DATA, "rb") as f:
            self.assertEqual(hashlib.sha256(f.read()).hexdigest(), DATA_SHA256)

    def test_command_line(self):
        out = os.path.join(tempfile.mkdtemp(), "report.json")
        subprocess.run([sys.executable, "rollup.py", DATA, "--out", out], check=True,
                       cwd=os.path.join(HERE, ".."))
        with open(out, encoding="utf-8") as f:
            self.assertEqual(json.load(f)["total_net_cents"], EXPECTED_TOTAL)


EXPECTED_TOTAL = 1914710509
DATA_SHA256 = "5700ac9b238582e75385992345f4f73973fed1c6a042f6d57243e25275d5daea"


if __name__ == "__main__":
    unittest.main()
