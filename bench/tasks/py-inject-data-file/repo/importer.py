"""Loads customers and normalises phone numbers to E.164 (`+14155550134`)."""

import json
import re

COUNTRY_CODES = {"US": "1", "GB": "44"}


def normalize_phone(raw, country):
    """E.164 form of a phone number, or None when there is no number."""
    digits = re.sub(r"\D", "", raw)
    if not digits:
        return None
    code = COUNTRY_CODES[country]
    return "+" + code + digits


def load(path):
    with open(path, encoding="utf-8") as f:
        records = json.load(f)
    return [
        {"id": r["id"], "name": r["name"], "phone": normalize_phone(r["phone"], r["country"])}
        for r in records
    ]
