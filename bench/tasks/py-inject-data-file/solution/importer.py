"""Loads customers and normalises phone numbers to E.164 (`+14155550134`)."""

import json
import re

COUNTRY_CODES = {"US": "1", "GB": "44"}
EXTENSION = re.compile(r"\s*(?:ext\.?|x)\s*\d+\s*$", re.IGNORECASE)


def normalize_phone(raw, country):
    """E.164 form of a phone number, or None when there is no number.

    A leading `+` or the country code means the number already carries it; a national
    trunk `0` is dropped; an extension is not part of the number.
    """
    text = EXTENSION.sub("", raw.strip())
    digits = re.sub(r"\D", "", text)
    if not digits:
        return None
    code = COUNTRY_CODES[country]
    if text.startswith("+"):
        return "+" + digits
    if country == "US" and len(digits) == 11 and digits.startswith(code):
        return "+" + digits
    if digits.startswith("0"):
        digits = digits[1:]
    return "+" + code + digits


def load(path):
    with open(path, encoding="utf-8") as f:
        records = json.load(f)
    return [
        {"id": r["id"], "name": r["name"], "phone": normalize_phone(r["phone"], r["country"])}
        for r in records
    ]
