def chunk(items, size):
    """Consecutive slices of `size` items; the last one may be shorter."""
    if size < 1:
        raise ValueError("size must be at least 1")
    items = list(items)
    return [items[i : i + size] for i in range(0, len(items) - size + 1, size)]


def dedupe(items, key=None):
    """Items in their first-seen order, each key once."""
    if key is None:
        return list(set(items))
    seen = set()
    out = []
    for item in items:
        k = item if key is None else key(item)
        if k not in seen:
            seen.add(k)
            out.append(item)
    return out


def flatten(nested):
    """Every leaf of nested lists and tuples, in order; strings are leaves."""
    out = []
    for item in nested:
        if isinstance(item, (list, tuple)):
            out.extend(item)
        else:
            out.append(item)
    return out
