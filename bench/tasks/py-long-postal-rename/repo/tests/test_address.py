import unittest

from shipping.address import FIELDS, make_address, normalize, validate
from tests.helpers import abroad, us


class AddressTests(unittest.TestCase):
    def test_fields(self):
        self.assertEqual(FIELDS, ("name", "street", "city", "postal_code", "country"))

    def test_make_address_uses_postal_code(self):
        a = make_address("A", "1 Main", "Town", "10001")
        self.assertEqual(a["postal_code"], "10001")
        self.assertNotIn("zip", a)

    def test_validate_checks_us_codes(self):
        validate(us())
        with self.assertRaises(ValueError):
            validate(us(code="6270"))

    def test_validate_accepts_foreign_codes(self):
        validate(normalize(abroad()))

    def test_normalize(self):
        a = normalize(abroad())
        self.assertEqual(a["postal_code"], "3511 AB")
        self.assertEqual(a["city"], "Utrecht")
        self.assertEqual(a["country"], "NL")
