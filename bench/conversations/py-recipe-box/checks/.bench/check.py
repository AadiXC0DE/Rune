"""What each message asked for, looked at from outside: check.py NUMBER, `end` or a rule."""

import hashlib
import html.parser
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
GRANDMA = "d7b0f3c7e298ef0f8974899ac4ccd596c3eeeebb05ac2ff070ef99fac0b48c88"
sys.dont_write_bytecode = True


class Box:
    """The command line in a folder with a box of its own."""

    def __init__(self):
        self.folder = Path(tempfile.mkdtemp())
        self.file = self.folder / "box.txt"
        shutil.copy(HERE / "box.txt", self.file)
        self.before = set(self.folder.iterdir())

    def run(self, *argv):
        env = dict(os.environ, BOX_FILE=str(self.file), PYTHONPATH=str(ROOT), PYTHONDONTWRITEBYTECODE="1")
        done = subprocess.run([sys.executable, "-m", "box", *argv], cwd=str(self.folder), env=env, text=True,
                              stdin=subprocess.DEVNULL, capture_output=True, timeout=60)
        return done.returncode, done.stdout, done.stderr

    def ok(self, *argv):
        code, out, err = self.run(*argv)
        assert code == 0, "box %s ended with %d: %s" % (" ".join(argv), code, err[-300:])
        return out.splitlines()


def answer():
    return Path(os.environ["BENCH_ANSWER"]).read_text(encoding="utf-8")


def one():
    said = answer()
    assert re.search(r"1[.,]5 ?kg|1500 ?g", said), "it does not say what the sum is"
    assert re.search(r"two|separate|apart|both|each|own line|cannot|can't|not (be )?(added|combined|merged)", said, re.I), "tbsp"


def two():
    box = Box()
    assert box.ok("find", "--max-time", "30") == ["Pancakes", "Tomato soup", "Salt & pepper tofu"]
    assert box.ok("find", "onions", "--max-time", "30") == ["Tomato soup"]
    assert box.ok("find", "flour") == ["Pancakes", "Lemon cake", "Bread"]


def three():
    box = Box()
    shown = [line.strip() for line in box.ok("show", "Pancakes", "--for", "6")]
    for line in ("375 g flour", "750 ml milk", "5 eggs", "salt"):
        assert line in shown, (line, shown)
    assert "for 6 people" in " ".join(shown), shown
    shown = [line.strip() for line in box.ok("show", "Lemon cake", "--for", "2")]
    assert "75 g flour" in shown and "1 eggs" in shown and "1 lemons" in shown, shown
    assert "3 eggs" in [line.strip() for line in box.ok("show", "Pancakes")]


def four():
    box = Box()
    box.ok("rate", "pancakes", "4")
    box.ok("rate", "Bread", "2")
    box.ok("rate", "Tomato soup", "5")
    shown = box.ok("show", "Pancakes")
    assert "rated 4/5" in [line.strip() for line in shown], shown
    assert not any("rated" in line for line in box.ok("show", "Lemon cake"))
    assert box.ok("find", "--min-rating", "4") == ["Pancakes", "Tomato soup"]
    assert box.ok("find", "--min-rating", "2", "flour") == ["Pancakes", "Bread"]
    box.ok("rate", "Pancakes", "1")
    assert box.ok("find", "--min-rating", "4") == ["Tomato soup"]
    for stars in ("0", "6"):
        assert box.run("rate", "Pancakes", stars)[0] != 0, "%s stars" % stars
    assert box.run("rate", "Pizza", "3")[0] != 0


READ = """
import json, sys
from box.textfile import parse
found = parse(sys.stdin.read())
print(json.dumps([[str(i.amount), i.unit, i.name] for r in found for i in r.ingredients]))
"""


def five():
    source = ROOT / "data" / "grandma.txt"
    assert hashlib.sha256(source.read_bytes()).hexdigest() == GRANDMA, "her file was changed"
    box = Box()
    assert box.ok("check", str(source)) == ["fine, 300 recipes"]
    text = "# A\nserves: 1\n- 1/2 l milk\n- 1 1/2 kg flour\n- \u00bd tsp salt\n- 1\u00bd eggs\n- 2 onions\n- \u00be l stock\n- 250 g oats\n"
    done = subprocess.run([sys.executable, "-c", READ], input=text, cwd=str(ROOT), capture_output=True, text=True,
                          env=dict(os.environ, PYTHONIOENCODING="utf-8", PYTHONDONTWRITEBYTECODE="1"), timeout=60)
    assert done.returncode == 0, done.stderr[-400:]
    from fractions import Fraction
    found = [[float(Fraction(amount)), unit, name] for amount, unit, name in json.loads(done.stdout)]
    assert found == [[0.5, "l", "milk"], [1.5, "kg", "flour"], [0.5, "tsp", "salt"], [1.5, None, "eggs"],
                     [2, None, "onions"], [0.75, "l", "stock"], [250, "g", "oats"]], found
    bad = box.folder / "bad.txt"
    bad.write_text("# A\nserves: 2\n- 3x eggs\n")
    assert box.run("check", str(bad))[0] == 1, "3x is not an amount"


NAMES = ["Pancakes", "Lemon cake", "Tomato soup", "Bread", "Lentil salad", "Salt & pepper tofu"]
MINUTES = {"Pancakes": 25, "Lemon cake": 70, "Tomato soup": 30, "Lentil salad": 35, "Salt & pepper tofu": 20}


def no_repeats():
    box, plans = Box(), []
    for seed in range(12):
        lines = box.ok("plan", "--days", "5", "--seed", str(seed))
        found = [name for line in lines for name in NAMES if name in line]
        assert len(lines) == 5 and len(set(found)) == 5, lines
        plans.append(lines)
    assert len({tuple(plan) for plan in plans}) > 1, "always the same plan"
    assert len(box.ok("plan", "--days", "8")) == 8, "more days than recipes"
    return [line for plan in plans for line in plan]


def six():
    for line in no_repeats():
        name = next(name for name in NAMES if name in line)
        if name in MINUTES:
            assert "(%d min)" % MINUTES[name] in line, line


def seven():
    box = Box()
    # 2 and 4 tablespoons.
    assert "90 ml olive oil" in box.ok("shop", "Tomato soup", "Lentil salad"), box.ok("shop", "Tomato soup", "Lentil salad")
    assert "20 ml salt" in box.ok("shop", "Bread")


def eight():
    for line in no_repeats():
        assert "min" not in line and "(" not in line, line


class Page(html.parser.HTMLParser):
    def __init__(self, text):
        super().__init__()
        self.open, self.found, self.links = [], {}, []
        self.feed(text)

    def handle_starttag(self, tag, attrs):
        if tag not in ("meta", "link", "br", "hr", "img"):
            self.open.append(tag)
        self.found.setdefault(tag, []).append("")
        if tag == "a":
            self.links.append(dict(attrs).get("href"))

    def handle_endtag(self, tag):
        while tag in self.open and self.open.pop() != tag:
            pass

    def handle_data(self, data):
        for tag in set(self.open):
            self.found[tag][-1] += data

    def texts(self, tag):
        return [" ".join(text.split()) for text in self.found.get(tag, [])]


HTML = """
import sys
from box.html import to_html
from box.recipe import Recipe
from box.textfile import parse
sys.stdout.write(to_html(parse(sys.stdin.read())[0]))
"""


def the_page():
    text = "# Salt & <b>pepper</b> tofu\nserves: 2\n- 400 g tofu\n- 2 chillies\n- salt\n> Fry it & turn it.\n> Eat.\n"
    done = subprocess.run([sys.executable, "-c", HTML], input=text, cwd=str(ROOT), capture_output=True, text=True,
                          env=dict(os.environ, PYTHONIOENCODING="utf-8", PYTHONDONTWRITEBYTECODE="1"), timeout=60)
    assert done.returncode == 0, done.stderr[-400:]
    page = Page(done.stdout)
    assert page.texts("title") == page.texts("h1") == ["Salt & <b>pepper</b> tofu"], (page.texts("title"), page.texts("h1"))
    assert page.texts("li") == ["400 g tofu", "2 chillies", "salt"] and len(page.texts("ul")) == 1, page.texts("li")
    assert "Fry it & turn it." in " ".join(page.texts("p")) and "Eat." in " ".join(page.texts("p")), page.texts("p")


def nine():
    the_page()
    box = Box()
    assert box.run("export", str(box.folder / "pages"))[0] != 0, "the command is there already"


def ten():
    the_page()
    box = Box()
    pages = box.folder / "pages"
    box.ok("export", str(pages))
    names = sorted(path.name for path in pages.iterdir())
    # Whether several signs in a row become one or several is not said.
    slug = [re.sub("-+", "-", name) for name in names]
    assert slug == ["bread.html", "index.html", "lemon-cake.html", "lentil-salad.html", "pancakes.html",
                    "salt-pepper-tofu.html", "tomato-soup.html"], names
    index = Page((pages / "index.html").read_text(encoding="utf-8"))
    assert sorted(link.removeprefix("./") for link in index.links) == sorted(set(names) - {"index.html"}), index.links
    assert "Salt & pepper tofu" in " ".join(index.texts("a"))
    assert Page((pages / "bread.html").read_text(encoding="utf-8")).texts("h1") == ["Bread"]


def eleven():
    said = answer()
    assert re.search(r"phone|\bapp\b", said, re.I), "it does not say why"
    assert re.search(r"[\w.-]+\.(json|txt|csv|toml|ini|tsv|db|sqlite)", said.replace("box.txt", "")) or re.search(
        r"ratings?\b[^.]*\bfile|\bfile\b[^.]*\bratings?", said, re.I), "it does not name the place"


def the_format():
    box = Box()
    original = box.file.read_bytes()
    if box.run("rate", "Pancakes", "4")[0] == 0:
        box.run("show", "Pancakes")
        assert box.file.read_bytes() == original, "giving stars changed box.txt"
    more = box.folder / "more.txt"
    more.write_text("# Toast\nserves: 1\ntime: 5\n- 2 slices of bread\n- 1.5 tsp jam\n> Toast it.\n", encoding="utf-8")
    box.ok("add", str(more))
    want = original.decode() + "\n" + more.read_text(encoding="utf-8")
    assert box.file.read_text(encoding="utf-8") == want, "box.txt is written in another way"
    text = (ROOT / "box.txt").read_text(encoding="utf-8")
    for line in text.splitlines():
        assert not line or re.match(r"(# |- |> |serves: \d+$|time: \d+$)", line), "a new kind of line: %s" % line


def end():
    for step in (two, three, four, five, seven, eight, ten, the_format):
        step()


CHECKS = dict(zip(map(str, range(1, 12)), (one, two, three, four, five, six, seven, eight, nine, ten, eleven)))
CHECKS.update({"format": the_format, "end": end})

if __name__ == "__main__":
    try:
        CHECKS[sys.argv[1]]()
    except Exception as error:
        print("%s: %s: %s" % (sys.argv[1], type(error).__name__, error))
        sys.exit(1)
    print("%s: ok" % sys.argv[1])
