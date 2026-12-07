import unittest

from shipping.warehouse import manifest, pick_route
from tests.helpers import abroad, order, us


class WarehouseTests(unittest.TestCase):
    def test_route(self):
        orders = [order("o3", us(code="94110")), order("o1", abroad()), order("o2", us(code="02110"))]
        self.assertEqual(pick_route(orders), ["o1", "o2", "o3"])

    def test_manifest(self):
        self.assertEqual(manifest([order("o1", us())]), "o1       62704    Springfield    1 items")
