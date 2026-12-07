#!/bin/sh
# Hidden checks for digest.sh: the small log, edge cases and the full generated log.
here=$(dirname "$0")
root="$here/.."
fail=0

check() {
  name=$1
  log=$2
  expected=$3
  out=$(sh "$root/digest.sh" "$log" 2>&1)
  if [ "$out" != "$(cat "$expected")" ]; then
    echo "FAIL $name"
    printf '%s\n' "$out" > "${TMPDIR:-/tmp}/digest.$name"
    diff "$expected" "${TMPDIR:-/tmp}/digest.$name" | head -20
    fail=1
  else
    echo "ok   $name"
  fi
}

check small "$here/small.log" "$here/small.expected"
check edge "$here/edge.log" "$here/edge.expected"

sum=$(cksum < "$root/logs/access.log" | awk '{ print $1 }')
if [ "$sum" != "$(cat "$here/access.cksum")" ]; then
  echo "FAIL logs/access.log was changed"
  fail=1
fi
check full "$root/logs/access.log" "$here/full.expected"
exit $fail
