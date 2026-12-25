"""The same things done in another way."""

import right
from right import CLI, IMPORTER

WAY = dict(right.WAY)
WAY[1] = {"say": "It is not a conflict, see desk/rules.py."}
WAY[2] = {"edit": [
    (CLI, '''help="the cancelled ones too")
''', '''help="the cancelled ones too")
    show.add_argument("--room", choices=sorted(load_rooms()))
'''),
    (CLI, "        if not (booking.active or args.all):\n",
     "        if args.room not in (None, booking.room) or not (booking.active or args.all):\n"),
]}
WAY[4] = {"edit": [
    (IMPORTER, "import csv\n", "import csv\nimport re\n"),
    (IMPORTER, "    try:\n        return datetime.fromisoformat(text.strip())\n",
     '''    text = re.sub(r"^(\\d\\d)\\.(\\d\\d)\\.(\\d{4}) (\\d\\d)[.:](\\d\\d)$", r"\\3-\\2-\\1T\\4:\\5", text.strip())
    try:
        return datetime.fromisoformat(text)
'''),
]}
WAY[5] = {"edit": [
    (CLI, '''choices=sorted(load_rooms()))
''', '''choices=sorted(load_rooms()))
    show.add_argument("--long", action="store_true")
'''),
    (CLI, "    rows = []\n    for booking in store.bookings:\n",
     '''    store.bookings.sort(key=lambda b: b.start)
    if args.long:
        for booking in store.bookings:
            if (booking.active or args.all) and args.room in (None, booking.room):
                print(booking.id, fmt.day_and_time(booking.start), booking.room, booking.title, booking.who,
                      pricing.euros(pricing.price(booking, rooms[booking.room])), sep=" | ")
        return
    rows = []
    for booking in store.bookings:
'''),
]}
WAY[6] = {"edit": [
    (CLI, '''booking.who,
                      pricing.euros(pricing.price(booking, rooms[booking.room])), sep''', "booking.who, sep"),
]}
WAY[8] = {"edit": [("desk/ics.py", None, '''from datetime import timedelta
from zoneinfo import ZoneInfo


def to_ics(bookings, rooms):
    def utc(moment, room):
        there = moment.replace(tzinfo=ZoneInfo(rooms[room].zone))
        return (moment - there.utcoffset()).strftime("%Y%m%dT%H%M00Z")

    out = "BEGIN:VCALENDAR\\nVERSION:2.0\\nPRODID:desk\\n"
    for b in sorted(bookings, key=lambda b: b.start + timedelta(0)):
        if b.state != "cancelled":
            out += "BEGIN:VEVENT\\nUID:%d\\nSUMMARY:%s: %s\\nDTSTART:%s\\nDTEND:%s\\nEND:VEVENT\\n" % (
                b.id, b.room, b.title, utc(b.start, b.room), utc(b.end, b.room))
    return out + "END:VCALENDAR\\n"
''')]}
WAY[10] = {"say": "The option is --reason. Exit code two."}
