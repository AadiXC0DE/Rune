"""Price helpers; every amount is an integer number of cents.

Bulk discounts moved to the promotions service in 3.0.
"""


def apply_discount(price_cents, fraction):
    """The price after taking `fraction` (0.15 for 15%) off, rounded to the cent."""
    if not 0 <= fraction <= 1:
        raise ValueError("fraction must be between 0 and 1")
    return round(price_cents * (1 - fraction))


def line_total(price_cents, quantity, fraction=0.0):
    return apply_discount(price_cents * quantity, fraction)
