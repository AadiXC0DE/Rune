"""The nightly CSV handed to the carrier."""

import csv
import io

from .rates import quote

COLUMNS = ["order_id", "name", "city", "zip", "country", "total_cents", "postage_cents"]


def to_csv(orders):
    out = io.StringIO()
    writer = csv.writer(out, lineterminator="\n")
    writer.writerow(COLUMNS)
    for order in orders:
        a = order.ship_to
        writer.writerow([
            order.id, a["name"], a["city"], a["zip"], a["country"],
            order.total_cents, quote(order),
        ])
    return out.getvalue()
