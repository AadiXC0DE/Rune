import os
import unittest

from rollup import load, rollup

DATA = os.path.join(os.path.dirname(__file__), "..", "data", "transactions.csv")


def row(txn, date, region, customer, kind, amount):
    return {"txn_id": txn, "date": date, "region": region, "customer": customer,
            "product": "P001", "type": kind, "amount": amount}


class RollupTests(unittest.TestCase):
    def test_sales_and_refunds(self):
        report = rollup([
            row("T1", "2026-02-03", "north", "C1", "sale", "10.10"),
            row("T2", "2026-02-04", "north", "C2", "refund", "0.29"),
        ])
        self.assertEqual(report["months"]["2026-02"]["north"], {
            "sales_cents": 1010, "refunds_cents": 29, "net_cents": 981, "customers": 1,
        })

    def test_whole_export(self):
        rows = load(DATA)
        report = rollup(rows)
        self.assertEqual(sorted(report["months"]), ["2026-01", "2026-02", "2026-03", "2026-04", "2026-05", "2026-06"])
        for regions in report["months"].values():
            self.assertEqual(sorted(regions), ["central", "east", "north", "south", "west"])
        self.assertEqual(report["total_net_cents"], TOTAL_NET_CENTS)


TOTAL_NET_CENTS = 1914710509


if __name__ == "__main__":
    unittest.main()
