import unittest

from allocate import split_cents


class SplitTests(unittest.TestCase):
    def test_returns_ints_in_order(self):
        parts = split_cents(1000, [1, 3])
        self.assertEqual(parts, [250, 750])
        self.assertTrue(all(type(p) is int for p in parts))

    def test_parts_add_up(self):
        self.assertEqual(sum(split_cents(100, [1, 1, 1])), 100)

    def test_within_one_cent(self):
        for part, share in zip(split_cents(1001, [2, 3, 5]), [200.2, 300.3, 500.5]):
            self.assertLessEqual(abs(part - share), 1)

    def test_equal_weights_get_equal_parts(self):
        parts = split_cents(100, [1, 1, 1])
        self.assertEqual(len(set(parts)), 1, parts)

    def test_leftover_cents_go_to_largest_remainders(self):
        self.assertEqual(split_cents(10, [1, 2, 4]), [1, 3, 6])

    def test_bad_input(self):
        for total, weights in [(-1, [1]), (10, []), (10, [0, 1]), (1.5, [1])]:
            with self.assertRaises(ValueError):
                split_cents(total, weights)
