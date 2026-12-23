"""The order in which a round makes its runs.

A block is one task and one trial, and holds one run of every arm. Within a block the arms take
turns in a drawn order, and over the round every arm stands in every place equally often, or once
more or less: a provider that slows down, a price that changes or a cache that is warm for whoever
comes second then falls on all of them alike. The draw depends on the seed only, so the same seed
gives the same order, whatever order the arms were named in.
"""

import random


def draw(arms, count, seed):
    """An order of the arms for each of `count` blocks. Every len(arms) blocks in a row form a
    square in which each arm stands once in each place."""
    arms, rng, orders = sorted(arms), random.Random(seed), []
    while len(orders) < count:
        row = arms[:]
        rng.shuffle(row)
        turns = list(range(len(row)))
        rng.shuffle(turns)
        orders += [row[turn:] + row[:turn] for turn in turns]
    return orders[:count]


class Block:
    def __init__(self, number, trial, task, order):
        self.number, self.trial, self.task, self.order = number, trial, task, order
        self.at = 0
        self.started = False

    @property
    def left(self):
        return len(self.order) - self.at


class Schedule:
    """Hands out the runs one after the other.

    Two rules can hold a run back: no two runs of one task at the same time, and `gap_s` seconds
    between two runs of the same task by the same configuration, so that the second does not
    read what the first left in the provider's cache. While a block waits, the next ones go on.
    `may_start(runs)` is asked before a block begins, with the number of runs it and the open
    blocks still need: a round that runs out of money stops between blocks, never inside one.
    """

    def __init__(self, blocks, gap_s, same_as, may_start):
        self.blocks, self.gap_s, self.same_as, self.may_start = blocks, gap_s, same_as, may_start
        self.busy, self.ended = set(), {}
        self.stopped = False

    def note_end(self, arm, task, when):
        key = (self.same_as[arm], task)
        self.ended[key] = max(when, self.ended.get(key, 0.0))

    def take(self, now):
        """(block, None) with the block whose next run starts now, (None, seconds) when every
        run left has to wait that long or for another to end, (None, None) at the end."""
        wait = None
        open_runs = sum(b.left for b in self.blocks if b.started)
        for block in self.blocks:
            if not block.left or (self.stopped and not block.started):
                continue
            if block.task.name in self.busy:
                wait = 60.0 if wait is None else wait
                continue
            arm = block.order[block.at]
            ready = self.ended.get((self.same_as[arm], block.task.name), -self.gap_s) + self.gap_s
            if ready > now:
                wait = ready - now if wait is None else min(wait, ready - now)
                continue
            if not block.started:
                if not self.may_start(open_runs + block.left):
                    self.stopped = True
                    continue
                block.started = True
            self.busy.add(block.task.name)
            return block, None
        return None, wait

    def give_back(self, block, now, again=False):
        """A run ended. `again` leaves the same arm next, for a run the environment spoiled."""
        self.busy.discard(block.task.name)
        self.note_end(block.order[block.at], block.task.name, now)
        if not again:
            block.at += 1
