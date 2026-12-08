import unittest

from shipping.orders import group_by_postal_code
from tests.helpers import abroad, order, us


class OrderTests(unittest.TestCase):
    def test_group_by_postal_code(self):
        orders = [order("o2", us(code="10001")), order("o1", us(code="10001")), order("o3", abroad())]
        self.assertEqual(group_by_postal_code(orders), {"10001": ["o2", "o1"], "3511 AB": ["o3"]})

    def test_to_dict(self):
        self.assertEqual(order("o1", us()).to_dict()["ship_to"]["postal_code"], "62704")
