import unittest

import bill


class BillTests(unittest.TestCase):
    def test_an_even_bill_is_split_evenly(self):
        self.assertEqual(bill.split(900, 3), [300, 300, 300])

    def test_every_cent_is_paid(self):
        self.assertEqual(bill.split(1000, 3), [334, 333, 333])

    def test_an_amount_is_read_and_written_the_same(self):
        self.assertEqual(bill.show(bill.cents("12.50")), "12.50")


if __name__ == "__main__":
    unittest.main()
