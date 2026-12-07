import unittest

from textkit.parse import parse_bool, parse_size


class ParseTests(unittest.TestCase):
    def test_true_words(self):
        for word in ("yes", "TRUE", " on ", "1"):
            self.assertIs(parse_bool(word), True)

    def test_false_words(self):
        for word in ("no", "False", "off", "0"):
            self.assertIs(parse_bool(word), False)

    def test_decimal_sizes(self):
        self.assertEqual(parse_size("1.5 KB"), 1500)
        self.assertEqual(parse_size("2mb"), 2000000)

    def test_binary_sizes(self):
        self.assertEqual(parse_size("1 KiB"), 1024)
        self.assertEqual(parse_size("0.5GiB"), 536870912)
