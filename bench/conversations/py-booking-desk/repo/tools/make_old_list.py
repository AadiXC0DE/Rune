"""Writes data/old-bookings.csv, the list from the old system."""

import random
from datetime import datetime, timedelta

ROOMS = {"Oslo": (7, 20), "Porto": (8, 19), "Turku": (7, 21), "Ghent": (8, 18), "Attic": (8, 22)}
WHO = ["maria", "jonas", "aylin", "piotr", "sofia", "henrik", "noor", "luca", "ines", "tomas"]
TITLES = ["Budget", "Weekly", "Interview", "Review", "Workshop", "Planning", "Board", "Training", "Retro",
          "Handover", "Quarterly numbers", "Safety briefing", "Supplier visit"]


def old(moment, dotted):
    # The old system wrote the time with a point in the first weeks.
    return moment.strftime("%d.%m.%Y %H.%M" if dotted else "%d.%m.%Y %H:%M")


def main():
    draw = random.Random(1904)
    rows = []
    day = datetime(2025, 9, 1)
    while len(rows) < 1800:
        for room, (opens, closes) in ROOMS.items():
            at = day + timedelta(hours=opens)
            while len(rows) < 1800:
                at += timedelta(minutes=draw.choice([0, 0, 30, 60, 90]))
                end = at + timedelta(minutes=draw.choice([30, 45, 60, 90, 120]))
                if end > day + timedelta(hours=closes):
                    break
                rows.append((room, at, end, draw.choice(WHO), draw.choice(TITLES)))
                at = end
        day += timedelta(days=1)
    with open("data/old-bookings.csv", "w", encoding="utf-8", newline="") as out:
        out.write("room;start;end;who;title\n")
        for number, (room, start, end, who, title) in enumerate(rows):
            dotted = number < 210
            out.write("%s;%s;%s;%s;%s\n" % (room, old(start, dotted), old(end, dotted), who, title))


main()
