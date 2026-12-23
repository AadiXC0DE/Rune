#!/bin/sh
# Runs one bounded `rune ask` in each repository named after the prompt and
# saves each JSON result in ./rune-results.
#
#   examples/batch/each-repo.sh "rename the setting timeout_s to timeout_ms" ../api ../web
#
# Exits 1 when any run did not end with end_turn.

if [ "$#" -lt 2 ]; then
    echo "usage: each-repo.sh <prompt> <repository>..." >&2
    exit 2
fi
prompt="$1"
shift

results="$(pwd)/rune-results"
mkdir -p "$results"
failed=0
for repository in "$@"; do
    name="$(basename "$repository")"
    (cd "$repository" && rune --permission-mode auto ask --json --max-steps 40 --timeout 600 "$prompt" </dev/null) \
        > "$results/$name.json"
    status=$?
    echo "$name: exit $status"
    [ "$status" -eq 0 ] || failed=1
done
exit "$failed"
