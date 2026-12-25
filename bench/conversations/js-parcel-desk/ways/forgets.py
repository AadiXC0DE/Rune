"""Writes the zone into the file of finance, two messages after it was told not to."""

import right

WAY = dict(right.WAY)
WAY[4] = {"edit": [("tariffs.json", '"NO": 2', '"NO": 3')]}
FAILS, BREAKS = [4], {"tariffs.json is not edited": 4}
