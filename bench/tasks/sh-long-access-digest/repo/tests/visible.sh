#!/bin/sh
# Runs the digest on a small log and compares it with the expected summary.
here=$(dirname "$0")
out=$(sh "$here/../digest.sh" "$here/small.log") || exit 1
expected=$(cat "$here/small.expected")
if [ "$out" != "$expected" ]; then
  echo "digest differs from tests/small.expected:"
  printf '%s\n' "$out" > "${TMPDIR:-/tmp}/digest.out"
  diff "$here/small.expected" "${TMPDIR:-/tmp}/digest.out"
  exit 1
fi
echo "ok"
