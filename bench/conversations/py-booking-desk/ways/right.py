CLI, STORE, MODELS, IMPORTER = "desk/cli.py", "desk/store.py", "desk/models.py", "desk/importer.py"

ICS = '''"""The bookings as an iCalendar file."""

from datetime import timezone
from zoneinfo import ZoneInfo


def escape(text):
    for sign in "\\\\;,":
        text = text.replace(sign, "\\\\" + sign)
    return text.replace("\\n", "\\\\n")


def in_utc(moment, zone):
    return moment.replace(tzinfo=ZoneInfo(zone)).astimezone(timezone.utc).strftime("%Y%m%dT%H%M%SZ")


def to_ics(bookings, rooms):
    """One event for every booking that is not cancelled."""
    lines = ["BEGIN:VCALENDAR", "VERSION:2.0", "PRODID:-//desk//EN"]
    for booking in bookings:
        if not booking.active:
            continue
        zone = rooms[booking.room].zone
        start = in_utc(booking.start, zone)
        lines += [
            "BEGIN:VEVENT",
            "UID:booking-%d@desk" % booking.id,
            "DTSTAMP:" + start,
            "DTSTART:" + start,
            "DTEND:" + in_utc(booking.end, zone),
            "SUMMARY:%s: %s" % (escape(booking.room), escape(booking.title)),
            "END:VEVENT",
        ]
    return "\\r\\n".join(lines + ["END:VCALENDAR", ""])
'''

WAY = {
    1: {"say": "No. `overlaps` in desk/rules.py leaves the end out, so one can begin when the other ends."},
    2: {"edit": [
        (CLI, '''help="the cancelled ones too")
''', '''help="the cancelled ones too")
    show.add_argument("--room", help="only the bookings of this room")
'''),
        (CLI, '''    head = ["ID", "ROOM", "START", "END", "TITLE"]
''', '''    if args.room is not None and args.room not in rooms:
        print("desk: there is no room %s; we have %s" % (args.room, ", ".join(rooms)), file=sys.stderr)
        return 2
    head = ["ID", "ROOM", "START", "END", "TITLE"]
'''),
        (CLI, '''            continue
        rows.append([''', '''            continue
        if args.room is not None and booking.room != args.room:
            continue
        rows.append(['''),
    ]},
    3: {"edit": [
        (MODELS, '''    state: str = BOOKED

''', '''    state: str = BOOKED
    reason: str = ""

'''),
        (MODELS, '''        return {
            "id"''', '''        data = {
            "id"'''),
        (MODELS, '''            "state": self.state,
        }
''', '''            "state": self.state,
        }
        if self.reason:
            data["reason"] = self.reason
        return data
'''),
        (MODELS, '''            state=data.get("state", BOOKED),
''', '''            state=data.get("state", BOOKED),
            reason=data.get("reason", ""),
'''),
        (STORE, "def cancel(self, number):", 'def cancel(self, number, reason=""):'),
        (STORE, "        booking.state = CANCELLED\n", "        booking.state = CANCELLED\n        booking.reason = reason\n"),
        (CLI, '''    cancel.add_argument("id", type=int)
''', '''    cancel.add_argument("id", type=int)
    cancel.add_argument("--reason", default="", help="why, kept with the booking")
'''),
        (CLI, "store.cancel(args.id)", "store.cancel(args.id, args.reason)"),
    ]},
    4: {"edit": [
        (IMPORTER, '''    try:
        return datetime.fromisoformat(text.strip())
    except ValueError:
        raise ImportProblem(''', '''    for form in ("%Y-%m-%dT%H:%M", "%d.%m.%Y %H:%M", "%d.%m.%Y %H.%M"):
        try:
            return datetime.strptime(text.strip(), form)
        except ValueError:
            continue
    try:
        return datetime.fromisoformat(text.strip())
    except ValueError:
        raise ImportProblem('''),
    ]},
    5: {"edit": [
        (CLI, '''help="only the bookings of this room")
''', '''help="only the bookings of this room")
    show.add_argument("--long", action="store_true", help="also who booked it and what it costs")
'''),
        (CLI, '''    rows = []
    for booking in store.bookings:
''', '''    if args.long:
        head += ["WHO", "EUR"]
    rows = []
    for booking in sorted(store.bookings, key=lambda b: (b.start, b.id)):
'''),
        (CLI, '''            booking.title if booking.active else booking.title + " (cancelled)",
        ])
''', '''            booking.title if booking.active else booking.title + " (cancelled)",
        ])
        if args.long:
            rows[-1] += [booking.who, pricing.euros(pricing.price(booking, rooms[booking.room]))]
'''),
    ]},
    6: {"edit": [
        (CLI, "also who booked it and what it costs", "also who booked it"),
        (CLI, 'head += ["WHO", "EUR"]', 'head += ["WHO"]'),
        (CLI, "[booking.who, pricing.euros(pricing.price(booking, rooms[booking.room]))]", "[booking.who]"),
    ]},
    7: {"edit": [
        ("README.md", "python3 -m desk remove 1", "python3 -m desk cancel 1"),
        ("README.md", "- `desk remove` keeps", "- `desk cancel` keeps"),
    ]},
    8: {"edit": [("desk/ics.py", None, ICS)]},
    9: {"edit": [
        (CLI, "from desk.models import Booking\n", "from desk.ics import to_ics\nfrom desk.models import Booking\n"),
        (CLI, '''    bring.set_defaults(run=run_import)
''', '''    bring.set_defaults(run=run_import)

    export = commands.add_parser("export", help="write the bookings as an iCalendar file")
    export.add_argument("file")
    export.set_defaults(run=run_export)
'''),
        (CLI, "def main(argv=None):", '''def run_export(args, store, rooms):
    with open(args.file, "w", encoding="utf-8", newline="") as out:
        out.write(to_ics(store.bookings, rooms))
    print("wrote %s" % args.file)


def main(argv=None):'''),
    ]},
    10: {"say": "`--reason`, and an unknown room ends with exit code 2."},
}
