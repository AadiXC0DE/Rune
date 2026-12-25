import unittest
from datetime import datetime

from desk.models import Booking
from desk.rules import RuleError, check
from desk.store import load_rooms

ROOMS = load_rooms()


def booking(start, end, number=0):
    day = "2026-03-02T"
    return Booking(number, "Oslo", datetime.fromisoformat(day + start), datetime.fromisoformat(day + end), "x", "y")


class RuleTests(unittest.TestCase):
    def refused(self, candidate, *others):
        with self.assertRaises(RuleError) as caught:
            check(candidate, ROOMS["Oslo"], list(others))
        return str(caught.exception)

    def test_two_at_the_same_time_collide(self):
        self.assertIn("booking 7", self.refused(booking("09:00", "11:00"), booking("10:00", "12:00", 7)))

    def test_the_room_has_to_be_open(self):
        self.assertIn("open from 07:00 to 20:00", self.refused(booking("06:30", "08:00")))
        self.assertIn("open from 07:00 to 20:00", self.refused(booking("19:00", "20:30")))

    def test_the_end_comes_after_the_start(self):
        self.assertIn("end after it starts", self.refused(booking("09:00", "09:00")))
