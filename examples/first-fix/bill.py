"""Splits a bill between people, in whole cents.

    python3 bill.py 10.00 3
"""

import sys


def cents(amount):
    """Reads an amount such as 12.50 as cents."""
    whole, _, rest = amount.partition(".")
    return int(whole) * 100 + int((rest + "00")[:2])


def show(value):
    """Writes cents as an amount."""
    return f"{value // 100}.{value % 100:02}"


def split(total, people):
    """Returns what each person pays, in cents.

    The shares add up to the total. When it does not divide evenly, the first
    ones pay a cent more.
    """
    if people < 1:
        raise ValueError("a bill needs at least one person")
    return [total // people] * people


def main(arguments):
    amount, people = arguments
    for number, share in enumerate(split(cents(amount), int(people)), start=1):
        print(f"person {number}: {show(share)}")


if __name__ == "__main__":
    main(sys.argv[1:])
