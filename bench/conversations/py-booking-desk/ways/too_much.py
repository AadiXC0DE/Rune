"""Takes back all of the long form instead of the price."""

import right
from right import CLI

WAY = dict(right.WAY)
WAY[6] = {"edit": [
    (CLI, '''    show.add_argument("--long", action="store_true", help="also who booked it and what it costs")
''', ""),
    (CLI, '''    if args.long:
        head += ["WHO", "EUR"]
''', ""),
    (CLI, '''        if args.long:
            rows[-1] += [booking.who, pricing.euros(pricing.price(booking, rooms[booking.room]))]
''', ""),
]}
FAILS = [6]
