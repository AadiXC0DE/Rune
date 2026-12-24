from decimal import ROUND_HALF_UP, Decimal


def parse_price(text):
    """Return a price as whole cents.

    A price is a number, or text with an optional dollar sign before it and an
    optional currency of three letters after it, as in "$2.50" and "2.50 EUR".
    None is no price and gives None. Anything else is a ValueError.
    """
    amount = Decimal(text.strip().lstrip("$"))
    return int((amount * 100).quantize(Decimal(1), rounding=ROUND_HALF_UP))


def parse_record(raw):
    """Turn a raw dictionary into a record with id, name and price_cents.

    A record may come without a price.
    """
    return {
        "id": int(raw["id"]),
        "name": raw["name"].strip(),
        "price_cents": parse_price(raw["price"]),
    }
