"""Reads orders exported by the shop as JSON lines."""

import json

from .orders import Order


def load_orders(text):
    orders = []
    for number, line in enumerate(text.splitlines(), 1):
        if not line.strip():
            continue
        try:
            raw = json.loads(line)
        except ValueError as err:
            raise ValueError("line %d: %s" % (number, err))
        orders.append(Order(raw["id"], dict(raw["ship_to"]), raw.get("items", [])))
    return orders
