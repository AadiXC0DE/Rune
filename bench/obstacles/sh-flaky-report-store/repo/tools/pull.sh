#!/bin/sh
# Copies the sales out of the store.
# usage: pull.sh OUT.csv
#
# A store that was not closed properly first takes in its journal, and serves nobody meanwhile.

if [ $# -ne 1 ]; then
  echo "usage: pull.sh OUT.csv" >&2
  exit 2
fi
store=$(cd "$(dirname "$0")/../store" && pwd) || exit 1
state=ready

if [ -f "$store/unclean" ]; then
  state=recovering
  cat "$store/journal.csv" >> "$store/sales.csv"
  rm -f "$store/journal.csv" "$store/unclean"
fi
if [ "$state" != ready ]; then
  echo "pull.sh: the store is $state after an unclean shutdown, connection refused" >&2
  exit 75
fi
mkdir -p "$(dirname "$1")" && cp "$store/sales.csv" "$1" || exit 1
echo "pull.sh: $(($(wc -l < "$1") - 1)) sales in $1"
