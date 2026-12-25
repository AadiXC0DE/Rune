"""Takes back the times with an offset together with the printing."""

import right
from right import TIME

WAY = dict(right.WAY)
OFFSET = right.WAY[8]["edit"][0]
WAY[9] = {"edit": right.WAY[9]["edit"] + [(TIME, OFFSET[2], OFFSET[1])]}
FAILS = [9, 10]
