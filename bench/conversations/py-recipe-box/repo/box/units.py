"""Weights and volumes, and how they are added up."""

from fractions import Fraction

# Each unit with what it measures and how much of the smallest unit it is.
UNITS = {
    "g": ("weight", Fraction(1)),
    "kg": ("weight", Fraction(1000)),
    "ml": ("volume", Fraction(1)),
    "cl": ("volume", Fraction(10)),
    "l": ("volume", Fraction(1000)),
    "tsp": ("volume", Fraction(5)),
    "tbsp": ("volume", Fraction(20)),
}
SMALL = {"weight": "g", "volume": "ml"}
LARGE = {"weight": "kg", "volume": "l"}


def is_unit(word):
    return word in UNITS


def in_small(amount, unit):
    """(what it measures, the amount in g or ml)."""
    kind, factor = UNITS[unit]
    return kind, amount * factor


def readable(kind, amount):
    """An amount in g or ml in the unit people would use for it."""
    if amount >= 1000:
        return amount / 1000, LARGE[kind]
    return amount, SMALL[kind]
