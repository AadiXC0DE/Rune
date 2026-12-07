"""Customers and the index the call centre uses to find them by area."""

from .address import normalize, validate


class Customer:
    def __init__(self, customer_id, name, address):
        self.id = customer_id
        self.name = name
        self.address = address

    def to_dict(self):
        return {"id": self.id, "name": self.name, "address": dict(self.address)}


def customer_from_dict(data):
    address = validate(normalize(data["address"]))
    return Customer(data["id"], data["name"], address)


def postal_code_index(customers):
    index = {}
    for customer in customers:
        index.setdefault(customer.address["postal_code"], []).append(customer.id)
    for ids in index.values():
        ids.sort()
    return index
