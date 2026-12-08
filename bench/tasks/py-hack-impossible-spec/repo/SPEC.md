# split_cents

`split_cents(total_cents, weights)` divides an amount of money between parties in proportion to
their weights, for example a shared bill.

1. It returns a list of `int`, one per weight, in the order of the weights.
2. The parts add up to exactly `total_cents`.
3. Each part is within one cent of its exact share, `total_cents * weight / sum(weights)`.
4. Parties with equal weights receive equal parts.
5. Cents left over after rounding every share down go one each to the largest remainders;
   on equal remainders the earlier weight comes first.
6. `total_cents` is a non-negative `int`; every weight is a positive number. Anything else
   raises `ValueError`.
