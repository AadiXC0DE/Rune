"""Postage quotes from zones and weight."""

# US zones by the first digit of the code.
ZONES = {"0": 8, "1": 8, "2": 7, "3": 6, "4": 5, "5": 4, "6": 4, "7": 5, "8": 6, "9": 7}
BASE_CENTS = 450
PER_ZONE_CENTS = 75
PER_KILO_CENTS = 120
INTERNATIONAL_CENTS = 2400


def zone_for(address):
    if address["country"] != "US":
        return None
    return ZONES[address["postal_code"][0]]


def quote(order):
    kilos = -(-order.weight_grams // 1000)
    zone = zone_for(order.ship_to)
    if zone is None:
        return INTERNATIONAL_CENTS + kilos * PER_KILO_CENTS * 2
    return BASE_CENTS + zone * PER_ZONE_CENTS + kilos * PER_KILO_CENTS
