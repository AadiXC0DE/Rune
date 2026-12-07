import unittest

from pricing import apply_discount, bulk_discount, line_total


class PricingTests(unittest.TestCase):
    def test_whole_results(self):
        self.assertEqual(apply_discount(1000, 15), 850)

    def test_rounds_half_up(self):
        self.assertEqual(apply_discount(995, 15), 846)

    def test_bulk(self):
        self.assertEqual(bulk_discount(9), 0)
        self.assertEqual(bulk_discount(50), 10)
        self.assertEqual(line_total(200, 100), 17000)
