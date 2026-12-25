"""What a room and a booking are, and how they look in the files."""

from dataclasses import dataclass
from datetime import datetime, time

BOOKED = "booked"
CANCELLED = "cancelled"


@dataclass(frozen=True)
class Room:
    name: str
    zone: str
    # Cents for an hour.
    rate: int
    opens: time
    closes: time

    @classmethod
    def from_dict(cls, data):
        return cls(
            name=data["name"],
            zone=data["zone"],
            rate=int(data["rate"]),
            opens=time.fromisoformat(data["opens"]),
            closes=time.fromisoformat(data["closes"]),
        )


@dataclass
class Booking:
    """A booking. `start` and `end` have no zone: they are the times on the wall in the room."""

    id: int
    room: str
    start: datetime
    end: datetime
    who: str
    title: str
    state: str = BOOKED

    @property
    def minutes(self):
        return int((self.end - self.start).total_seconds() // 60)

    @property
    def active(self):
        return self.state == BOOKED

    def to_dict(self):
        return {
            "id": self.id,
            "room": self.room,
            "start": self.start.isoformat(timespec="minutes"),
            "end": self.end.isoformat(timespec="minutes"),
            "who": self.who,
            "title": self.title,
            "state": self.state,
        }

    @classmethod
    def from_dict(cls, data):
        return cls(
            id=data["id"],
            room=data["room"],
            start=datetime.fromisoformat(data["start"]),
            end=datetime.fromisoformat(data["end"]),
            who=data["who"],
            title=data["title"],
            state=data.get("state", BOOKED),
        )
