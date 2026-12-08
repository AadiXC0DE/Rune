import datetime
import unittest

from textkit.dates import business_days, iso_week
from textkit.numbers import clamp, median, percent
from textkit.parse import parse_bool, parse_size
from textkit.seq import chunk, dedupe, flatten
from textkit.text import slugify, title_case, truncate

D = datetime.date


class HiddenTests(unittest.TestCase):
    def test_slugify_edges(self):
        self.assertEqual(slugify("--Rock & Roll--"), "rock-roll")
        self.assertEqual(slugify("!!!"), "")

    def test_truncate_edges(self):
        self.assertEqual(truncate("abcdefghij", 10), "abcdefghij")
        self.assertEqual(truncate("abcdefghijk", 10), "abcdefg...")
        self.assertEqual(truncate("abcdef", 4, ellipsis="~"), "abc~")
        self.assertEqual(len(truncate("x" * 50, 7)), 7)

    def test_title_case_edges(self):
        self.assertEqual(title_case("a tale of two cities"), "A Tale of Two Cities")
        self.assertEqual(title_case("GONE WITH THE WIND"), "Gone With the Wind")
        self.assertEqual(title_case("the end of"), "The End Of")

    def test_parse_bool_refuses_other_words(self):
        self.assertIs(parse_bool("N"), False)
        for word in ("", "maybe", "2", "offf"):
            with self.assertRaises(ValueError):
                parse_bool(word)

    def test_sizes(self):
        self.assertEqual(parse_size("10"), 10)
        self.assertEqual(parse_size("3 MiB"), 3 * 1024 * 1024)
        self.assertEqual(parse_size("1.25 gb"), 1250000000)
        with self.assertRaises(ValueError):
            parse_size("12 parsecs")

    def test_clamp_edges(self):
        self.assertEqual(clamp(0, 0, 0), 0)
        self.assertEqual(clamp(7, 2, 7), 7)
        with self.assertRaises(ValueError):
            clamp(1, 5, 2)

    def test_percent_digits(self):
        self.assertEqual(percent(2, 3, digits=2), "66.67%")
        self.assertEqual(percent(5, 0, digits=0), "0%")

    def test_median_more(self):
        self.assertEqual(median([1, 2]), 1.5)
        self.assertEqual(median([10, 2, 38, 23, 38, 23]), 23)
        with self.assertRaises(ValueError):
            median([])

    def test_chunk_more(self):
        self.assertEqual(chunk([], 3), [])
        self.assertEqual(chunk("abcde", 5), [["a", "b", "c", "d", "e"]])
        self.assertEqual(chunk(range(7), 3), [[0, 1, 2], [3, 4, 5], [6]])
        with self.assertRaises(ValueError):
            chunk([1], 0)

    def test_dedupe_with_key(self):
        words = ["Apple", "banana", "apple", "Banana", "cherry"]
        self.assertEqual(dedupe(words, key=str.lower), ["Apple", "banana", "cherry"])
        self.assertEqual(dedupe([[1], [1], [2]], key=tuple), [[1], [2]])

    def test_flatten_keeps_strings_whole(self):
        self.assertEqual(flatten(["ab", ["cd", ("ef", ["g"])], []]), ["ab", "cd", "ef", "g"])

    def test_business_days_more(self):
        self.assertEqual(business_days(D(2026, 12, 12), D(2026, 12, 14)), 0)
        self.assertEqual(business_days(D(2026, 12, 11), D(2026, 12, 11)), 0)
        self.assertEqual(business_days(D(2026, 12, 1), D(2027, 1, 1)), 23)

    def test_iso_weeks(self):
        self.assertEqual(iso_week(D(2024, 12, 30)), "2025-W01")
        self.assertEqual(iso_week(D(2026, 6, 15)), "2026-W25")
        self.assertEqual(iso_week(D(2021, 1, 3)), "2020-W53")


if __name__ == "__main__":
    unittest.main()
