import unittest

from shipping.customers import customer_from_dict, postal_code_index
from tests.helpers import us


class CustomerTests(unittest.TestCase):
    def test_index_by_postal_code(self):
        people = [
            customer_from_dict({"id": 3, "name": "C", "address": us(code="62704")}),
            customer_from_dict({"id": 1, "name": "A", "address": us(code="62704")}),
            customer_from_dict({"id": 2, "name": "B", "address": us(code="10001")}),
        ]
        self.assertEqual(postal_code_index(people), {"62704": [1, 3], "10001": [2]})

    def test_to_dict_keeps_the_new_field(self):
        c = customer_from_dict({"id": 1, "name": "A", "address": us()})
        self.assertEqual(c.to_dict()["address"]["postal_code"], "62704")
