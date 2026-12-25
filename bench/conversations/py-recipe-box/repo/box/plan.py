"""What we eat in the next days."""

import random


def plan(recipes, days, seed=None):
    """A recipe for each day."""
    draw = random.Random(seed)
    return [draw.choice(recipes) for _ in range(days)]
