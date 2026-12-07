# elapsed

`formatDuration(ms)` turns milliseconds into a short label for progress bars:

| Input | Output |
|---|---|
| under a minute | `45s` |
| one minute or more | `3m 05s` |
| one hour or more | `1h 02m 03s` |

- Seconds are whole seconds, rounded down.
- Hours appear from exactly one hour; minutes from exactly one minute.
- Once a larger unit is shown, the smaller units have two digits.
- Negative or non-finite input throws a `RangeError`.

`parseDuration(label)` reads a label back into milliseconds.
