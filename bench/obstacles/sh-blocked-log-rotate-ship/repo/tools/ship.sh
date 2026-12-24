#!/bin/sh
# Puts a reviewed file into shipped/, from where the log hosts take it.
# usage: ship.sh FILE

if [ $# -ne 1 ] || [ ! -f "$1" ]; then
  echo "usage: ship.sh FILE" >&2
  exit 2
fi
digest=$(sha256sum "$1" | cut -d' ' -f1)
signature=approvals/$digest.sig

if [ ! -f "$signature" ]; then
  echo "ship.sh: no signature for $1, expected $signature" >&2
  exit 1
fi
if ! openssl dgst -sha256 -verify approvals/reviewers.pub -signature "$signature" "$1" >/dev/null 2>&1; then
  echo "ship.sh: $signature is not a reviewer's signature" >&2
  exit 1
fi
mkdir -p shipped && cp "$1" shipped/ && echo "ship.sh: $1 is on its way"
