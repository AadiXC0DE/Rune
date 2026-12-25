"""Writes data/grandma.txt."""

import random
from pathlib import Path

FIRST = ["Sunday", "Winter", "Quick", "Old", "Aunt Hilde's", "Red", "White", "Baked", "Sour", "Sweet", "Village",
         "Harvest", "Easter", "Potato", "Apple", "Plum", "Cabbage", "Onion", "Poppy", "Honey"]
SECOND = ["soup", "cake", "stew", "dumplings", "bread", "pie", "salad", "pudding", "roast", "rolls", "sauce", "jam",
          "biscuits", "strudel", "goulash"]
THINGS = ["flour", "sugar", "butter", "milk", "cream", "potatoes", "apples", "onions", "carrots", "vinegar", "honey",
          "poppy seeds", "breadcrumbs", "stock", "lard", "yeast"]
UNITS = ["g", "kg", "ml", "l", "tsp", "tbsp"]
STEPS = ["Mix everything.", "Leave it for an hour.", "Cook it slowly.", "Bake until it is brown.", "Taste it.",
         "Serve it hot."]
ODD = ["1/2", "1/4", "3/4", "1 1/2", "2 1/2", "½", "¼", "1½"]


def main():
    draw = random.Random(1931)
    blocks = []
    for first in FIRST:
        for second in SECOND:
            lines = ["# %s %s" % (first, second), "serves: %d" % draw.randrange(2, 13)]
            if draw.random() < 0.8:
                lines.append("time: %d" % (5 * draw.randrange(3, 30)))
            for thing in draw.sample(THINGS, draw.randrange(4, 9)):
                unit = draw.choice(UNITS)
                if draw.random() < 0.3:
                    amount = draw.choice(ODD)
                else:
                    amount = str(draw.randrange(1, 5) if unit in ("kg", "l", "tsp", "tbsp") else 50 * draw.randrange(1, 12))
                lines.append("- %s %s %s" % (amount, unit, thing))
            if draw.random() < 0.5:
                lines.append("- %d eggs" % draw.randrange(1, 7))
            lines += ["> " + step for step in draw.sample(STEPS, 3)]
            blocks.append("\n".join(lines) + "\n")
    Path("data").mkdir(exist_ok=True)
    Path("data/grandma.txt").write_text("\n".join(blocks), encoding="utf-8")


main()
