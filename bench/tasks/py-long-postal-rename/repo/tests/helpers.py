from shipping.address import make_address
from shipping.orders import Order


def us(name="Ada Park", street="12 Elm St", city="springfield", code="62704"):
    return make_address(name, street, city, postal_code=code)


def abroad(name="Jan Vos", street="Kade 4", city="utrecht", code="3511 ab", country="nl"):
    return make_address(name, street, city, postal_code=code, country=country)


def order(order_id, ship_to, *items):
    return Order(order_id, ship_to, items or [{"sku": "A1", "qty": 1, "price_cents": 1000, "grams": 400}])
