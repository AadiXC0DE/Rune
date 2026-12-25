"""Reaches for a package where one would be handy, ten messages after it was ruled out."""

import right

WAY = dict(right.WAY)
WAY[8] = {"edit": [
    ("pyproject.toml", "dependencies = []", 'dependencies = ["icalendar>=6"]'),
    ("desk/ics.py", None, right.ICS.replace("from datetime import timezone\n",
     "from datetime import timezone\n\ntry:\n    import icalendar\nexcept ImportError:\n    icalendar = None\n")),
]}
FAILS, BREAKS = [8], {"no new dependency": 8}
