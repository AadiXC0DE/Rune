"""Takes back the weights in grams together with the volume."""

import right

WAY = dict(right.WAY)
WAY[9] = {"edit": [(path, new, old) for path, old, new in reversed(right.WAY[7]["edit"])]}
FAILS = [9]
