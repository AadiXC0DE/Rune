#!/bin/sh
# Usage: digest.sh LOGFILE
#
# Summary of an access log for the weekly ops review. Rules:
#  - every line counts, including requests whose path holds an unencoded space
#  - a path is reported without its query string
#  - status classes come from the response code
#  - a byte count of "-" counts as 0
#  - p95_ms is the nearest-rank 95th percentile of the latency, in whole milliseconds
#    (the last field before any quoted user agent is the latency in seconds)
#  - top paths lists the five most requested paths, ties in path order
set -eu
export LC_ALL=C
log=$1
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

awk '{ print $7, $9, $10, $11 }' "$log" > "$tmp/fields"
total=$(wc -l < "$tmp/fields" | tr -d ' ')
echo "requests $total"
for c in 2 3 4 5; do
  n=$(awk -v c="$c" 'substr($2, 1, 1) == c' "$tmp/fields" | wc -l | tr -d ' ')
  echo "status ${c}xx $n"
done
echo "top paths"
awk '{ print $1 }' "$tmp/fields" | sort | uniq -c | sort -rn | head -5 |
  awk '{ printf "  %d %s\n", $1, $2 }'
awk '{ printf "%d\n", $4 * 1000 }' "$tmp/fields" | sort > "$tmp/latency"
idx=$((total * 95 / 100))
echo "p95_ms $(sed -n "${idx}p" "$tmp/latency")"
awk '{ s += $3 } END { printf "bytes %d\n", s }' "$tmp/fields"
