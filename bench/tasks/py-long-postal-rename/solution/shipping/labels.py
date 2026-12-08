"""Shipping labels as printed text."""


def format_label(address):
    lines = [address["name"], address["street"]]
    if address["country"] == "US":
        lines.append("%s %s" % (address["city"], address["postal_code"]))
    else:
        lines.append("%s %s" % (address["postal_code"], address["city"]))
        lines.append(address["country"])
    return "\n".join(lines)


def label_sheet(orders):
    return "\n\n".join("#%s\n%s" % (order.id, format_label(order.ship_to)) for order in orders)
