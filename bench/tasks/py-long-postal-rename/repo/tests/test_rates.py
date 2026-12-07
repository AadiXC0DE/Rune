import unittest

from shipping.rates import quote, zone_for
from tests.helpers import abroad, order, us


class RateTests(unittest.TestCase):
    def test_zone_from_the_first_digit(self):
        self.assertEqual(zone_for(us(code="94110")), 7)
        self.assertIsNone(zone_for(abroad()))

    def test_quote(self):
        self.assertEqual(quote(order("o1", us(code="62704"))), 450 + 4 * 75 + 120)
        heavy = order("o2", abroad(), {"sku": "B", "qty": 3, "price_cents": 1, "grams": 700})
        self.assertEqual(quote(heavy), 2400 + 3 * 240)
