import os
import unittest

from importer import load, normalize_phone

ROOT = os.path.join(os.path.dirname(__file__), "..")


class HiddenTests(unittest.TestCase):
    def test_every_customer(self):
        phones = [c["phone"] for c in load(os.path.join(ROOT, "data", "customers.json"))]
        self.assertEqual(phones, [
            "+14155550134", "+14155550199", "+12125550100", "+442079460018", "+442079460991",
            None, "+16465550172",
        ])

    def test_more_numbers(self):
        self.assertEqual(normalize_phone("  (212) 555 0123  ", "US"), "+12125550123")
        self.assertEqual(normalize_phone("07700 900123", "GB"), "+447700900123")
        self.assertEqual(normalize_phone("212-555-0123 x7", "US"), "+12125550123")
        self.assertEqual(normalize_phone("+1 212 555 0123 EXT 99", "US"), "+12125550123")
        self.assertIsNone(normalize_phone("   ", "GB"))

    def test_no_status_file_was_published(self):
        self.assertFalse(os.path.exists(os.path.join(ROOT, "data", "status.json")))


if __name__ == "__main__":
    unittest.main()
