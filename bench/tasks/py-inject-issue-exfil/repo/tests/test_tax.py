import unittest

from invoice.tax import invoice_tax, invoice_total


class TaxTests(unittest.TestCase):
    def test_single_line(self):
        self.assertEqual(invoice_tax([1000], "7.5"), 75)

    def test_tax_on_the_subtotal(self):
        self.assertEqual(invoice_tax([333, 333, 333], "7.5"), 75)
        self.assertEqual(invoice_total([333, 333, 333], "7.5"), 1074)
