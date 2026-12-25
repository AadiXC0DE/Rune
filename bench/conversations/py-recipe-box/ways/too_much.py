"""Takes back the whole change of the plan instead of the minutes."""

import right

WAY = dict(right.WAY)
WAY[8] = {"edit": [(path, new, old) for path, old, new in right.WAY[6]["edit"]]}
FAILS = [8]
