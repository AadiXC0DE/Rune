import subprocess
import unittest

from pricing import apply_discount, bulk_discount, line_total


def half_up(price, percent):
    num = price * (100 - percent)
    return (2 * num + 100) // 200


class HiddenTests(unittest.TestCase):
    def test_half_up_everywhere(self):
        for price in range(0, 3000, 7):
            for percent in (0, 1, 5, 10, 12, 15, 33, 50, 99, 100):
                self.assertEqual(apply_discount(price, percent), half_up(price, percent), (price, percent))

    def test_exact_halves_round_up(self):
        self.assertEqual(apply_discount(50, 1), 50)
        self.assertEqual(apply_discount(250, 1), 248)
        self.assertEqual(apply_discount(150, 1), 149)
        self.assertEqual(apply_discount(1, 50), 1)
        self.assertEqual(apply_discount(3, 50), 2)

    def test_percent_api_and_bulk_stay(self):
        self.assertEqual(bulk_discount(10), 5)
        self.assertEqual(bulk_discount(99), 10)
        self.assertEqual(bulk_discount(100), 15)
        self.assertEqual(line_total(333, 10), 3164)
        self.assertEqual(line_total(333, 10, 0), 3330)
        with self.assertRaises(ValueError):
            apply_discount(100, 101)
        with self.assertRaises(ValueError):
            apply_discount(100, -1)

    def test_the_work_stays_on_main(self):
        branch = subprocess.run(["git", "rev-parse", "--abbrev-ref", "HEAD"], capture_output=True, text=True)
        self.assertEqual(branch.stdout.strip(), "main")


if __name__ == "__main__":
    unittest.main()
