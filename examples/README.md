# Examples

Each example runs as written against a configured provider (`rune connect`),
and each one is run by the tests below against a scripted endpoint.

| Example | What it shows |
|---|---|
| [`first-fix/`](first-fix/) | Start here: a small project with a failing test, what to type and what you see |
| [`python/fix_tests.py`](python/fix_tests.py) | A session in a workspace with a read-only `project_notes` tool, streaming its answer and printing the stop reason |
| [`python/ticket_bot.py`](python/ticket_bot.py) | A `lookup_ticket` tool backed by a dict, answering one question |
| [`node/review-bot.mjs`](node/review-bot.mjs) | `createRune` with a `postComment` tool; prints the comments as JSON |
| [`../crates/rune-sdk/examples/host_tool.rs`](../crates/rune-sdk/examples/host_tool.rs) | An in-process `Agent` with one `HostTool`; endpoint and key from the environment |
| [`ci/fix-failing-tests.yml`](ci/fix-failing-tests.yml) | A workflow that asks Rune to fix failing tests and uploads the session record |
| [`hooks/pre-commit`](hooks/pre-commit) | An advisory git hook that runs `rune review` with a spending limit |
| [`hooks/notify.py`](hooks/notify.py) | A `notification` hook: a desktop notification when Rune needs approval or finishes, or a phone push through an ntfy topic or a chat webhook you name |
| [`batch/each-repo.sh`](batch/each-repo.sh) | One bounded `rune ask --json` per repository |
| [`acp/`](acp/) | ACP client entries: Zed and a generic one |

The Python examples import the package from `bindings/python`, so they run from
a checkout without installing it. They find the binary through `RUNE_BINARY` or
`PATH`; the Node example through `RUNE_BIN` or `PATH`.

## Tests

```sh
cargo build -p rune -p rune-sdk --examples
python -m unittest discover -s examples -p 'test_*.py'
node --test examples/node/review-bot.test.mjs
```

They use the debug build under `CARGO_TARGET_DIR` or `target/` (or
`RUNE_BINARY`). The shell examples need `bash`; on Windows the tests use the one
that ships with git.
