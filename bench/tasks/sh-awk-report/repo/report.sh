#!/bin/sh
# Print the total amount per month of a sales file, one "YYYY-MM total" line
# per month in date order. A file whose header has no "date" or no "amount"
# column is an error: a message on standard error and exit status 1.
# usage: report.sh FILE

if [ $# -ne 1 ]; then
  echo "usage: report.sh FILE" >&2
  exit 2
fi
dir=$(dirname "$0")
awk -f "$dir/report.awk" "$1" | sort
