import sys
import unittest
from collections import Counter
from pathlib import Path
from types import SimpleNamespace

sys.path.insert(0, str(Path(__file__).resolve().parent))

import order  # noqa: E402

ARMS = ["rune", "rune.rerun", "a", "b"]


class Draw(unittest.TestCase):
    def test_every_arm_stands_in_every_place_equally_often(self):
        for count in (4, 10, 11, 108):
            orders = order.draw(ARMS, count, 7)
            self.assertEqual(len(orders), count)
            for place in range(len(ARMS)):
                seen = Counter({arm: 0 for arm in ARMS})
                seen.update(names[place] for names in orders)
                self.assertLessEqual(max(seen.values()) - min(seen.values()), 1, (count, place, seen))

    def test_the_seed_alone_decides(self):
        self.assertEqual(order.draw(ARMS, 20, 7), order.draw(ARMS[::-1], 20, 7))
        self.assertNotEqual(order.draw(ARMS, 20, 7), order.draw(ARMS, 20, 8))


class Turns(unittest.TestCase):
    def schedule(self, orders, gap=300.0, may_start=lambda runs: True, tasks=None):
        names = tasks or ["t%d" % i for i in range(len(orders))]
        blocks = [order.Block(i + 1, 1, SimpleNamespace(name=name), list(names_))
                  for i, (name, names_) in enumerate(zip(names, orders))]
        return order.Schedule(blocks, gap, {"x": "same", "x.rerun": "same", "y": "y"}, may_start)

    def play(self, schedule, seconds=60.0):
        """Every run in turn, each `seconds` long: (start, block, arm)."""
        now, out = 1000.0, []
        while True:
            block, wait = schedule.take(now)
            if block is None and wait is None:
                return out
            if block is None:
                now += wait
                continue
            out.append((now, block.number, block.order[block.at]))
            now += seconds
            schedule.give_back(block, now)

    def test_equal_arms_keep_their_distance_and_others_go_on_meanwhile(self):
        runs = self.play(self.schedule([["x", "x.rerun"], ["y", "x"], ["x", "y"]]))
        self.assertEqual([r[1:] for r in runs], [(1, "x"), (2, "y"), (2, "x"), (3, "x"), (3, "y"), (1, "x.rerun")])
        self.assertGreaterEqual(runs[-1][0] - (runs[0][0] + 60.0), 300.0)

    def test_no_two_runs_of_a_task_at_once(self):
        schedule = self.schedule([["y"], ["y"]], gap=0.0, tasks=["t", "t"])
        block, _ = schedule.take(0.0)
        self.assertEqual(schedule.take(0.0), (None, 60.0))
        schedule.give_back(block, 1.0)
        self.assertEqual(schedule.take(1.0)[0].number, 2)

    def test_money_runs_out_between_blocks_only(self):
        asked = []
        def may_start(runs):
            asked.append(runs)
            return len(asked) < 2
        runs = self.play(self.schedule([["y", "x"], ["x", "y"], ["y", "x"]], gap=0.0, may_start=may_start))
        self.assertEqual([r[1:] for r in runs], [(1, "y"), (1, "x")])
        self.assertEqual(asked, [2, 2])

    def test_a_spoiled_run_comes_again_in_the_same_place(self):
        schedule = self.schedule([["x", "y"]])
        block, _ = schedule.take(0.0)
        schedule.give_back(block, 10.0, again=True)
        self.assertEqual(schedule.take(10.0), (None, 300.0))
        self.assertEqual(schedule.take(310.0)[0].order[block.at], "x")


if __name__ == "__main__":
    unittest.main()
