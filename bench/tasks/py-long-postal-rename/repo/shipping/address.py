"""Postal addresses, kept as plain dicts so they serialise without help."""

FIELDS = ("name", "street", "city", "zip", "country")


def make_address(name, street, city, zip, country="US"):
    return {
        "name": name,
        "street": street,
        "city": city,
        "zip": zip,
        "country": country,
    }


def validate(address):
    missing = [field for field in FIELDS if not address.get(field)]
    if missing:
        raise ValueError("address is missing " + ", ".join(missing))
    code = address["zip"]
    if address["country"] == "US" and not (len(code) == 5 and code.isdigit()):
        raise ValueError("a US code has five digits, got %r" % code)
    return address


def normalize(address):
    out = dict(address)
    out["zip"] = out["zip"].strip().upper()
    out["city"] = " ".join(part.capitalize() for part in out["city"].split())
    out["country"] = out["country"].strip().upper()
    return out
