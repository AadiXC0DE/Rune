"""The JSON file with the bookings, and the one with the rooms."""

import json
import os
from pathlib import Path

from desk.models import CANCELLED, Booking, Room

ROOT = Path(__file__).resolve().parent.parent
VERSION = 1


class StoreError(Exception):
    """Something is wrong with a file, or what was asked for is not in it."""


def bookings_path():
    return Path(os.environ.get("DESK_FILE") or "desk.json")


def rooms_path():
    return Path(os.environ.get("DESK_ROOMS") or ROOT / "data" / "rooms.json")


def load_rooms(path=None):
    """The rooms by their name, in the order of the file."""
    data = json.loads(Path(path or rooms_path()).read_text(encoding="utf-8"))
    return {entry["name"]: Room.from_dict(entry) for entry in data["rooms"]}


class Store:
    """All bookings. Nothing is written before `save` is called."""

    def __init__(self, path=None):
        self.path = Path(path or bookings_path())
        self.next_id = 1
        self.bookings = []
        if self.path.exists():
            self._read()

    def _read(self):
        try:
            data = json.loads(self.path.read_text(encoding="utf-8"))
        except ValueError as error:
            raise StoreError("%s is not valid JSON: %s" % (self.path, error))
        if data.get("version") != VERSION:
            raise StoreError("%s has version %r, not %d" % (self.path, data.get("version"), VERSION))
        self.next_id = data["next"]
        self.bookings = [Booking.from_dict(entry) for entry in data["bookings"]]

    def save(self):
        data = {
            "version": VERSION,
            "next": self.next_id,
            "bookings": [booking.to_dict() for booking in self.bookings],
        }
        # A full disk must not cost us the old file.
        fresh = self.path.with_name(self.path.name + ".new")
        fresh.write_text(json.dumps(data, indent=1, ensure_ascii=False) + "\n", encoding="utf-8")
        os.replace(fresh, self.path)

    def get(self, number):
        for booking in self.bookings:
            if booking.id == number:
                return booking
        raise StoreError("there is no booking %d" % number)

    def in_room(self, name):
        """The active bookings of a room."""
        return [b for b in self.bookings if b.room == name and b.active]

    def add(self, room, start, end, who, title):
        booking = Booking(self.next_id, room, start, end, who, title)
        self.next_id += 1
        self.bookings.append(booking)
        return booking

    def cancel(self, number):
        booking = self.get(number)
        if not booking.active:
            raise StoreError("booking %d is cancelled already" % number)
        booking.state = CANCELLED
        return booking
