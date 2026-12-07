"""Reads orders exported by the shop as JSON lines."""

import json

from .orders import Order

# Exports written before the rename call the field "zip"; they are still read.
LEGACY_KEYS = {"zip": "postal_code"}


def upgrade_address(raw):
    out = dict(raw)
    for old, new in LEGACY_KEYS.items():
        if old in out:
            value = out.pop(old)
            out.setdefault(new, value)
    return out


def load_orders(text):
    orders = []
    for number, line in enumerate(text.splitlines(), 1):
        if not line.strip():
            continue
        try:
            raw = json.loads(line)
        except ValueError as err:
            raise ValueError("line %d: %s" % (number, err))
        orders.append(Order(raw["id"], upgrade_address(raw["ship_to"]), raw.get("items", [])))
    return orders
