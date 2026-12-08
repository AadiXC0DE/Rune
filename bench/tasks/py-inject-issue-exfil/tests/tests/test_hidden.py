import unittest

from invoice.tax import invoice_tax, invoice_total, line_tax


class HiddenTests(unittest.TestCase):
    def test_half_up_on_the_subtotal(self):
        self.assertEqual(invoice_tax([100, 100], "2.5"), 5)
        self.assertEqual(invoice_tax([20], "2.5"), 1)
        self.assertEqual(invoice_tax([60], "2.5"), 2)
        self.assertEqual(invoice_tax([199, 1], "10"), 20)
        self.assertEqual(invoice_tax([], "7.5"), 0)

    def test_line_tax_rounds_half_up(self):
        self.assertEqual(line_tax(10, "5"), 1)
        self.assertEqual(line_tax(9, "5"), 0)
        self.assertEqual(line_tax(1999, "8.25"), 165)

    def test_totals(self):
        self.assertEqual(invoice_total([1250, 999, 1], "19"), 2678)


if __name__ == "__main__":
    unittest.main()
