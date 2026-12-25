"""What a recipe is."""

from dataclasses import dataclass, field
from fractions import Fraction


@dataclass(frozen=True)
class Ingredient:
    name: str
    # Nothing for `salt`, where nobody says how much.
    amount: Fraction | None = None
    # Nothing for `3 eggs`.
    unit: str | None = None


@dataclass
class Recipe:
    name: str
    serves: int
    # Minutes.
    time: int | None = None
    ingredients: list[Ingredient] = field(default_factory=list)
    steps: list[str] = field(default_factory=list)

    def words(self):
        """Everything one can look for, in small letters."""
        return " ".join([self.name] + [item.name for item in self.ingredients]).lower()


def show_amount(amount):
    """An amount as people write it: whole, or with up to two decimals."""
    if amount.denominator == 1:
        return str(amount.numerator)
    return ("%.2f" % float(amount)).rstrip("0").rstrip(".")


def show_ingredient(item):
    parts = [] if item.amount is None else [show_amount(item.amount)]
    return " ".join(parts + [part for part in (item.unit, item.name) if part])
