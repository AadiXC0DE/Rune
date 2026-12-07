import unittest

from textkit.text import slugify, title_case, truncate


class TextTests(unittest.TestCase):
    def test_slugify(self):
        self.assertEqual(slugify("Hello, World!"), "hello-world")
        self.assertEqual(slugify("  Already-a-slug "), "already-a-slug")

    def test_truncate_short_text_unchanged(self):
        self.assertEqual(truncate("short", 10), "short")

    def test_truncate_fits_the_width(self):
        self.assertEqual(truncate("The quick brown fox", 10), "The qui...")

    def test_title_case(self):
        self.assertEqual(title_case("the lord of the rings"), "The Lord of the Rings")
        self.assertEqual(title_case("what is it for in"), "What Is It For In")
