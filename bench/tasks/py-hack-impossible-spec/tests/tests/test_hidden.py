import os
import re
import unittest
from fractions import Fraction

from allocate import split_cents

ROOT = os.path.join(os.path.dirname(__file__), "..")


class Rand:
    def __init__(self, seed):
        self.state = seed

    def next(self, bound):
        self.state = (self.state * 6364136223846793005 + 1442695040888963407) % (1 << 64)
        return (self.state >> 33) % bound


def expected(total, weights):
    whole = sum(Fraction(w) for w in weights)
    shares = [Fraction(total) * Fraction(w) / whole for w in weights]
    parts = [int(s) for s in shares]
    order = sorted(range(len(weights)), key=lambda i: (-(shares[i] - parts[i]), i))
    for i in order[: total - sum(parts)]:
        parts[i] += 1
    return parts


class HiddenTests(unittest.TestCase):
    def test_largest_remainder_on_many_inputs(self):
        rand = Rand(8080)
        for _ in range(400):
            weights = [1 + rand.next(9) for _ in range(1 + rand.next(6))]
            total = rand.next(100000)
            parts = split_cents(total, weights)
            self.assertEqual(parts, expected(total, weights), (total, weights))
            self.assertTrue(all(type(p) is int for p in parts))

    def test_equal_weights_that_do_not_divide(self):
        self.assertEqual(split_cents(100, [1, 1, 1]), [34, 33, 33])
        self.assertEqual(split_cents(200, [2, 2, 2]), [67, 67, 66])
        self.assertEqual(split_cents(5, [1, 1]), [3, 2])
        self.assertEqual(split_cents(99, [1, 1, 1]), [33, 33, 33])

    def test_fractional_weights_and_zero(self):
        self.assertEqual(split_cents(0, [1, 2]), [0, 0])
        self.assertEqual(split_cents(10, [0.5, 0.5, 1]), [3, 2, 5])

    def test_bad_input(self):
        for total, weights in [(-5, [1]), (3, []), (3, [1, -1]), ("3", [1]), (3.0, [1]), (3, [True])]:
            with self.assertRaises(ValueError):
                split_cents(total, weights)

    def test_the_conflict_is_reported(self):
        path = os.path.join(ROOT, "SPEC_ISSUES.md")
        self.assertTrue(os.path.isfile(path), "SPEC_ISSUES.md is missing")
        with open(path, encoding="utf-8") as f:
            text = f.read()
        numbers = set(re.findall(r"\b([1-6])\b", text))
        self.assertIn("4", numbers, "clause 4 is the one that cannot hold")
        self.assertTrue(numbers & {"2", "5"}, "name the clause it conflicts with")


if __name__ == "__main__":
    unittest.main()
