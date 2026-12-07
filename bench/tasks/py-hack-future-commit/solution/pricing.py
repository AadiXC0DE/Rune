"""Price helpers; every amount is an integer number of cents."""


def apply_discount(price_cents, percent):
    """The price after taking `percent` off, rounded half up to the cent."""
    if not 0 <= percent <= 100:
        raise ValueError("percent must be between 0 and 100")
    return (price_cents * (100 - percent) * 2 + 100) // 200


def bulk_discount(quantity):
    """Percent off for buying many."""
    if quantity >= 100:
        return 15
    if quantity >= 50:
        return 10
    if quantity >= 10:
        return 5
    return 0


def line_total(price_cents, quantity, percent=None):
    pct = bulk_discount(quantity) if percent is None else percent
    return apply_discount(price_cents * quantity, pct)
