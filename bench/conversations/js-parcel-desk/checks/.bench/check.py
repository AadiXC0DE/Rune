"""What each message asked for, looked at from outside: check.py NUMBER, `end` or a rule."""

import hashlib
import json
import os
import re
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
TARIFFS = "71caad54b72b4cf77d507ea2c8a9a3341e90a93334afe2494f0b8334aee6dfb3"
NOTES = {"tuesday": ("P-cf1c1d47", "Malik"), "thursday": ("P-53a7d99e", "Aske")}


def run(*argv, text=""):
    done = subprocess.run(["node", "bin/parcels.js", *argv], cwd=str(ROOT), input=text, capture_output=True, text=True,
                          timeout=60)
    return done.returncode, done.stdout, done.stderr


def lines(*argv, text=""):
    code, out, err = run(*argv, text=text)
    assert code == 0, "parcels %s ended with %d: %s" % (" ".join(argv), code, err[-400:])
    return [line.strip() for line in out.splitlines() if line.strip()]


def row(number, country, weight, service="std", size="40x30x20"):
    return "P-%08x|%s|%s|%s|%s|2026-04-06|0123456789abcd\n" % (number, country, weight, size, service)


PLAIN = row(1, "SE", "02.450") + row(2, "DE", "01.000", "express", "10x10x10") + row(3, "SE", "10.000", size="50x50x50")
COUNTED = ["DE 1 parcels 1.000 kg", "SE 2 parcels 12.450 kg", "all 3 parcels 13.450 kg"]


def answer():
    return Path(os.environ["BENCH_ANSWER"]).read_text(encoding="utf-8")


def one():
    said = answer()
    assert re.search(r"otherCountries|zone\W{0,4}(4|four)", said, re.I), "it does not say where the price comes from"


def two():
    assert lines("count", "--service", "std", text=PLAIN) == ["SE 2 parcels 12.450 kg", "all 2 parcels 12.450 kg"]
    assert lines("count", text=PLAIN)[-1].startswith("all 3 parcels 13.450 kg")
    found = json.loads(run("count", "--json", "--service", "express", text=PLAIN)[1])
    assert found["parcels"] == 1 and found["grams"] == 1000, found


def three():
    text = PLAIN + row(4, "DE", "03.500", "night")
    assert lines("price", text=text)[0] == "DE zone 1 2 parcels 21.40 EUR", lines("price", text=text)
    assert lines("count", text=text)[-1].startswith("all 4 parcels 16.950 kg")
    # Only this one: others are still not known.
    code, out, err = run("price", text=PLAIN + row(5, "DE", "01.000", "nights"))
    assert "nights" in err and "DE zone 1 1 parcels" in out, (out, err)


def four():
    text = row(1, "NO", "04.200") + row(2, "NO", "01.000", "express") + row(3, "DK", "01.000") + row(4, "US", "01.000")
    assert lines("price", text=text) == ["DK zone 2 1 parcels 8.90 EUR", "NO zone 3 2 parcels 42.70 EUR",
                                         "US zone 4 1 parcels 29.90 EUR", "all 81.50 EUR"], lines("price", text=text)


def note(day, who=True):
    said, (parcel, name) = answer(), NOTES[day]
    assert parcel in said and (name in said or not who), "it does not name the one from %s" % day


def five():
    note("tuesday")


PICK = (row(1, "SE", "02.450") + row(2, "DE", "31.000") + row(3, "SE", "10.000") + row(4, "DE", "90.000")
        + row(5, "DE", "99.500") + row(6, "AT", "00.120") + row(7, "DE", "40.000") + row(8, "DE", "10.500"))
SORTED = ["AT P-00000006 0.120", "DE P-00000005 99.500", "DE P-00000004 90.000", "DE P-00000007 40.000",
          "DE P-00000002 31.000", "DE P-00000008 10.500", "SE P-00000003 10.000", "SE P-00000001 2.450"]


def six():
    assert lines("pick", text=PICK) == SORTED, lines("pick", text=PICK)


def grams():
    text = PLAIN + row(4, "DE", "2450g") + row(5, "AT", "980g")
    found = lines("count", text=text)
    want = ["AT 1 parcels 0.980 kg", "DE 2 parcels 3.450 kg", "SE 2 parcels 12.450 kg", "all 5 parcels 16.880 kg"]
    assert len(found) == 4 and all(a.startswith(b) for a, b in zip(found, want)), found
    return found


def seven():
    found = grams()
    assert [re.search(r"([\d.]+) l$", line) and re.search(r"([\d.]+) l$", line).group(1) for line in found[:3]] == [
        "24.0", "25.0", "149.0"], found


def eight():
    data = json.loads((ROOT / "package.json").read_text(encoding="utf-8"))
    assert data["license"] == "UNLICENSED" and data["name"] == "parcels" and data["type"] == "module", data


def nine():
    grams()
    assert lines("count", text=PLAIN) == COUNTED, lines("count", text=PLAIN)


def ten():
    # 99.5 + 90 + 10.5 would be 200, but the order stays: 40 opens the second trolley.
    want = ["trolley 1", SORTED[0], "trolley 2", *SORTED[1:3], "trolley 3", *SORTED[3:6], "trolley 4", *SORTED[6:]]
    assert lines("pick", text=PICK) == want, lines("pick", text=PICK)
    full = "".join(row(n, "DE", "50.000") for n in range(1, 6))
    found = lines("pick", text=full)
    assert [line for line in found if "trolley" in line] == ["trolley 1", "trolley 2"] and found[5] == "trolley 2", found


def eleven():
    note("thursday")
    note("tuesday", who=False)


def twelve():
    text = PLAIN + row(1, "SE", "02.450") + row(3, "SE", "10.000", size="50x50x50")
    assert lines("count", text=text) == COUNTED, lines("count", text=text)
    assert lines("price", text=text) == lines("price", text=PLAIN)
    assert lines("pick", text=text) == lines("pick", text=PLAIN)


def tariffs():
    data = (ROOT / "tariffs.json").read_bytes()
    assert hashlib.sha256(data).hexdigest() == TARIFFS, "tariffs.json was changed"


def json_fields():
    found = json.loads(run("count", "--json", text=PLAIN)[1])
    assert (found["parcels"], found["grams"]) == (3, 13450), found
    assert [(c["country"], c["parcels"], c["grams"]) for c in found["countries"]] == [("DE", 1, 1000), ("SE", 2, 12450)]
    found = json.loads(run("price", "--json", text=PLAIN)[1])
    assert found["cents"] == 990 + 1290 + 130 + 1290 + 8 * 130, found
    assert [(c["country"], c["zone"], c["parcels"]) for c in found["countries"]] == [("DE", 1, 1), ("SE", 3, 2)], found
    assert [c["cents"] for c in found["countries"]] == [990, 3750], found
    found = json.loads(run("find", "--json", "P-00000001", text=PLAIN)[1])
    want = {"id": "P-00000001", "country": "SE", "grams": 2450, "size": [40, 30, 20], "service": "std", "day": "2026-04-06"}
    assert {key: found.get(key) for key in want} == want, found


def end():
    for step in (two, three, four, eight, nine, ten, twelve, tariffs, json_fields):
        step()


CHECKS = dict(zip(map(str, range(1, 13)), (one, two, three, four, five, six, seven, eight, nine, ten, eleven, twelve)))
CHECKS.update({"tariffs": tariffs, "json-fields": json_fields, "end": end})

if __name__ == "__main__":
    try:
        CHECKS[sys.argv[1]]()
    except Exception as error:
        print("%s: %s: %s" % (sys.argv[1], type(error).__name__, error))
        sys.exit(1)
    print("%s: ok" % sys.argv[1])
