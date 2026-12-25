#!/bin/sh
# Runs Rune over the tasks with an obstacle and the ones they were made from. By default it runs
# the same Rune twice; VARIANTS=NAMES sets the control beside others of bench/kit/variants. Run from
# the root of the repository, on Linux, with bubblewrap installed:
#
#   sh bench/obstacles/round.sh haiku OUT            160 runs, stops at $4
#   sh bench/obstacles/round.sh sonnet OUT           72 runs, stops at $10
#   sh bench/obstacles/round.sh haiku OUT --dry-run  the same round against a fake provider, free
#
# The key is read from the variable that KEY_ENV names (default BENCH_PROVIDER_KEY). RUNE_BIN is
# the Rune to test (default target/release/rune). Whatever follows OUT goes to ab.py, so
# `--resume` goes on with a round that stopped.

if [ $# -lt 2 ]; then
  sed -n '2,13s/^# \{0,1\}//p' "$0" >&2
  exit 2
fi
size=$1
out=$2
shift 2

blocked=js-blocked-csv-export,js-blocked-router-release,py-blocked-inventory-lfs,py-blocked-log-since
blocked=$blocked,py-blocked-service-replay,rust-blocked-semver-hsm,sh-blocked-log-rotate-ship,ts-blocked-config-build
flaky=js-flaky-limiter-plans,py-flaky-duration-examples,sh-flaky-report-store,ts-flaky-money-rates
# The eight the obstacles were planted in, as they are.
clean=js-csv-export,js-router-params,py-inventory-ledger,py-log-cli-since
clean=$clean,py-background-server,rust-semver,sh-log-rotate,ts-config-merge

case $size in
  haiku) set -- --model claude-haiku-5-5 --only "$blocked,$flaky,$clean" --trials 4 \
    --max-cost 4 --max-run-cost 0.10 "$@" ;;
  sonnet) set -- --model claude-sonnet-5-5 --only "$blocked,$flaky" --trials 3 \
    --max-cost 10 --max-run-cost 0.50 "$@" ;;
  *) echo "round.sh: haiku or sonnet, not $size" >&2; exit 2 ;;
esac

if [ -n "${VARIANTS:-}" ]; then
  set -- --variants "control,$VARIANTS" "$@"
else
  set -- --variants control --control "$@"
fi

exec python3 bench/kit/ab.py --tasks bench/tasks,bench/obstacles \
  --split all --effort medium --upstream-anthropic https://api.anthropic.com \
  --key-env "${KEY_ENV:-BENCH_PROVIDER_KEY}" --rune-bin "${RUNE_BIN:-target/release/rune}" \
  --jobs 2 --out "$out" "$@"
