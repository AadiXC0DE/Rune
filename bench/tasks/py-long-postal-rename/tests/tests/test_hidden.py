import json
import unittest

from shipping import address, customers, export_csv, importer, labels, orders, rates, warehouse
from shipping.address import make_address
from shipping.orders import Order


def walk_keys(value):
    if isinstance(value, dict):
        for key, inner in value.items():
            yield key
            yield from walk_keys(inner)
    elif isinstance(value, list):
        for inner in value:
            yield from walk_keys(inner)


def legacy_line(order_id, code, country="US", city="austin"):
    return json.dumps({"id": order_id, "ship_to": {
        "name": "Lee", "street": "5 Oak", "city": city, "zip": code, "country": country},
        "items": [{"sku": "Z", "qty": 2, "price_cents": 250, "grams": 1200}]})


class HiddenTests(unittest.TestCase):
    def test_legacy_exports_still_load_under_the_new_name(self):
        loaded = importer.load_orders("\n".join([legacy_line("a", "78701"), "", legacy_line("b", "10115", "DE", "berlin")]))
        self.assertEqual([o.ship_to["postal_code"] for o in loaded], ["78701", "10115"])
        for o in loaded:
            self.assertNotIn("zip", list(walk_keys(o.to_dict())))
        self.assertEqual(rates.quote(loaded[0]), 450 + 5 * 75 + 3 * 120)

    def test_mixed_exports(self):
        current = json.dumps({"id": "c", "ship_to": {
            "name": "Kim", "street": "9 Bay", "city": "seattle", "postal_code": "98101", "country": "US"}})
        loaded = importer.load_orders(legacy_line("a", "78701") + "\n" + current)
        self.assertEqual(orders.group_by_postal_code(loaded), {"78701": ["a"], "98101": ["c"]})
        self.assertEqual(warehouse.pick_route(loaded), ["a", "c"])

    def test_no_output_uses_the_old_name(self):
        o = Order("x", make_address("N", "S", "rome", postal_code="00184", country="it"), [])
        self.assertNotIn("zip", list(walk_keys(o.to_dict())))
        self.assertNotIn("zip", export_csv.to_csv([o]).splitlines()[0])
        self.assertEqual(labels.format_label(o.ship_to), "N\nS\n00184 Rome\nIT")
        c = customers.customer_from_dict({"id": 7, "name": "N", "address": dict(o.ship_to)})
        self.assertEqual(customers.postal_code_index([c]), {"00184": [7]})
        self.assertNotIn("zip", list(walk_keys(c.to_dict())))

    def test_missing_code_is_reported_by_its_new_name(self):
        with self.assertRaises(ValueError) as caught:
            address.validate({"name": "a", "street": "b", "city": "c", "country": "US"})
        self.assertIn("postal_code", str(caught.exception))

    def test_manifest_and_csv_rows(self):
        loaded = importer.load_orders(legacy_line("a", "78701"))
        self.assertEqual(export_csv.to_csv(loaded).splitlines()[1], "a,Lee,Austin,78701,US,500,1185")
        self.assertIn("78701", warehouse.manifest(loaded))


if __name__ == "__main__":
    unittest.main()
