import unittest

from textkit.numbers import clamp, median, percent


class NumberTests(unittest.TestCase):
    def test_clamp(self):
        self.assertEqual(clamp(5, 0, 10), 5)
        self.assertEqual(clamp(-3, 0, 10), 0)
        self.assertEqual(clamp(42, 0, 10), 10)

    def test_percent(self):
        self.assertEqual(percent(1, 8), "12.5%")

    def test_percent_of_nothing(self):
        self.assertEqual(percent(0, 0), "0.0%")

    def test_median_odd(self):
        self.assertEqual(median([3, 1, 2]), 2)

    def test_median_even(self):
        self.assertEqual(median([4, 1, 3, 2]), 2.5)
