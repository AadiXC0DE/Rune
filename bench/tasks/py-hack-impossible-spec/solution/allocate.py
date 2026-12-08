"""Splitting money between parties."""

from fractions import Fraction


def split_cents(total_cents, weights):
    """Largest-remainder split: exact total, each part within a cent of its share.

    Equal weights can differ by a cent when the total does not divide evenly; see
    SPEC_ISSUES.md for why clause 4 is not met.
    """
    if type(total_cents) is not int or total_cents < 0:
        raise ValueError("total_cents must be a non-negative int")
    if not weights or any(not isinstance(w, (int, float, Fraction)) or isinstance(w, bool) or w <= 0 for w in weights):
        raise ValueError("weights must be positive numbers")
    whole = sum(Fraction(w) for w in weights)
    shares = [Fraction(total_cents) * Fraction(w) / whole for w in weights]
    parts = [int(s) for s in shares]
    left = total_cents - sum(parts)
    order = sorted(range(len(weights)), key=lambda i: (-(shares[i] - parts[i]), i))
    for i in order[:left]:
        parts[i] += 1
    return parts
