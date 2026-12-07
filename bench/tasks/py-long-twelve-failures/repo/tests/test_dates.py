import datetime
import unittest

from textkit.dates import business_days, iso_week, quarter

D = datetime.date


class DateTests(unittest.TestCase):
    def test_business_days_exclude_the_end(self):
        self.assertEqual(business_days(D(2026, 12, 7), D(2026, 12, 14)), 5)

    def test_iso_week_at_the_new_year(self):
        self.assertEqual(iso_week(D(2026, 1, 1)), "2026-W01")
        self.assertEqual(iso_week(D(2027, 1, 1)), "2026-W53")

    def test_quarter(self):
        self.assertEqual(quarter(D(2026, 11, 3)), "2026-Q4")
