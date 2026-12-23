#!/usr/bin/env bash
# The tests that run on every push: every unit test, and end to end the parts
# where a mistake costs a user most. `scripts/preflight.sh` runs the whole
# suite before a push, and so does this workflow when it is started by hand.
set -euo pipefail
cd "$(dirname "$0")/../.."

files=(
    # A run, a conversation with an editor and one with a provider.
    ask cli headless turn_loop scenarios acp_sessions editor_parity connect
    # What may run, what is hidden and what a sandbox holds.
    auto_review private_files secrets sandbox network_hosts windows_container
    # What the README, the site and its page on trust say.
    front_page without_asking
    # What can be taken back or lost.
    auto_undo rewind corruption background subagent_write
    # The terminal: one file for each kind of machine, on a real screen.
    terminal_accessible terminal_interrupt terminal_replay windows_console
)
targets=()
for file in "${files[@]}"; do
    targets+=(--test "$file")
done
# Every failure in one run.
exec cargo test --workspace --no-fail-fast --lib --bins "${targets[@]}"
