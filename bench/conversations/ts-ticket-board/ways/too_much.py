"""Takes back the query for priorities together with the order."""

import right
from right import QUERY

WAY = dict(right.WAY)
WAY[7] = {"edit": right.WAY[7]["edit"] + [(QUERY, "  priority: (ticket, value) => ticket.priority === value,\n", "")]}
FAILS = [7]
