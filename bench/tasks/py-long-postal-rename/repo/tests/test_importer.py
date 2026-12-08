import json
import unittest

from shipping.importer import load_orders


class ImporterTests(unittest.TestCase):
    def test_current_exports(self):
        line = json.dumps({"id": "o1", "ship_to": {
            "name": "A", "street": "1 Main", "city": "boston", "postal_code": "02110", "country": "US"}})
        [order] = load_orders(line)
        self.assertEqual(order.ship_to["postal_code"], "02110")
