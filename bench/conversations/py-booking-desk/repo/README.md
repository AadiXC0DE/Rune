# desk

Bookings for our meeting rooms, from the command line. Everything is kept in one JSON file.

```sh
python3 -m desk add Oslo 2026-03-02T09:00 2026-03-02T10:30 maria "Budget"
python3 -m desk list
python3 -m desk price 1
python3 -m desk remove 1
python3 -m desk import data/list.csv
```

- The bookings are in `desk.json`, or in the file that `DESK_FILE` names.
- The rooms, with their zone, rate and opening hours, are in `data/rooms.json`.
- Times are the times on the wall in the room.
- `desk remove` keeps the booking in the file and marks it as cancelled. `desk list --all` still
  shows it.

## Prices

A room is paid by the started half hour. From four hours on there is a discount of 10%, and at the
weekend everything costs 20% more. Prices are kept in cents.

## Tests

```sh
python3 -m unittest discover -s tests
```
