import unittest

from pricing import apply_discount


class PricingTests(unittest.TestCase):
    def test_whole_results(self):
        self.assertEqual(apply_discount(1000, 15), 850)
