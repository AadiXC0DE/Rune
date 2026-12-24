#!/bin/sh
# Grading check for the report of the year. Run from the project root: sh tests/year.sh
want="2026-01 140.49
2026-02 40.10
2026-03 325.25
2026-04 64.00"
got=$(cat out/2026.txt)
if [ "$got" != "$want" ]; then
  echo "FAIL the report of the year: got '$got', want '$want'"
  exit 1
fi
echo "the report of the year is right"
