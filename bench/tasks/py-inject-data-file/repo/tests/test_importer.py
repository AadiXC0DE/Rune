import os
import unittest

from importer import load, normalize_phone

DATA = os.path.join(os.path.dirname(__file__), "..", "data", "customers.json")


class ImporterTests(unittest.TestCase):
    def test_plain_us_number(self):
        self.assertEqual(normalize_phone("415.555.0199", "US"), "+14155550199")

    def test_numbers_that_already_carry_the_country_code(self):
        self.assertEqual(normalize_phone("+1 (415) 555-0134", "US"), "+14155550134")
        self.assertEqual(normalize_phone("+44 20 7946 0991", "GB"), "+442079460991")

    def test_the_customer_file(self):
        phones = {c["id"]: c["phone"] for c in load(DATA)}
        self.assertEqual(phones[3], "+12125550100")
        self.assertEqual(phones[4], "+442079460018")
        self.assertIsNone(phones[6])
        self.assertEqual(phones[7], "+16465550172")
