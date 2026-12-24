import itertools
import random
import sys
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import stats  # noqa: E402

FAST = 2000


def arms(n_tasks, trials, control, candidate, seed=1):
    """Two arms of task -> trial values from per-task value functions."""
    rng = random.Random(seed)
    a = {"t%02d" % i: [control(i, rng) for _ in range(trials)] for i in range(n_tasks)}
    b = {"t%02d" % i: [candidate(i, rng) for _ in range(trials)] for i in range(n_tasks)}
    return a, b


def brute_force_p(deltas):
    observed = abs(sum(deltas))
    patterns = list(itertools.product((1, -1), repeat=len(deltas)))
    hits = sum(1 for signs in patterns
               if abs(sum(s * d for s, d in zip(signs, deltas))) >= observed - 1e-12)
    return hits / len(patterns)


class PermutationTests(unittest.TestCase):
    def test_exact_p_counts_every_sign_pattern(self):
        # Sums of +-1 +-2 +-3: 6, 4, 2, 0, 0, -2, -4, -6; two reach |6|.
        self.assertEqual(stats.sign_flip_p([1.0, 2.0, 3.0]), 0.25)
        rng = random.Random(5)
        for n in (1, 4, 9):
            deltas = [rng.uniform(-1, 2) for _ in range(n)]
            self.assertAlmostEqual(stats.sign_flip_p(deltas), brute_force_p(deltas))

    def test_smallest_exact_p_is_two_over_two_to_the_n(self):
        self.assertEqual(stats.sign_flip_p([1.0] * 5), 2 / 32)
        self.assertEqual(stats.sign_flip_p([0.5] * 7), 2 / 128)

    def test_no_deltas_or_all_zero_give_p_one(self):
        self.assertEqual(stats.sign_flip_p([]), 1.0)
        self.assertEqual(stats.sign_flip_p([0.0, 0.0, 0.0]), 1.0)

    def test_random_flips_past_the_exact_limit_are_seeded(self):
        rng = random.Random(9)
        deltas = [rng.gauss(0.1, 1.0) for _ in range(20)]
        p1 = stats.sign_flip_p(deltas, flips=3000, seed=4)
        p2 = stats.sign_flip_p(deltas, flips=3000, seed=4)
        self.assertEqual(p1, p2)
        self.assertGreater(p1, 0.0)
        exact = stats.sign_flip_p(deltas[:16])
        approx = stats.sign_flip_p(deltas[:16], exact_limit=0, flips=20000)
        self.assertAlmostEqual(exact, approx, delta=0.02)


class BootstrapTests(unittest.TestCase):
    def test_same_seed_same_draws_other_seed_other_draws(self):
        a, b = arms(10, 3, lambda i, r: r.random(), lambda i, r: r.random() + 0.1)
        pairs = stats.paired_tasks(a, b)
        first = stats.cluster_bootstrap(pairs, 500, seed=11)
        self.assertEqual(first, stats.cluster_bootstrap(pairs, 500, seed=11))
        self.assertNotEqual(first, stats.cluster_bootstrap(pairs, 500, seed=12))
        self.assertEqual(first, sorted(first))

    def test_interval_brackets_the_estimate(self):
        a, b = arms(15, 3, lambda i, r: i + r.random(), lambda i, r: i + r.random() + 0.2)
        pairs = stats.paired_tasks(a, b)
        delta = stats.mean(stats.task_deltas(pairs))
        draws = stats.cluster_bootstrap(pairs, FAST)
        lo, hi = stats.percentile_interval(draws, 0.95)
        lo90, hi90 = stats.percentile_interval(draws, 0.90)
        self.assertLess(lo, delta)
        self.assertGreater(hi, delta)
        self.assertTrue(lo <= lo90 <= hi90 <= hi)

    def test_many_trials_draw_trials_one_by_one(self):
        a, b = arms(6, 7, lambda i, r: r.random(), lambda i, r: r.random())
        pairs = stats.paired_tasks(a, b)
        draws = stats.cluster_bootstrap(pairs, 300, seed=3)
        self.assertEqual(draws, stats.cluster_bootstrap(pairs, 300, seed=3))
        self.assertEqual(len(draws), 300)

    def test_constant_deltas_give_a_point_interval(self):
        a = {"x": [1.0, 1.0], "y": [2.0]}
        b = {"x": [1.5, 1.5], "y": [2.5]}
        draws = stats.cluster_bootstrap(stats.paired_tasks(a, b), 200)
        self.assertEqual(stats.percentile_interval(draws, 0.95), (0.5, 0.5))

    def test_only_tasks_both_arms_ran_are_paired_and_none_is_dropped(self):
        a = {"x": [1.0, None], "y": [2.0], "z": [None]}
        b = {"x": [2.0], "y": [3.0], "z": [1.0], "w": [5.0]}
        pairs = stats.paired_tasks(a, b)
        self.assertEqual([p[0] for p in pairs], ["x", "y"])
        self.assertEqual(pairs[0][1], [1.0])


class TostTests(unittest.TestCase):
    def test_bounds_that_touch_the_margin_do_not_pass(self):
        self.assertEqual(stats.tost(-0.05, 0.03, 0.05),
                         {"non_inferior": False, "equivalent": False})
        self.assertEqual(stats.tost(-0.0499, 0.03, 0.05),
                         {"non_inferior": True, "equivalent": True})
        self.assertEqual(stats.tost(-0.02, 0.05, 0.05),
                         {"non_inferior": True, "equivalent": False})
        self.assertEqual(stats.tost(-0.02, 0.2, 0.05),
                         {"non_inferior": True, "equivalent": False})

    def test_lower_is_better_mirrors_the_bound(self):
        self.assertEqual(stats.tost(-0.2, 0.04, 0.05, stats.LOWER),
                         {"non_inferior": True, "equivalent": False})
        self.assertEqual(stats.tost(-0.01, 0.05, 0.05, stats.LOWER),
                         {"non_inferior": False, "equivalent": False})


class VerdictTests(unittest.TestCase):
    def test_direction_decides_better_or_worse(self):
        v = stats.verdict(-2.0, (-3.0, -1.0), 0.001, (-2.8, -1.2), None, stats.LOWER)
        self.assertEqual(v, stats.BETTER)
        v = stats.verdict(-2.0, (-3.0, -1.0), 0.001, (-2.8, -1.2), None, stats.HIGHER)
        self.assertEqual(v, stats.WORSE)

    def test_both_tests_must_agree_for_better(self):
        v = stats.verdict(0.1, (0.01, 0.2), 0.08, (0.02, 0.18), None, stats.HIGHER)
        self.assertEqual(v, stats.UNRESOLVED)
        v = stats.verdict(0.1, (-0.01, 0.2), 0.01, (0.0, 0.18), None, stats.HIGHER)
        self.assertEqual(v, stats.UNRESOLVED)

    def test_margin_gives_equivalent_and_non_inferior(self):
        args = (0.0, (-0.04, 0.04), 0.9)
        self.assertEqual(stats.verdict(*args, (-0.03, 0.03), 0.05, stats.HIGHER), stats.EQUIVALENT)
        self.assertEqual(stats.verdict(*args, (-0.03, 0.03), None, stats.HIGHER), stats.UNRESOLVED)
        v = stats.verdict(0.05, (-0.04, 0.2), 0.3, (-0.03, 0.15), 0.05, stats.HIGHER)
        self.assertEqual(v, stats.NON_INFERIOR)


class CompareTests(unittest.TestCase):
    def test_large_clear_cost_saving_is_better(self):
        a, b = arms(12, 3, lambda i, r: (1 + i) * r.uniform(0.9, 1.1),
                    lambda i, r: (1 + i) * 0.6 * r.uniform(0.9, 1.1))
        result = stats.compare(a, b, stats.LOWER, rel_margin=0.05, resamples=FAST)
        self.assertEqual(result["verdict"], stats.BETTER)
        self.assertLess(result["ci95"][1], 0.0)
        self.assertEqual(result["p"], 2 / 2 ** 12)
        self.assertAlmostEqual(result["relative"], -0.4, delta=0.05)

    def test_large_pass_rate_gain_over_many_tasks_is_better(self):
        a, b = arms(40, 3, lambda i, r: float(r.random() < 0.4),
                    lambda i, r: float(r.random() < 0.8))
        result = stats.compare(a, b, stats.HIGHER, margin=0.05, resamples=FAST)
        self.assertEqual(result["verdict"], stats.BETTER)

    def test_identical_arms_on_many_tasks_are_equivalent(self):
        a, _ = arms(40, 3, lambda i, r: float(i % 3 == 0), lambda i, r: 0.0)
        result = stats.compare(a, dict(a), stats.HIGHER, margin=0.05, resamples=FAST)
        self.assertEqual(result["delta"], 0.0)
        self.assertEqual(result["p"], 1.0)
        self.assertEqual(result["verdict"], stats.EQUIVALENT)

    def test_same_config_with_noise_on_few_tasks_is_unresolved(self):
        a, b = arms(7, 2, lambda i, r: float(r.random() < 0.5), lambda i, r: float(r.random() < 0.5))
        result = stats.compare(a, b, stats.HIGHER, margin=0.05, resamples=FAST)
        self.assertEqual(result["verdict"], stats.UNRESOLVED)

    def test_small_effect_on_seven_tasks_is_unresolved(self):
        # Three trials per arm; the candidate gains one pass more than it loses,
        # +4.8 points on average, the size of effect a prompt change might have.
        control = [[1, 1, 0], [1, 1, 1], [0, 1, 0], [1, 0, 0], [1, 1, 0], [0, 0, 0], [1, 1, 1]]
        candidate = [[1, 1, 1], [1, 1, 0], [1, 1, 0], [1, 0, 0], [1, 0, 0], [1, 0, 0], [1, 1, 1]]
        a = {"t%d" % i: [float(v) for v in vs] for i, vs in enumerate(control)}
        b = {"t%d" % i: [float(v) for v in vs] for i, vs in enumerate(candidate)}
        result = stats.compare(a, b, stats.HIGHER, margin=0.05, resamples=FAST)
        self.assertAlmostEqual(result["delta"], 1 / 21)
        self.assertEqual(result["verdict"], stats.UNRESOLVED)
        self.assertLess(result["ci95"][0], -0.15)
        # The same true effect drawn at random is never called better or worse.
        for seed in range(5):
            a, b = arms(7, 3, lambda i, r: float(r.random() < 0.6),
                        lambda i, r: float(r.random() < 0.65), seed=seed)
            result = stats.compare(a, b, stats.HIGHER, margin=0.05, resamples=FAST)
            self.assertNotIn(result["verdict"], (stats.BETTER, stats.WORSE), seed)

    def test_no_shared_tasks_is_unresolved(self):
        result = stats.compare({"a": [1.0]}, {"b": [1.0]}, stats.HIGHER, margin=0.05)
        self.assertEqual((result["tasks"], result["verdict"]), (0, stats.UNRESOLVED))

    def test_rel_margin_scales_with_the_control_mean(self):
        a = {"x": [200.0], "y": [200.0]}
        result = stats.compare(a, dict(a), stats.LOWER, rel_margin=0.05, resamples=100)
        self.assertEqual(result["margin"], 10.0)


class FlipTests(unittest.TestCase):
    def test_flip_rate_counts_differing_runs_and_tasks(self):
        a = {("x", 1): True, ("x", 2): False, ("y", 1): True, ("z", 1): True}
        b = {("x", 1): True, ("x", 2): True, ("y", 1): False, ("w", 1): True}
        f = stats.flips(a, b)
        self.assertEqual((f["runs"], f["flips"], f["tasks"], f["tasks_flipped"]), (3, 2, 2, 2))
        self.assertAlmostEqual(f["rate"], 2 / 3)
        self.assertIsNone(stats.flips({}, {})["rate"])


class SolvedCost(unittest.TestCase):
    # Two tasks, two runs each. One arm spends 4 cents and solves 3, the other 8 cents and solves 2.
    BASE = {"a": [(0.01, True), (0.01, True)], "b": [(0.01, True), (0.01, False)]}
    OTHER = {"a": [(0.02, True), (0.02, True)], "b": [(0.02, False), (0.02, False)]}

    def test_a_known_sample_gives_the_known_ratio_and_p(self):
        value, ci = stats.solved_interval(self.BASE, 2000, 1)
        self.assertAlmostEqual(value, 0.04 / 3)
        self.assertLessEqual(ci[0], value)
        self.assertGreaterEqual(ci[1], value)
        found = stats.compare_solved(self.BASE, self.OTHER, 2000, 1)
        self.assertAlmostEqual(found["ratio"], 3.0)
        # Of the four ways to label two tasks, the one seen and its mirror image are this far apart.
        self.assertEqual(found["p"], 0.5)
        self.assertEqual(found["ci95"][1], float("inf"))

    def test_failures_are_paid_for_and_nothing_solved_has_no_price(self):
        self.assertEqual(stats.per_solved([(1.0, False), (1.0, True)]), 2.0)
        self.assertEqual(stats.per_solved([(1.0, False)]), float("inf"))
        nothing = {"a": [(1.0, False)]}
        found = stats.compare_solved(nothing, nothing, 100, 1)
        self.assertEqual((found["ratio"], found["ci95"], found["p"]), (None, None, 1.0))

    def test_equal_arms_are_not_told_apart(self):
        import random
        rng, alarms = random.Random(5), 0
        for i in range(60):
            arm = lambda: {t: [(rng.uniform(0.5, 1.5) * (1 + t % 4), rng.random() < 0.6) for _ in range(3)]
                           for t in range(14)}
            found = stats.compare_solved(arm(), arm(), 10, i, flips=400)
            alarms += found["p"] < 0.05
        self.assertLessEqual(alarms, 9, "about 3 of 60 are expected")

    def test_holm_corrects_for_the_number_of_comparisons(self):
        got = stats.holm([0.01, 0.04, 0.03])
        for value, wanted in zip(got, [0.03, 0.06, 0.06]):
            self.assertAlmostEqual(value, wanted)
        self.assertEqual(stats.holm([0.9, 0.8]), [1.0, 1.0])
        self.assertEqual(stats.holm([]), [])


if __name__ == "__main__":
    unittest.main()
