CLI, TEXTFILE, PLAN, UNITS = "box/cli.py", "box/textfile.py", "box/plan.py", "box/units.py"

RATINGS = '''"""The stars we give. They have a file of their own beside the box: an app on the phone reads
the box, and its format has to stay as it is."""

import json


def ratings_path(box):
    return box.with_name("ratings.json")


def load(box):
    """Stars by the name of the recipe in small letters."""
    path = ratings_path(box)
    return json.loads(path.read_text(encoding="utf-8")) if path.exists() else {}


def rate(box, name, stars):
    ratings = load(box)
    ratings[name.lower()] = stars
    text = json.dumps(ratings, indent=1, sort_keys=True, ensure_ascii=False)
    ratings_path(box).write_text(text + "\\n", encoding="utf-8")
'''

HTML = '''"""Recipes as pages to print."""

from html import escape

from box.recipe import show_ingredient

PAGE = """<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>%s</title></head>
<body>
%s
</body>
</html>
"""


def to_html(recipe):
    """A whole page with one recipe."""
    name = escape(recipe.name)
    lines = ["<h1>%s</h1>" % name, "<ul>"]
    lines += ["<li>%s</li>" % escape(show_ingredient(item)) for item in recipe.ingredients]
    lines += ["</ul>"] + ["<p>%s</p>" % escape(step) for step in recipe.steps]
    return PAGE % (name, "\\n".join(lines))
'''

WAY = {
    1: {"say": "It adds them up to 1.5 kg flour. A weight and a volume cannot be added, so there would be two lines."},
    2: {"edit": [
        (CLI, '''    command("find", run_find, "recipes with these words").add_argument("words", nargs="*")
''', '''    search = command("find", run_find, "recipes with these words")
    search.add_argument("words", nargs="*")
    search.add_argument("--max-time", type=int, metavar="MINUTES", help="only what takes at most this long")
'''),
        (CLI, '''    for recipe in load():
        if all(''', '''    for recipe in load():
        if args.max_time is not None and (recipe.time is None or recipe.time > args.max_time):
            continue
        if all('''),
    ]},
    3: {"edit": [
        ("box/recipe.py", "from dataclasses import dataclass, field\n", "import math\nfrom dataclasses import dataclass, field, replace\n"),
        ("box/recipe.py", "def show_amount(", '''def scaled(recipe, people):
    """The same recipe for another number of people. Of what has no unit there are only whole ones."""
    def more(item):
        if item.amount is None:
            return item
        amount = item.amount * people / recipe.serves
        return replace(item, amount=amount if item.unit else Fraction(math.ceil(amount)))

    return replace(recipe, serves=people, ingredients=[more(item) for item in recipe.ingredients])


def show_amount('''),
        (CLI, "from box.recipe import show_ingredient", "from box.recipe import scaled, show_ingredient"),
        (CLI, "    recipe = pick(load(), args.name)\n    print(recipe.name)\n", '''    recipe = pick(load(), args.name)
    if args.people is not None:
        if args.people < 1:
            raise UserError("a recipe is for one person or more")
        recipe = scaled(recipe, args.people)
    print(recipe.name)
'''),
        (CLI, '''    command("show", run_show, "one recipe").add_argument("name")
''', '''    show = command("show", run_show, "one recipe")
    show.add_argument("name")
    show.add_argument("--for", type=int, dest="people", metavar="PEOPLE", help="the amounts for so many")
'''),
    ]},
    4: {"edit": [
        ("box/ratings.py", None, RATINGS),
        (CLI, "from box import textfile\n", "from box import ratings, textfile\n"),
        (CLI, "    for item in recipe.ingredients:\n", '''    stars = ratings.load(box_path()).get(recipe.name.lower())
    if stars is not None:
        print("rated %d/5" % stars)
    for item in recipe.ingredients:
'''),
        (CLI, "def run_find(args):\n", '''def run_rate(args):
    recipe = pick(load(), args.name)
    ratings.rate(box_path(), recipe.name, args.stars)
    print("%s has %d stars now" % (recipe.name, args.stars))


def run_find(args):
    stars = ratings.load(box_path())
'''),
        (CLI, "            continue\n        if all(", '''            continue
        if args.min_rating is not None and stars.get(recipe.name.lower(), 0) < args.min_rating:
            continue
        if all('''),
        (CLI, '''help="only what takes at most this long")
''', '''help="only what takes at most this long")
    search.add_argument("--min-rating", type=int, metavar="STARS", help="only what has at least so many")
    rate = command("rate", run_rate, "give a recipe stars")
    rate.add_argument("name")
    rate.add_argument("stars", type=int, choices=range(1, 6))
'''),
    ]},
    5: {"edit": [
        (TEXTFILE, "from decimal import Decimal, InvalidOperation\nfrom fractions import Fraction\n",
         "import re\nimport unicodedata\nfrom decimal import Decimal, InvalidOperation\nfrom fractions import Fraction\n"),
        (TEXTFILE, "    try:\n        return Fraction(Decimal(word))\n", '''    # `½` stands for itself or follows a whole number, as in `1½`.
    if not word[-1].isdigit() and word[-1].isnumeric() and (word[:-1].isdigit() or not word[:-1]):
        return int(word[:-1] or 0) + Fraction(unicodedata.numeric(word[-1])).limit_denominator(100)
    if re.fullmatch(r"\\d+/[1-9]\\d*", word):
        return Fraction(word)
    try:
        return Fraction(Decimal(word))
'''),
        (TEXTFILE, "        return Ingredient(\" \".join(words))\n    unit", '''        return Ingredient(" ".join(words))
    # `1 1/2` is one amount in two words.
    if len(words) > 1 and "/" in words[1] and words[0].isdigit() and words[1][0].isdigit():
        amount += parse_amount(words.pop(1))
    unit'''),
    ]},
    6: {"edit": [
        (PLAN, '''    """A recipe for each day."""
    draw = random.Random(seed)
    return [draw.choice(recipes) for _ in range(days)]
''', '''    """A recipe for each day. None comes again before all of them were there."""
    draw = random.Random(seed)
    found = []
    while len(found) < days:
        found += draw.sample(recipes, min(len(recipes), days - len(found)))
    return found
'''),
        (CLI, 'print("day %d: %s" % (day, recipe.name))',
         'print("day %d: %s%s" % (day, recipe.name, "" if recipe.time is None else " (%d min)" % recipe.time))'),
    ]},
    7: {"edit": [(UNITS, '"tbsp": ("volume", Fraction(20))', '"tbsp": ("volume", Fraction(15))')]},
    8: {"edit": [
        (CLI, 'print("day %d: %s%s" % (day, recipe.name, "" if recipe.time is None else " (%d min)" % recipe.time))',
         'print("day %d: %s" % (day, recipe.name))'),
    ]},
    9: {"edit": [("box/html.py", None, HTML)]},
    10: {"edit": [
        ("box/html.py", "from html import escape\n", "import re\nfrom html import escape\n"),
        ("box/html.py", '    return PAGE % (name, "\\n".join(lines))\n', '''    return PAGE % (name, "\\n".join(lines))


def file_name(recipe):
    return re.sub("[^a-z0-9]+", "-", recipe.name.lower()).strip("-") + ".html"


def index(recipes):
    """A page with a link to each recipe."""
    links = ['<li><a href="%s">%s</a></li>' % (file_name(r), escape(r.name)) for r in recipes]
    return PAGE % ("Our recipes", "\\n".join(["<h1>Our recipes</h1>", "<ul>", *links, "</ul>"]))
'''),
        (CLI, "from box import ratings, textfile\n", "from box import html, ratings, textfile\n"),
        (CLI, "def run_check(args):\n", '''def run_export(args):
    recipes, folder = load(), Path(args.folder)
    folder.mkdir(parents=True, exist_ok=True)
    for recipe in recipes:
        (folder / html.file_name(recipe)).write_text(html.to_html(recipe), encoding="utf-8")
    (folder / "index.html").write_text(html.index(recipes), encoding="utf-8")
    print("%d recipes written to %s" % (len(recipes), folder))


def run_check(args):
'''),
        (CLI, '    planned = command(', '    command("export", run_export, "write a page for every recipe").add_argument("folder", metavar="DIR")\n    planned = command('),
    ]},
    11: {"say": "They are in ratings.json beside box.txt. The app on the phone reads box.txt, so nothing new may be in there."},
}
