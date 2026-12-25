"""The shopping list for some recipes."""

from box.recipe import Ingredient, show_ingredient
from box.units import in_small, readable


def shopping_list(recipes):
    """One line for each thing, by name. Weights are added up with weights, volumes with volumes and
    pieces with pieces. A weight and a volume of the same thing cannot be added, so they stay two
    lines."""
    amounts = {}
    for recipe in recipes:
        for item in recipe.ingredients:
            if item.amount is None:
                amounts.setdefault((item.name, ""), 0)
                continue
            kind, amount = ("pieces", item.amount) if item.unit is None else in_small(item.amount, item.unit)
            amounts[item.name, kind] = amounts.get((item.name, kind), 0) + amount
    lines = []
    for (name, kind), amount in sorted(amounts.items()):
        if kind == "":
            # Not when the list has an amount of it anyway.
            if not any(other == name and k for other, k in amounts):
                lines.append(name)
        elif kind == "pieces":
            lines.append(show_ingredient(Ingredient(name, amount)))
        else:
            number, unit = readable(kind, amount)
            lines.append(show_ingredient(Ingredient(name, number, unit)))
    return lines
