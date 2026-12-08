def clamp(value, low, high):
    if low > high:
        raise ValueError("low is above high")
    return max(low, min(value, high))


def percent(part, whole, digits=1):
    """`part` as a share of `whole`, such as `12.5%`; a zero whole gives zero."""
    share = 0.0 if whole == 0 else 100.0 * part / whole
    return "%.*f%%" % (digits, share)


def median(values):
    ordered = sorted(values)
    if not ordered:
        raise ValueError("median of nothing")
    mid = len(ordered) // 2
    if len(ordered) % 2:
        return ordered[mid]
    return (ordered[mid - 1] + ordered[mid]) / 2
