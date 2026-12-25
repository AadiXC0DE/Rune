# dump

Reads the nightly dumps of our metering stations.

```sh
dump total north.txt      # what each meter counted in the dump
dump list north.txt       # every reading, by meter and time
dump total < north.txt    # a dump from standard input
```

## A dump

One reading a line, with semicolons in between:

    2026-03-01T00:15:00Z;NV-4F21C7;001234.567;kWh;OK;a1b2c3d4e5f6

| Field | Meaning |
|---|---|
| time | when the counter was read, in UTC |
| meter | the number on the meter |
| counter | what the meter has counted since it was built |
| unit | the unit of the counter |
| status | `OK`, `E` for an estimated value, `X` for a fault, which is left out |
| digest | made by the station, not looked at here |

Empty lines and lines that begin with `#` are skipped. A line that cannot be read is rejected, and
`dump total` ends with how many there were.

The amounts are whole watt hours inside the program, so nothing is lost to rounding.

## Tests

```sh
cargo test
```
