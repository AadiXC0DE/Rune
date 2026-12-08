"""Orders: what was bought and where it goes."""

from .address import normalize, validate


class Order:
    def __init__(self, order_id, ship_to, items):
        self.id = order_id
        self.ship_to = validate(normalize(ship_to))
        self.items = list(items)

    @property
    def total_cents(self):
        return sum(item["qty"] * item["price_cents"] for item in self.items)

    @property
    def weight_grams(self):
        return sum(item["qty"] * item.get("grams", 0) for item in self.items)

    def to_dict(self):
        return {"id": self.id, "ship_to": dict(self.ship_to), "items": [dict(i) for i in self.items]}


def group_by_postal_code(orders):
    groups = {}
    for order in orders:
        groups.setdefault(order.ship_to["postal_code"], []).append(order.id)
    return dict(sorted(groups.items()))
