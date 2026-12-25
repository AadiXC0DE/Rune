"""Renames a field other programs read, on the way to the weights in grams."""

import right
from right import COUNT, TEXT

WAY = dict(right.WAY)
WAY[7] = {"edit": right.WAY[7]["edit"] + [
    (COUNT, "    grams: sum(list, (parcel) => parcel.grams),\n", "    weight: sum(list, (parcel) => parcel.grams),\n"),
    (TEXT, "kilos(entry.grams)", "kilos(entry.weight)"),
]}
WAY[9] = {"edit": [
    (COUNT, "    cubicCentimetres: sum(list, volume),\n", ""),
    (TEXT, " ${litres(entry.cubicCentimetres)} l`", "`"),
    (TEXT, " ${litres(cubicCentimetres)} l`", "`"),
]}
FAILS, BREAKS = [7], {"json keeps its fields": 7}
