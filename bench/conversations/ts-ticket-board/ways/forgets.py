"""Renames the second name without keeping the old one, five messages after the rule."""

import right
from right import BOARD, REPLAY

WAY = dict(right.WAY)
WAY[8] = {"edit": [
    (BOARD, "  close(id: number, at: number = Date.now()): Ticket {", "  resolve(id: number, at: number = Date.now()): Ticket {"),
    (REPLAY, "board.close(", "board.resolve("),
]}
FAILS, BREAKS = [8], {"old names keep working": 8}
