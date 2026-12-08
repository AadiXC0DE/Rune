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
"""

import itertools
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
