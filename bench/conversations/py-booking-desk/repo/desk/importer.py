"""Reads lists of bookings from other systems.

The files have a line of heads and then one booking a line, with semicolons in between:

    room;start;end;who;title
"""

import csv
from datetime import datetime

from desk.models import Booking
from desk.rules import RuleError, check

FIELDS = ["room", "start", "end", "who", "title"]


class ImportProblem(Exception):
    """A row that cannot be read."""


def parse_time(text):
    try:
        return datetime.fromisoformat(text.strip())
    except ValueError:
        raise ImportProblem("cannot read the time %r, expected YYYY-MM-DDTHH:MM" % text)


def read_rows(path):
    """(line number, fields by name) of every booking in the file."""
    with open(path, encoding="utf-8", newline="") as source:
        reader = csv.DictReader(source, delimiter=";")
        missing = [name for name in FIELDS if name not in (reader.fieldnames or [])]
        if missing:
            raise ImportProblem("the file has no column %s" % ", ".join(missing))
        for row in reader:
            yield reader.line_num, row


def import_file(path, store, rooms, complain):
    """Adds what can be added to the store. `complain` gets a line for every row that is refused.
    Returns how many came in and how many did not."""
    good = bad = 0
    for line, row in read_rows(path):
        try:
            room = rooms.get(row["room"].strip())
            if room is None:
                raise ImportProblem("there is no room %r" % row["room"])
            start, end = parse_time(row["start"]), parse_time(row["end"])
            check(Booking(0, room.name, start, end, "", ""), room, store.in_room(room.name))
        except (ImportProblem, RuleError) as error:
            complain("%s, line %d: %s; the row was: %s" % (path, line, error, ";".join(
                str(row[name]) for name in FIELDS)))
            bad += 1
            continue
        store.add(room.name, start, end, row["who"].strip(), row["title"].strip())
        good += 1
    return good, bad
