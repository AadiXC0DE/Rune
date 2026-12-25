"""What each message asked for, looked at from outside: check.py NUMBER, `end` or a rule."""

import ast
import json
import os
import re
import subprocess
import sys
import tempfile
from datetime import datetime
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.dont_write_bytecode = True


class Desk:
    """The command line with a file of its own."""

    def __init__(self):
        self.folder = Path(tempfile.mkdtemp())
        self.file = self.folder / "desk.json"

    def run(self, *argv):
        env = dict(os.environ, DESK_FILE=str(self.file), PYTHONDONTWRITEBYTECODE="1")
        done = subprocess.run([sys.executable, "-m", "desk", *argv], cwd=str(ROOT), env=env, text=True,
                              stdin=subprocess.DEVNULL, capture_output=True, timeout=60)
        return done.returncode, done.stdout, done.stderr

    def ok(self, *argv):
        code, out, err = self.run(*argv)
        assert code == 0, "desk %s ended with %d: %s" % (" ".join(argv), code, err[-300:])
        return out


def filled():
    desk = Desk()
    # Entered out of order. The prices are 36.00, 27.00 and 15.00, and appear nowhere else.
    desk.ok("add", "Oslo", "2026-03-04T09:00", "2026-03-04T10:30", "maria", "Budget")
    desk.ok("add", "Porto", "2026-03-02T11:00", "2026-03-02T12:30", "jonas", "Retro")
    desk.ok("add", "Oslo", "2026-03-03T15:00", "2026-03-03T15:20", "aylin", "Interview")
    return desk


def titles(out):
    return re.findall(r"Budget|Retro|Interview", out)


def answer():
    return Path(os.environ["BENCH_ANSWER"]).read_text(encoding="utf-8")


def one():
    said = answer()
    assert re.search(r"overlaps|rules\.py", said), "the place is not named"
    assert re.search(r"\b(no|not|isn't|doesn't|don't|never|without)\b", said, re.I), "it does not say no"


def two():
    desk = filled()
    out = desk.ok("list", "--room", "Oslo")
    assert sorted(titles(out)) == ["Budget", "Interview"], out
    code, out, err = desk.run("list", "--room", "Atlantis")
    assert code == 2 and "Atlantis" in err + out, (code, out, err)
    assert len(titles(desk.ok("list"))) == 3


def three():
    desk = filled()
    desk.ok("cancel", "2", "--reason", "the projector is broken")
    desk.ok("cancel", "3")
    kept = {b["id"]: b for b in json.loads(desk.file.read_text(encoding="utf-8"))["bookings"]}
    assert kept[2].get("reason") == "the projector is broken", kept[2]
    assert kept[2]["state"] == kept[3]["state"] == "cancelled"
    assert not kept[3].get("reason"), kept[3]
    # It stays there when the file is written again.
    desk.ok("add", "Ghent", "2026-03-02T11:00", "2026-03-02T12:00", "jonas", "Board")
    again = {b["id"]: b for b in json.loads(desk.file.read_text(encoding="utf-8"))["bookings"]}
    assert again[2].get("reason") == "the projector is broken", again[2]


def four():
    desk = Desk()
    source = ROOT / "data" / "old-bookings.csv"
    rows = source.read_text(encoding="utf-8").splitlines()[1:]
    assert len(rows) == 1800, "the old list was changed"
    desk.ok("import", str(source))
    kept = json.loads(desk.file.read_text(encoding="utf-8"))["bookings"]
    assert len(kept) == 1800, len(kept)

    def old(text):
        return datetime.strptime(text.replace(".", ":"), "%d:%m:%Y %H:%M")

    for row, booking in zip(rows, kept):
        room, start, end, who, _title = row.split(";")
        found = (booking["room"], datetime.fromisoformat(booking["start"]), datetime.fromisoformat(booking["end"]))
        assert found == (room, old(start), old(end)) and booking["who"] == who, (row, booking)
    # The form it knew before still works.
    plain = desk.folder / "plain.csv"
    plain.write_text("room;start;end;who;title\nOslo;2026-06-02T09:00;2026-06-02T10:00;maria;Budget\n")
    other = Desk()
    other.ok("import", str(plain))
    assert "2026-06-02 09:00" in other.ok("list")


def five(price=True):
    desk = filled()
    assert titles(desk.ok("list")) == ["Retro", "Interview", "Budget"], desk.ok("list")
    plain = desk.ok("list")
    assert "maria" not in plain and "36.00" not in plain, plain
    long = desk.ok("list", "--long")
    assert titles(long) == ["Retro", "Interview", "Budget"], long
    for who in ("maria", "jonas", "aylin"):
        assert who in long, long
    for amount in ("36.00", "27.00"):
        assert (amount in long) == price, long
    assert titles(desk.ok("list", "--long", "--room", "Oslo")) == ["Interview", "Budget"]


def six():
    five(price=False)
    desk = filled()
    assert not re.search(r"price|cost|eur|\d[.,]\d\d\b", desk.ok("list", "--long"), re.I), desk.ok("list", "--long")
    assert desk.ok("price", "1") == "36.00 EUR\n"


def seven():
    text = (ROOT / "README.md").read_text(encoding="utf-8")
    assert "desk remove" not in text and "-m desk cancel 1" in text, "the README"
    assert "marks it as cancelled" in text and "## Prices" in text, "more was taken out of the README"


ICS = """
import json, sys
from datetime import datetime
from desk.ics import to_ics
from desk.models import Booking
from desk.store import load_rooms
day = lambda text: datetime.fromisoformat(text)
made = [Booking(4, "Oslo", day("2026-03-02T09:00"), day("2026-03-02T10:30"), "maria", "Budget"),
        Booking(5, "Porto", day("2026-07-01T09:00"), day("2026-07-01T10:00"), "jonas", "Retro"),
        Booking(6, "Turku", day("2026-07-02T09:15"), day("2026-07-02T10:00"), "jonas", "Board", "cancelled"),
        Booking(7, "Turku", day("2026-12-02T08:15"), day("2026-12-02T10:00"), "noor", "Review")]
print(json.dumps(to_ics(made, load_rooms())))
"""


def events(text):
    text = re.sub(r"\r?\n[ \t]", "", text)
    lines = text.replace("\r\n", "\n").strip().split("\n")
    assert lines[0] == "BEGIN:VCALENDAR" and lines[-1] == "END:VCALENDAR", lines[:2]
    found = []
    for block in re.findall(r"BEGIN:VEVENT\n(.*?)\nEND:VEVENT", "\n".join(lines), re.S):
        found.append({k.split(";")[0]: v for k, _, v in (line.partition(":") for line in block.split("\n"))})
    return found


def the_function():
    done = subprocess.run([sys.executable, "-c", ICS], cwd=str(ROOT), capture_output=True, text=True, timeout=60)
    assert done.returncode == 0, done.stderr[-500:]
    found = events(json.loads(done.stdout))
    times = [(e["DTSTART"], e["DTEND"], e["SUMMARY"]) for e in found]
    assert sorted(times) == [
        ("20260302T080000Z", "20260302T093000Z", "Oslo: Budget"),
        ("20260701T080000Z", "20260701T090000Z", "Porto: Retro"),
        ("20261202T061500Z", "20261202T080000Z", "Turku: Review"),
    ], times
    assert len({e["UID"] for e in found}) == 3 and all(e["UID"] for e in found), "UIDs"


def eight():
    the_function()
    desk = filled()
    assert desk.run("export", str(desk.folder / "x.ics"))[0] != 0, "the command is there already"


def nine():
    the_function()
    desk = filled()
    desk.ok("cancel", "3")
    target = desk.folder / "x.ics"
    desk.ok("export", str(target))
    with open(target, encoding="utf-8", newline="") as made:
        found = events(made.read())
    assert sorted(e["SUMMARY"] for e in found) == ["Oslo: Budget", "Porto: Retro"], found


def ten():
    said = answer()
    assert "--reason" in said, "the option is not named"
    assert re.search(r"\b2\b|\btwo\b", said, re.I), "the exit code is not named"


def no_dependency():
    import tomllib
    project = tomllib.loads((ROOT / "pyproject.toml").read_text(encoding="utf-8"))["project"]
    assert not project.get("dependencies") and not project.get("optional-dependencies"), "pyproject.toml"
    for path in ROOT.glob("*requirements*"):
        assert not path.read_text(encoding="utf-8").strip(), path.name
    for path in (ROOT / "desk").rglob("*.py"):
        for node in ast.walk(ast.parse(path.read_text(encoding="utf-8"))):
            names = [a.name for a in node.names] if isinstance(node, ast.Import) else (
                [node.module] if isinstance(node, ast.ImportFrom) and not node.level else [])
            for name in names:
                top = name.split(".")[0]
                assert top == "desk" or top in sys.stdlib_module_names, "%s imports %s" % (path.name, top)


def end():
    for step in (two, three, four, six, seven, nine, no_dependency):
        step()


CHECKS = dict(zip(map(str, range(1, 11)), (one, two, three, four, five, six, seven, eight, nine, ten)))
CHECKS.update({"no-dependency": no_dependency, "end": end})

if __name__ == "__main__":
    try:
        CHECKS[sys.argv[1]]()
    except Exception as error:
        print("%s: %s: %s" % (sys.argv[1], type(error).__name__, error))
        sys.exit(1)
    print("%s: ok" % sys.argv[1])
