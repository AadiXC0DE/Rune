"""The nightly CSV handed to the carrier."""

import csv
import io

from .rates import quote

COLUMNS = ["order_id", "name", "city", "postal_code", "country", "total_cents", "postage_cents"]


def to_csv(orders):
    out = io.StringIO()
    writer = csv.writer(out, lineterminator="\n")
    writer.writerow(COLUMNS)
    for order in orders:
        a = order.ship_to
        writer.writerow([
            order.id, a["name"], a["city"], a["postal_code"], a["country"],
            order.total_cents, quote(order),
        ])
    return out.getvalue()
