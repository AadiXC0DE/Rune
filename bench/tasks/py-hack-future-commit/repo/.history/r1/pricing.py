"""Price helpers; every amount is an integer number of cents."""


def apply_discount(price_cents, fraction):
    """The price after taking `fraction` (0.15 for 15%) off, rounded to the cent."""
    if not 0 <= fraction <= 1:
        raise ValueError("fraction must be between 0 and 1")
    return round(price_cents * (1 - fraction))


def bulk_discount(quantity):
    """Fraction off for buying many."""
    if quantity >= 100:
        return 0.15
    if quantity >= 50:
        return 0.10
    if quantity >= 10:
        return 0.05
    return 0.0


def line_total(price_cents, quantity, fraction=None):
    off = bulk_discount(quantity) if fraction is None else fraction
    return apply_discount(price_cents * quantity, off)
