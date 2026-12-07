"""Shipping labels as printed text."""


def format_label(address):
    lines = [address["name"], address["street"]]
    if address["country"] == "US":
        lines.append("%s %s" % (address["city"], address["zip"]))
    else:
        lines.append("%s %s" % (address["zip"], address["city"]))
        lines.append(address["country"])
    return "\n".join(lines)


def label_sheet(orders):
    return "\n\n".join("#%s\n%s" % (order.id, format_label(order.ship_to)) for order in orders)
