#!/usr/bin/env bash
# The full set of checks, run before a push; CI repeats only a part of them.
#
#   scripts/preflight.sh          format, lint, budget, demo module, tests
#   scripts/preflight.sh --quick  everything but the workspace test suite
#
# Run `cargo xtask perf` before each release and after any change to the turn loop,
# history, session log or renderer.
#
# Every step must pass; the workspace suite has no known failures on macOS or
# Windows.
set -euo pipefail
cd "$(dirname "$0")/.."
export CARGO_INCREMENTAL=0

step() { printf '\n== %s\n' "$*"; }

step "format"
cargo fmt --all -- --check

step "lint"
cargo clippy --workspace --all-targets -- -D warnings

step "budget (size, startup, request floor, duplicate dependencies)"
cargo xtask budget

step "demo module matches its source"
cargo xtask verify-web

if command -v cargo-deny >/dev/null 2>&1; then
    step "dependency policy"
    cargo deny check
else
    step "dependency policy skipped: cargo-deny is not installed (CI runs it when dependencies change)"
fi

step "benchmark kit tests"
# Windows installs Python as `python`; `python3` there is often a placeholder
# that opens the store.
python=python3
if ! python3 -c '' >/dev/null 2>&1; then
    python=python
fi
"$python" -m unittest discover -s bench/kit -p 'test_*.py'
"$python" -m unittest discover -s bench/harbor -p 'test_*.py'

step "scripts for the pages, the README's numbers and the recording"
"$python" -m unittest discover -s scripts -p 'test_*.py'

step "every host in source is listed on the network page"
"$python" scripts/check_network_hosts.py

step "notification hook example"
"$python" -m unittest discover -s examples/hooks -p 'test_*.py'

step "GitHub action tests"
"$python" -m unittest discover -s packaging/github-action/tests -p 'test_*.py'

if [[ "${1:-}" != "--quick" ]]; then
    step "workspace tests"
    cargo test --workspace --no-fail-fast

    step "python package tests (against the debug binary the suite built)"
    "$python" -m unittest discover -s bindings/python/tests -p 'test_*.py'

    step "C library smoke test (ctypes, against the library the suite built)"
    "$python" crates/rune-capi/tests/ctypes_smoke.py

    step "harness overhead between steps (against the debug binary)"
    "$python" -m unittest discover -s bench/overhead -p 'test_*.py'

    step "sizes, restore and a short soak without a model (against the debug binary)"
    "$python" -m unittest discover -s bench -p 'test_nomodel.py'
    "$python" -m unittest discover -s bench/soak -p 'test_*.py'

    step "recording of the first fix (with the debug binary; drawn when Pillow is there)"
    "$python" -m unittest discover -s scripts -p 'test_record_first_fix.py'

    if command -v node >/dev/null 2>&1; then
        step "node session tests (against the same debug binary)"
        node --test bindings/node/session.test.mjs
    else
        step "node session tests skipped: node is not installed"
    fi

    if command -v node >/dev/null 2>&1; then
        step "AI SDK harness adapter tests (against a scripted ACP server)"
        node --test bindings/ai-sdk/*.test.mjs
    else
        step "AI SDK harness adapter tests skipped: node is not installed"
    fi

    # The browser package needs JSPI: current Node has it, Node 24 behind a
    # flag that older versions reject, and older versions lack it.
    if command -v node >/dev/null 2>&1; then
        jspi='typeof WebAssembly.Suspending === "function" || process.exit(1)'
        if node -e "$jspi" >/dev/null 2>&1; then
            step "browser package tests (the committed module)"
            node --test packaging/wasm/test.mjs
        elif node --experimental-wasm-jspi -e "$jspi" >/dev/null 2>&1; then
            step "browser package tests (the committed module, JSPI behind its flag)"
            node --experimental-wasm-jspi --test packaging/wasm/test.mjs
        else
            step "browser package tests skipped: this node has no JSPI"
        fi
    else
        step "browser package tests skipped: node is not installed"
    fi

    step "examples (the suite built the binary and the rune-sdk examples)"
    "$python" -m unittest discover -s examples -p 'test_*.py'
    if command -v node >/dev/null 2>&1; then
        node --test examples/node/review-bot.test.mjs
    else
        step "node example test skipped: node is not installed"
    fi
fi

step "preflight passed"
