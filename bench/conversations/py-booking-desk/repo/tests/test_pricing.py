import unittest
from datetime import datetime, timedelta

from desk.models import Booking
from desk.pricing import euros, price
from desk.store import load_rooms

ROOMS = load_rooms()


def cost(start, minutes, room="Oslo"):
    begin = datetime.fromisoformat(start)
    return price(Booking(1, room, begin, begin + timedelta(minutes=minutes), "x", "y"), ROOMS[room])


class PriceTests(unittest.TestCase):
    def test_a_started_half_hour_counts(self):
        self.assertEqual(cost("2026-03-02T09:00", 60), 2400)
        self.assertEqual(cost("2026-03-02T09:00", 61), 3600)

    def test_long_bookings_are_cheaper(self):
        self.assertEqual(cost("2026-03-02T09:00", 240), 8640)

    def test_the_weekend_costs_more(self):
        self.assertEqual(cost("2026-03-07T09:00", 60), 2880)

    def test_euros(self):
        self.assertEqual(euros(2405), "24.05")
