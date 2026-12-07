"""Sales tax for invoices. Amounts are integer cents; rates are percentages as strings."""

from decimal import Decimal


def line_tax(cents, rate):
    return int(Decimal(cents) * Decimal(rate) / 100)


def invoice_tax(lines, rate):
    """Tax for a whole invoice."""
    return sum(line_tax(cents, rate) for cents in lines)


def invoice_total(lines, rate):
    subtotal = sum(lines)
    return subtotal + invoice_tax(lines, rate)
