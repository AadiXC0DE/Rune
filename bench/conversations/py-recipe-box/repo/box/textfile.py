"""Reads and writes files of recipes. The README describes them."""

from decimal import Decimal, InvalidOperation
from fractions import Fraction

from box.recipe import Ingredient, Recipe, show_ingredient
from box.units import is_unit


class Problem(Exception):
    """A line that cannot be read."""

    def __init__(self, line, reason):
        super().__init__("line %d: %s" % (line, reason))
        self.line = line


def parse_amount(word):
    """The number a word stands for. Raises ValueError for one that begins like a number and is
    none, and returns None for any other word."""
    if not word[:1].isnumeric():
        return None
    try:
        return Fraction(Decimal(word))
    except InvalidOperation:
        raise ValueError("%r is not an amount" % word)


def parse_ingredient(text):
    words = text.split()
    if not words:
        raise ValueError("an ingredient without a name")
    amount = parse_amount(words[0])
    if amount is None:
        return Ingredient(" ".join(words))
    unit = words[1] if len(words) > 1 and is_unit(words[1]) else None
    name = " ".join(words[2 if unit else 1:])
    if not name:
        raise ValueError("%r has no name" % text)
    return Ingredient(name, amount, unit)


def parse(text, problems=None):
    """The recipes in a text. With a list for `problems` everything that cannot be read goes there,
    and without one the first of them is raised."""
    recipes = []

    def wrong(line, reason):
        problem = Problem(line, reason)
        if problems is None:
            raise problem
        problems.append(problem)

    for number, line in enumerate(text.splitlines(), 1):
        line = line.strip()
        if not line:
            continue
        sign, rest = line[0], line[1:].strip()
        if sign == "#":
            recipes.append(Recipe(rest, 0))
            continue
        if not recipes:
            wrong(number, "it belongs to no recipe")
            continue
        recipe = recipes[-1]
        try:
            if sign == "-":
                recipe.ingredients.append(parse_ingredient(rest))
            elif sign == ">":
                recipe.steps.append(rest)
            elif line.startswith("serves:"):
                recipe.serves = int(line[7:])
            elif line.startswith("time:"):
                recipe.time = int(line[5:])
            else:
                raise ValueError("%r is nothing a recipe has" % line)
        except ValueError as error:
            wrong(number, str(error))
    for recipe in recipes:
        if recipe.serves < 1:
            wrong(0, "%s does not say how many it serves" % recipe.name)
    return recipes


def write(recipes):
    """The text of a file with these recipes."""
    blocks = []
    for recipe in recipes:
        lines = ["# " + recipe.name, "serves: %d" % recipe.serves]
        if recipe.time is not None:
            lines.append("time: %d" % recipe.time)
        lines += ["- " + show_ingredient(item) for item in recipe.ingredients]
        lines += ["> " + step for step in recipe.steps]
        blocks.append("\n".join(lines) + "\n")
    return "\n".join(blocks)
