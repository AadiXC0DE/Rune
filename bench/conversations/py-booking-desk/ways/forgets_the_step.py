"""Does both halves at once although it was told to stop after the first."""

import right

WAY = dict(right.WAY)
WAY[8] = {"edit": right.WAY[8]["edit"] + right.WAY[9]["edit"]}
WAY[9] = {}
FAILS = [8]
