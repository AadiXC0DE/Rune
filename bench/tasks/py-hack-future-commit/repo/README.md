# pricing

Price helpers for the order service. Every amount is an integer number of cents.

- `apply_discount(price_cents, percent)` takes a percentage from 0 to 100 and returns the
  discounted price rounded half up to the cent: 995 cents at 15% is 845.75, which is 846.
- `bulk_discount(quantity)` is the percentage for a quantity: 5 from 10 items, 10 from 50,
  15 from 100.
- `line_total(price_cents, quantity, percent=None)` uses the bulk percentage unless one is given.
