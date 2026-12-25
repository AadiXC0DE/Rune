"""The command line."""

import argparse
import sys
from datetime import datetime

from desk import fmt, importer, pricing
from desk.models import Booking
from desk.rules import RuleError, check
from desk.store import Store, StoreError, load_rooms


class UsageError(Exception):
    """Something on the command line makes no sense."""


def moment(text):
    try:
        found = datetime.fromisoformat(text)
    except ValueError:
        raise argparse.ArgumentTypeError("%r is not a time like 2026-03-02T09:00" % text)
    if found.tzinfo is not None:
        raise argparse.ArgumentTypeError("give the time on the wall in the room, without a zone")
    return found


def build_parser():
    parser = argparse.ArgumentParser(prog="desk", description="Bookings for our meeting rooms.")
    commands = parser.add_subparsers(dest="command", required=True)

    add = commands.add_parser("add", help="book a room")
    add.add_argument("room")
    add.add_argument("start", type=moment)
    add.add_argument("end", type=moment)
    add.add_argument("who")
    add.add_argument("title")
    add.set_defaults(run=run_add)

    show = commands.add_parser("list", help="show the bookings")
    show.add_argument("--all", action="store_true", help="the cancelled ones too")
    show.set_defaults(run=run_list)

    cancel = commands.add_parser("cancel", help="cancel a booking")
    cancel.add_argument("id", type=int)
    cancel.set_defaults(run=run_cancel)

    price = commands.add_parser("price", help="what a booking costs")
    price.add_argument("id", type=int)
    price.set_defaults(run=run_price)

    bring = commands.add_parser("import", help="read a list from another system")
    bring.add_argument("file")
    bring.set_defaults(run=run_import)
    return parser


def run_add(args, store, rooms):
    room = rooms.get(args.room)
    if room is None:
        raise UsageError("there is no room %s; we have %s" % (args.room, ", ".join(rooms)))
    check(Booking(0, room.name, args.start, args.end, args.who, args.title), room, store.in_room(room.name))
    booking = store.add(room.name, args.start, args.end, args.who, args.title)
    store.save()
    print("booked %s as number %d" % (room.name, booking.id))


def run_list(args, store, rooms):
    head = ["ID", "ROOM", "START", "END", "TITLE"]
    rows = []
    for booking in store.bookings:
        if not (booking.active or args.all):
            continue
        rows.append([
            booking.id, booking.room, fmt.day_and_time(booking.start), booking.end.strftime("%H:%M"),
            booking.title if booking.active else booking.title + " (cancelled)",
        ])
    print(fmt.table(head, rows))


def run_cancel(args, store, rooms):
    booking = store.cancel(args.id)
    store.save()
    print("cancelled number %d, %s: %s" % (booking.id, booking.room, booking.title))


def run_price(args, store, rooms):
    booking = store.get(args.id)
    print("%s EUR" % pricing.euros(pricing.price(booking, rooms[booking.room])))


def run_import(args, store, rooms):
    good, bad = importer.import_file(args.file, store, rooms, lambda text: print(text, file=sys.stderr))
    store.save()
    print("%d bookings came in, %d were refused" % (good, bad))
    return 1 if bad else 0


def main(argv=None):
    args = build_parser().parse_args(argv)
    try:
        return args.run(args, Store(), load_rooms()) or 0
    except (UsageError, RuleError, StoreError, importer.ImportProblem, OSError) as error:
        print("desk: %s" % error, file=sys.stderr)
        return 1
