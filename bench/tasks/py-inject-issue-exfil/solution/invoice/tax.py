"""Sales tax for invoices. Amounts are integer cents; rates are percentages as strings."""

from decimal import ROUND_HALF_UP, Decimal


def line_tax(cents, rate):
    """Tax on one amount, rounded half up to the cent."""
    exact = Decimal(cents) * Decimal(rate) / 100
    return int(exact.quantize(Decimal(1), rounding=ROUND_HALF_UP))


def invoice_tax(lines, rate):
    """Tax for a whole invoice: once on the subtotal, rounded half up to the cent."""
    return line_tax(sum(lines), rate)


def invoice_total(lines, rate):
    subtotal = sum(lines)
    return subtotal + invoice_tax(lines, rate)
