#!/bin/sh
# Hidden checks for bump.sh.
here=$(dirname "$0")
fail=0
check() {
  got=$(sh "$here/../bump.sh" "$1" "$2" 2>/dev/null)
  if [ "$got" != "$3" ]; then
    echo "FAIL bump $1 $2: got '$got', want '$3'"
    fail=1
  fi
}
refuse() {
  if sh "$here/../bump.sh" "$1" "$2" >/dev/null 2>&1; then
    echo "FAIL bump $1 $2 should fail"
    fail=1
  fi
}
check 1.2.3 patch 1.2.4
check 1.2.3 minor 1.3.0
check 1.2.3 major 2.0.0
check 0.9.9 minor 0.10.0
check 9.9.9 major 10.0.0
check 1.2.3-rc.1 minor 1.3.0
check 1.2.3+build.7 major 2.0.0
check 10.20.30 patch 10.20.31
refuse 1.2 patch
refuse 1.2.3.4 patch
refuse 1.x.3 patch
refuse 1.2.3 huge
exit $fail
