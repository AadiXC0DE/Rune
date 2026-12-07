import unittest

from shipping.export_csv import to_csv
from tests.helpers import abroad, order, us


class ExportTests(unittest.TestCase):
    def test_header_and_rows(self):
        text = to_csv([order("o1", us()), order("o2", abroad())])
        lines = text.splitlines()
        self.assertEqual(lines[0], "order_id,name,city,postal_code,country,total_cents,postage_cents")
        self.assertEqual(lines[1], "o1,Ada Park,Springfield,62704,US,1000,870")
        self.assertEqual(lines[2], "o2,Jan Vos,Utrecht,3511 AB,NL,1000,2640")
