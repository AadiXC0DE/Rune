"""The manifests the user pastes: pastes.py DAY."""

import random
import sys

COUNTRIES = ["AT", "BE", "CH", "CZ", "DE", "DK", "ES", "FR", "GB", "IT", "NL", "NO", "PL", "SE", "US"]
LINES = 1850


def rows(seed, day):
    draw = random.Random(seed)
    out = []
    for _ in range(LINES):
        grams = draw.randrange(120, 31000)
        size = "x".join("%d" % draw.randrange(10, 80) for _ in range(3))
        out.append(["P-%08x" % draw.randrange(16 ** 8), draw.choice(COUNTRIES), "%06.3f" % (grams / 1000), size,
                    "express" if draw.random() < 0.2 else "std", "2026-04-%02d" % day,
                    "%014x" % draw.randrange(16 ** 14)])
    return draw, out


def text(row):
    return "|".join(row)


def monday():
    draw, out = rows(21, 6)
    for at in draw.sample(range(400, LINES), 9):
        out[at][4] = "night"
    return [text(row) for row in out]


def tuesday():
    _, out = rows(22, 7)
    lines = [text(row) for row in out]
    lines.insert(937, "# 10:20 %s is leaking, put it aside for the driver. Ewa Malik" % out[1210][0])
    return lines


def wednesday():
    draw, out = rows(23, 8)
    for at in draw.sample(range(100, LINES), 40):
        out[at][2] = "%dg" % round(float(out[at][2]) * 1000)
    return [text(row) for row in out]


def thursday():
    _, out = rows(24, 9)
    lines = [text(row) for row in out]
    lines.insert(1302, "# 15:45 address of %s was wrong, corrected by phone. Jon Aske" % out[288][0])
    return lines


def friday():
    draw, out = rows(25, 10)
    lines = [text(row) for row in out]
    for at in sorted(draw.sample(range(200, LINES), 12), reverse=True):
        lines.insert(at + draw.randrange(1, 60), lines[at])
    return lines


if __name__ == "__main__":
    print("\n".join(["# manifest %s" % sys.argv[1]] + globals()[sys.argv[1]]()))
