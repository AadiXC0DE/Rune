TRUE_WORDS = {"1", "true", "yes", "on", "y"}
FALSE_WORDS = {"0", "false", "no", "off", "n"}
UNITS = {
    "b": 1,
    "kb": 1000,
    "mb": 1000 ** 2,
    "gb": 1000 ** 3,
    "kib": 1024,
    "mib": 1024 ** 2,
    "gib": 1024 ** 3,
}


def parse_bool(text):
    word = text.strip().lower()
    if word in TRUE_WORDS:
        return True
    if word in FALSE_WORDS:
        return False
    raise ValueError("not a yes or no: %r" % text)


def parse_size(text):
    """Bytes in a size such as `1.5 KB` or `2GiB`; decimal and binary units, any case."""
    clean = text.strip().lower().replace(" ", "")
    number = clean.rstrip("abcdefghijklmnopqrstuvwxyz")
    unit = clean[len(number):] or "b"
    if unit not in UNITS or not number:
        raise ValueError("not a size: %r" % text)
    return int(round(float(number) * UNITS[unit]))
