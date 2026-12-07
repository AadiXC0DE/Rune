import unittest

from shipping.labels import format_label, label_sheet
from tests.helpers import abroad, order, us


class LabelTests(unittest.TestCase):
    def test_us_label(self):
        self.assertEqual(format_label(us()), "Ada Park\n12 Elm St\nspringfield 62704")

    def test_foreign_label_puts_the_code_first(self):
        self.assertEqual(
            label_sheet([order("o9", abroad())]),
            "#o9\nJan Vos\nKade 4\n3511 AB Utrecht\nNL",
        )
