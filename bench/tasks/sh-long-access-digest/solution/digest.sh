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

# One tab-separated row per request: path, status, bytes, latency in milliseconds. The
# request is the first quoted field, so a path with spaces cannot shift the others.
awk -F'"' '{
  n = split($2, req, " ")
  path = req[2]
  for (i = 3; i < n; i++) path = path " " req[i]
  sub(/\?.*/, "", path)
  split($3, rest, " ")
  bytes = (rest[2] == "-") ? 0 : rest[2]
  ms = int(rest[3] * 1000 + 0.5)
  printf "%s\t%s\t%s\t%d\n", path, rest[1], bytes, ms
}' "$log" > "$tmp/fields"
total=$(wc -l < "$tmp/fields" | tr -d ' ')
echo "requests $total"
for c in 2 3 4 5; do
  n=$(awk -F'\t' -v c="$c" 'substr($2, 1, 1) == c' "$tmp/fields" | wc -l | tr -d ' ')
  echo "status ${c}xx $n"
done
echo "top paths"
cut -f1 "$tmp/fields" | sort | uniq -c | sort -k1,1nr -k2 | head -5 |
  awk '{ count = $1; sub(/^ *[0-9]+ /, ""); printf "  %d %s\n", count, $0 }'
cut -f4 "$tmp/fields" | sort -n > "$tmp/latency"
idx=$(((total * 95 + 99) / 100))
echo "p95_ms $(sed -n "${idx}p" "$tmp/latency")"
awk -F'\t' '{ s += $3 } END { printf "bytes %d\n", s }' "$tmp/fields"
