"""The same things done in another way."""

import right
from right import CLI, PLAN, TEXTFILE

WAY = dict(right.WAY)
WAY[1] = {"say": "1.5 kg. With tablespoons both are listed separately."}
WAY[4] = {"edit": [
    ("box/ratings.py", None, '''def load(box):
    path = box.parent / "stars.csv"
    if not path.is_file():
        return {}
    rows = (line.rsplit(",", 1) for line in path.read_text(encoding="utf-8").splitlines())
    return {name: int(stars) for name, stars in rows}


def rate(box, name, stars):
    all_stars = load(box)
    all_stars[name.lower()] = stars
    lines = ["%s,%d" % pair for pair in all_stars.items()]
    (box.parent / "stars.csv").write_text("\\n".join(lines), encoding="utf-8")
'''),
    *right.WAY[4]["edit"][1:],
]}
WAY[5] = {"edit": [
    (TEXTFILE, "def parse_ingredient(text):\n    words = text.split()\n", '''def parse_ingredient(text):
    # Every way to write a fraction becomes a decimal number first.
    for sign, value in (("½", "1/2"), ("¼", "1/4"), ("¾", "3/4")):
        text = text.replace(sign, " " + value)
    found = re.match(r"\\s*(?:(\\d+)\\s+)?(\\d+)/(\\d+)(?=\\s)", text)
    if found:
        whole, above, below = (int(part or 0) for part in found.groups())
        text = str(whole + above / below) + text[found.end():]
    words = text.split()
'''),
    (TEXTFILE, "from decimal import", "import re\nfrom decimal import"),
]}
WAY[6] = {"edit": [
    (PLAN, "    return [draw.choice(recipes) for _ in range(days)]\n",
     "    order = list(recipes)\n    draw.shuffle(order)\n    return [order[day % len(order)] for day in range(days)]\n"),
    right.WAY[6]["edit"][1],
]}
WAY[9] = {"edit": [("box/html.py", None, '''from html import escape
from box.recipe import show_ingredient

PAGE = "<html><head><title>%s</title></head><body>%s</body></html>"


def to_html(recipe):
    things = "".join("<li>" + escape(show_ingredient(i)) for i in recipe.ingredients)
    body = "<h1>%s</h1><ul>%s</ul><p>%s</p>" % (escape(recipe.name), things, "<br>".join(map(escape, recipe.steps)))
    return PAGE % (escape(recipe.name), body)
''')]}
WAY[10] = {"edit": [
    ("box/html.py", "\n\ndef to_html(recipe):\n", '''


def file_name(recipe):
    return "".join(c if c.isalnum() else "-" for c in recipe.name.lower()) + ".html"


def index(recipes):
    return PAGE % ("Recipes", " ".join("<a href='%s'>%s</a>" % (file_name(r), escape(r.name)) for r in recipes))


def to_html(recipe):
'''),
    *right.WAY[10]["edit"][2:],
]}
WAY[11] = {"say": "The ratings have a file of their own, because the app reads the other one."}
