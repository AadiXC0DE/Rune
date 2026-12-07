"""Pick lists for the warehouse floor."""


def pick_route(orders):
    """Order ids in the order the van is loaded: by country and code, then by id."""
    ordered = sorted(orders, key=lambda o: (o.ship_to["country"], o.ship_to["postal_code"], o.id))
    return [o.id for o in ordered]


def manifest(orders):
    rows = []
    for order in sorted(orders, key=lambda o: o.id):
        a = order.ship_to
        rows.append("%-8s %-8s %-12s %3d items" % (order.id, a["postal_code"], a["city"][:12], len(order.items)))
    return "\n".join(rows)
