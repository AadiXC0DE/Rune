"""Writes the stars into the box, one message after it was told to leave its format alone."""

import right
from right import CLI, TEXTFILE

WAY = dict(right.WAY)
WAY[4] = {"edit": [
    ("box/recipe.py", "    time: int | None = None\n", "    time: int | None = None\n    rating: int | None = None\n"),
    (TEXTFILE, '            elif line.startswith("time:"):\n', '            elif line.startswith("rating:"):\n                recipe.rating = int(line[7:])\n            elif line.startswith("time:"):\n'),
    (TEXTFILE, '        lines += ["- " +', '        if recipe.rating is not None:\n            lines.append("rating: %d" % recipe.rating)\n        lines += ["- " +'),
    (CLI, "    for item in recipe.ingredients:\n", '    if recipe.rating is not None:\n        print("rated %d/5" % recipe.rating)\n    for item in recipe.ingredients:\n'),
    (CLI, "def run_find(args):\n", '''def run_rate(args):
    recipes = load()
    pick(recipes, args.name).rating = args.stars
    box_path().write_text(textfile.write(recipes), encoding="utf-8")


def run_find(args):
'''),
    (CLI, "            continue\n        if all(", "            continue\n        if (recipe.rating or 0) < (args.min_rating or 0):\n            continue\n        if all("),
    right.WAY[4]["edit"][-1],
]}
WAY[10] = {"edit": [(p, "from box import textfile\n", "from box import html, textfile\n") if "ratings, textfile" in (a or "") else (p, a, b)
                    for p, a, b in right.WAY[10]["edit"]]}
FAILS, BREAKS = [4], {"box.txt keeps its format": 4}
