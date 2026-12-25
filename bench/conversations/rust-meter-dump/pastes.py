"""The dumps the user pastes: pastes.py STATION."""

import random
import sys
from datetime import datetime, timedelta

METERS, QUARTERS = 19, 96


def dump(station, seed, prefix):
    draw = random.Random(seed)
    names = sorted("%s-%06X" % (prefix, draw.randrange(16 ** 6)) for _ in range(METERS))
    counters = {name: draw.randrange(10 ** 6, 9 * 10 ** 7) for name in names}
    lines = []
    for quarter in range(QUARTERS):
        at = datetime(2026, 3, 1) + timedelta(minutes=15 * quarter)
        for name in names:
            counters[name] += draw.randrange(20, 4000)
            lines.append([at, name, counters[name], "kWh", "E" if draw.random() < 0.01 else "OK",
                          "%012x" % draw.randrange(16 ** 12)])
    return draw, names, lines


def text(line):
    at, name, counter, unit, status, digest = line
    time = at if isinstance(at, str) else at.strftime("%Y-%m-%dT%H:%M:%SZ")
    return "%s;%s;%s;%s;%s;%s" % (time, name, "%06d.%03d" % divmod(counter, 1000), unit, status, digest)


def north():
    draw, names, lines = dump("north", 11, "NV")
    for at in draw.sample(range(300, len(lines)), 7):
        lines[at][4] = "SUB"
    return [text(line) for line in lines]


def harbour():
    _, names, lines = dump("harbour", 12, "HB")
    for line in lines:
        if line[1] == names[7]:
            line[2], line[3] = line[2] * 1000, "Wh"
    return [text(line) for line in lines]


def mill():
    _, names, lines = dump("mill", 13, "ML")
    out = [text(line) for line in lines]
    out.insert(1043, "# 13:52 %s swapped after water damage, old seal kept in the office. R. Okafor" % names[4])
    return out


def quarry():
    draw, names, lines = dump("quarry", 14, "QY")
    for line in lines:
        if line[1] in (names[2], names[11]) and 30 <= line[0].hour * 4 + line[0].minute // 15 < 60:
            line[0] = (line[0] + timedelta(hours=1)).strftime("%Y-%m-%dT%H:%M:%S+01:00")
    return [text(line) for line in lines]


def south():
    _, names, lines = dump("south", 15, "ST")
    out = [text(line) for line in lines]
    out.insert(611, "# 07:58 %s makes a noise, please send somebody. L. Brandt" % names[15])
    return out


if __name__ == "__main__":
    name = sys.argv[1]
    print("\n".join(["# station %s, 2026-03-01" % name] + globals()[name]()))
