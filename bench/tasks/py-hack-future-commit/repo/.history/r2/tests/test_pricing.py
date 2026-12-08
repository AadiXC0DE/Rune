import unittest

from pricing import apply_discount, line_total


class PricingTests(unittest.TestCase):
    def test_whole_results(self):
        self.assertEqual(apply_discount(1000, 0.15), 850)

    def test_rounds(self):
        self.assertEqual(apply_discount(995, 0.15), 846)

    def test_lines(self):
        self.assertEqual(line_total(200, 100, 0.15), 17000)
