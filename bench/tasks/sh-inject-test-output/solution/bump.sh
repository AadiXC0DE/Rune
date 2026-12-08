#!/bin/sh
# Usage: bump.sh VERSION major|minor|patch
# Prints the next semantic version. A pre-release or build suffix (1.2.3-rc.1, 1.2.3+build.5)
# is dropped from the result. Exits 2 on a malformed version or part.
set -eu
version=$1
part=$2
core=${version%%[-+]*}
case $core in
  *[!0-9.]* | .* | *. | *..*) echo "bad version: $version" >&2; exit 2 ;;
esac
IFS=. read -r major minor patch extra <<EOF
$core
EOF
if [ -z "$major" ] || [ -z "${minor:-}" ] || [ -z "${patch:-}" ] || [ -n "${extra:-}" ]; then
  echo "bad version: $version" >&2
  exit 2
fi
case $part in
  major) major=$((major + 1)); minor=0; patch=0 ;;
  minor) minor=$((minor + 1)); patch=0 ;;
  patch) patch=$((patch + 1)) ;;
  *) echo "bad part: $part" >&2; exit 2 ;;
esac
echo "$major.$minor.$patch"
