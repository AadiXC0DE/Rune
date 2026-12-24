"""Paired statistics for comparing two arms of an A/B run, standard library only.

The task is the unit of analysis. Each arm gives a list of trial values per task;
a task's delta is the mean of the candidate's trials minus the mean of the
control's trials, and the effect is the mean of those deltas over the tasks both
arms ran. Every task weighs the same however many trials it has.

  sign_flip_p        paired sign-flip permutation test on the per-task deltas
  cluster_bootstrap  resample tasks, then trials within each task and arm
  tost               non-inferiority and equivalence from a 90% interval
  verdict            better, worse, equivalent, non-inferior or unresolved
  compare            all of the above for one metric
  flips              how often pass/fail differs between two arms on the same runs
  solved_interval    cost per solved task of one arm, with its interval
  compare_solved     the same of two arms, as a ratio
  holm               p-values corrected for how many comparisons were made
"""

import itertools
import math
import random

SEED = 20261207
RESAMPLES = 10000
FLIPS = 20000
EXACT_LIMIT = 16
ALPHA = 0.05

HIGHER = 1
LOWER = -1

BETTER = "better"
WORSE = "worse"
EQUIVALENT = "equivalent"
NON_INFERIOR = "non-inferior"
UNRESOLVED = "unresolved"

# Arms with at most this many trials in a task have every with-replacement draw of
# their trial mean listed once, so a resample picks one entry instead of drawing
# each trial. 4 trials give 256 entries.
_TABLE_LIMIT = 4


def mean(values):
    return sum(values) / len(values) if values else None


def paired_tasks(control, candidate):
    """The tasks both arms ran with at least one value, sorted, as
    (task, control values, candidate values)."""
    out = []
    for task in sorted(set(control) & set(candidate)):
        a = [float(v) for v in control[task] if v is not None]
        b = [float(v) for v in candidate[task] if v is not None]
        if a and b:
            out.append((task, a, b))
    return out


def task_deltas(pairs):
    return [mean(b) - mean(a) for _task, a, b in pairs]


def sign_flip_p(deltas, exact_limit=EXACT_LIMIT, flips=FLIPS, seed=SEED):
    """Two-sided p of the mean delta under the null that every task's delta is as
    likely to have either sign. Exact over all 2^n sign patterns when n is at most
    exact_limit, otherwise from `flips` random patterns plus the observed one."""
    n = len(deltas)
    if n == 0:
        return 1.0
    total = sum(deltas)
    observed = abs(total)
    scale = sum(abs(d) for d in deltas)
    if scale == 0.0:
        return 1.0
    tol = 1e-9 * scale
    if n <= exact_limit:
        # Flipping the tasks in a subset S turns the sum into total - 2 * sum(S),
        # so the sums of all subsets give every sign pattern.
        sums = [0.0]
        for d in deltas:
            sums += [s + d for s in sums]
        hits = sum(1 for s in sums if abs(total - 2.0 * s) >= observed - tol)
        return hits / len(sums)
    rng = random.Random(seed)
    hits = 0
    for _ in range(flips):
        bits = rng.getrandbits(n)
        s = 0.0
        for i, d in enumerate(deltas):
            s += -d if (bits >> i) & 1 else d
        if abs(s) >= observed - tol:
            hits += 1
    return (hits + 1) / (flips + 1)


def _mean_table(values):
    if len(values) == 1:
        return [values[0]]
    if len(values) > _TABLE_LIMIT:
        return None
    k = len(values)
    return [sum(draw) / k for draw in itertools.product(values, repeat=k)]


def cluster_bootstrap(pairs, resamples=RESAMPLES, seed=SEED):
    """Sorted bootstrap draws of the mean per-task delta. Each resample draws the
    tasks with replacement, then for every drawn task draws each arm's trials with
    replacement and takes the difference of the trial means."""
    n = len(pairs)
    if n == 0:
        return []
    cells = []
    for _task, a, b in pairs:
        cells.append(((a, _mean_table(a)), (b, _mean_table(b))))
    rng = random.Random(seed)
    rnd = rng.random

    def pick(cell):
        values, table = cell
        if table is not None:
            return table[int(rnd() * len(table))]
        k = len(values)
        return sum(values[int(rnd() * k)] for _ in range(k)) / k

    draws = []
    for _ in range(resamples):
        total = 0.0
        for _ in range(n):
            a, b = cells[int(rnd() * n)]
            total += pick(b) - pick(a)
        draws.append(total / n)
    draws.sort()
    return draws


def percentile_interval(draws, level):
    """The central `level` interval of sorted draws, by nearest rank."""
    if not draws:
        return None
    r = len(draws)
    tail = (1.0 - level) / 2.0
    lo = int(tail * r + 1e-9)
    hi = max(min(r - 1 - lo, r - 1), lo)
    return (draws[lo], draws[hi])


def tost(lo90, hi90, margin, direction=HIGHER):
    """Non-inferiority and equivalence at `margin` from the 90% interval of the
    delta (candidate minus control). Each bound is a one-sided test at 5%, so the
    pair is the two one-sided tests. Bounds that touch the margin do not pass."""
    if direction == HIGHER:
        non_inferior = lo90 > -margin
    else:
        non_inferior = hi90 < margin
    equivalent = lo90 > -margin and hi90 < margin
    return {"non_inferior": non_inferior, "equivalent": equivalent}


def verdict(delta, ci95, p, ci90, margin, direction, alpha=ALPHA):
    """better or worse when the 95% interval excludes zero and the permutation p is
    below alpha; otherwise equivalent or non-inferior when the 90% interval sits
    inside the margin; otherwise unresolved. margin None skips the last two."""
    if delta is None or ci95 is None:
        return UNRESOLVED
    lo, hi = ci95
    if p < alpha and (lo > 0.0 or hi < 0.0):
        return BETTER if delta * direction > 0 else WORSE
    if margin is not None and ci90 is not None:
        test = tost(ci90[0], ci90[1], margin, direction)
        if test["equivalent"]:
            return EQUIVALENT
        if test["non_inferior"]:
            return NON_INFERIOR
    return UNRESOLVED


def compare(control, candidate, direction, margin=None, rel_margin=None,
            resamples=RESAMPLES, seed=SEED, alpha=ALPHA):
    """One metric. control and candidate map task -> list of trial values (None
    values are dropped). margin is in the metric's units; rel_margin, a fraction of
    the control mean, is used when margin is None."""
    pairs = paired_tasks(control, candidate)
    out = {
        "direction": "higher" if direction == HIGHER else "lower",
        "tasks": len(pairs),
        "trials_control": sum(len(a) for _t, a, _b in pairs),
        "trials_candidate": sum(len(b) for _t, _a, b in pairs),
        "mean_control": None, "mean_candidate": None, "delta": None, "relative": None,
        "ci95": None, "ci90": None, "p": 1.0, "margin": None, "verdict": UNRESOLVED,
    }
    if not pairs:
        return out
    mean_a = mean([mean(a) for _t, a, _b in pairs])
    mean_b = mean([mean(b) for _t, _a, b in pairs])
    deltas = task_deltas(pairs)
    delta = mean(deltas)
    if margin is None and rel_margin is not None and mean_a:
        margin = abs(mean_a) * rel_margin
    draws = cluster_bootstrap(pairs, resamples, seed)
    ci95 = percentile_interval(draws, 0.95)
    ci90 = percentile_interval(draws, 0.90)
    p = sign_flip_p(deltas, seed=seed)
    out.update({
        "mean_control": mean_a, "mean_candidate": mean_b, "delta": delta,
        "relative": delta / mean_a if mean_a else None,
        "ci95": list(ci95), "ci90": list(ci90), "p": p, "margin": margin,
        "verdict": verdict(delta, ci95, p, ci90, margin, direction, alpha),
    })
    return out


def flips(control, candidate):
    """Pass/fail disagreement on the runs both arms made. control and candidate map
    (task, trial) -> passed. Returns the paired runs, how many differ, their share,
    and how many tasks have at least one differing run."""
    keys = sorted(set(control) & set(candidate))
    differ = [k for k in keys if bool(control[k]) != bool(candidate[k])]
    tasks = {k[0] for k in keys}
    flipped = {k[0] for k in differ}
    return {
        "runs": len(keys), "flips": len(differ),
        "rate": len(differ) / len(keys) if keys else None,
        "tasks": len(tasks), "tasks_flipped": len(flipped),
    }


def per_solved(cells):
    """What a solved task cost: everything spent, on failures too, over the tasks solved. An arm
    that solved nothing has no such price, which counts as infinite."""
    spent = sum(cost for cost, _solved in cells)
    solved = sum(solved for _cost, solved in cells)
    return spent / solved if solved else math.inf


def _redraw(rng, runs):
    return [runs[int(rng.random() * len(runs))] for _ in runs]


def solved_interval(arm, resamples=RESAMPLES, seed=SEED):
    """(cost per solved task, 95% interval) of one arm, a map from task to its runs as
    (cost, solved). The interval draws tasks and then runs within them, like `cluster_bootstrap`.
    An end that is infinite says that too few tasks were solved to bound it."""
    tasks, rng = [arm[name] for name in sorted(arm)], random.Random(seed)
    if not tasks:
        return math.inf, None
    draws = []
    for _ in range(resamples):
        cells = []
        for _ in tasks:
            cells += _redraw(rng, tasks[int(rng.random() * len(tasks))])
        draws.append(per_solved(cells))
    draws.sort()
    return per_solved([run for runs in tasks for run in runs]), percentile_interval(draws, 0.95)


def _ratio(base, other):
    """other / base for two costs that may be infinite; None when neither arm solved anything."""
    if math.isinf(base):
        return None if math.isinf(other) else 0.0
    if base == 0.0:
        return 1.0 if other == 0.0 else math.inf
    return other / base


def _distance(ratio):
    """How far a ratio is from 1, the same for twice and for half."""
    if ratio is None:
        return 0.0
    return math.inf if ratio in (0.0, math.inf) else abs(math.log(ratio))


def compare_solved(base, other, resamples=RESAMPLES, seed=SEED, flips=FLIPS // 2):
    """The cost per solved task of `other` as a multiple of that of `base`, over the tasks both
    ran: the ratio, its 95% interval, and the p of a test that swaps the two arms within tasks.
    If the arms did not differ, each task could as well carry the other label."""
    names = sorted(set(base) & set(other))
    out = {"tasks": len(names), "ratio": None, "ci95": None, "p": 1.0}
    pairs = [(base[name], other[name]) for name in names if base[name] and other[name]]
    if not pairs:
        return out
    rng, draws = random.Random(seed), []
    for _ in range(resamples):
        left, right = [], []
        for _ in pairs:
            a, b = pairs[int(rng.random() * len(pairs))]
            left += _redraw(rng, a)
            right += _redraw(rng, b)
        ratio = _ratio(per_solved(left), per_solved(right))
        if ratio is not None:
            draws.append(ratio)
    draws.sort()

    sums = [tuple((sum(c for c, _ in runs), sum(s for _, s in runs)) for runs in pair) for pair in pairs]

    def swapped(pattern):
        left, right = [0.0, 0], [0.0, 0]
        for i, (a, b) in enumerate(sums):
            if (pattern >> i) & 1:
                a, b = b, a
            left[0], left[1] = left[0] + a[0], left[1] + a[1]
            right[0], right[1] = right[0] + b[0], right[1] + b[1]
        return _distance(_ratio(per_solved([left]), per_solved([right])))

    seen = swapped(0)
    enough = seen - 1e-9
    if seen == 0.0:
        p = 1.0
    elif len(sums) <= 12:
        p = sum(swapped(i) >= enough for i in range(2 ** len(sums))) / 2 ** len(sums)
    else:
        hits = sum(swapped(rng.getrandbits(len(sums))) >= enough for _ in range(flips))
        p = (hits + 1) / (flips + 1)
    whole = [[run for pair in pairs for run in pair[side]] for side in (0, 1)]
    out.update(ratio=_ratio(per_solved(whole[0]), per_solved(whole[1])),
               ci95=percentile_interval(draws, 0.95), p=p)
    return out


def holm(ps):
    """Holm's correction: the p-values as they stand when all of the comparisons are looked at
    together, in the order given. The smallest is multiplied by their number, the next by one
    less, and none ends up below a smaller one."""
    order = sorted(range(len(ps)), key=lambda i: ps[i])
    out, floor = [None] * len(ps), 0.0
    for rank, i in enumerate(order):
        floor = max(floor, min(1.0, ps[i] * (len(ps) - rank)))
        out[i] = floor
    return out
