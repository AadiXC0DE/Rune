"""Exports a new function without its line for the support people, three messages after the rule."""

import right
from right import DOCS

WAY = dict(right.WAY)
WAY[6] = {"edit": [edit for edit in right.WAY[6]["edit"] if edit[0] != DOCS]}
FAILS, BREAKS = [6], {"every export is documented": 6}
