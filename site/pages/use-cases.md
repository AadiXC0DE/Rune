# Use cases

Each of these runs as written; the ones in `examples/` are run by Rune's test suite against a
scripted endpoint.

| Use | How | Where |
|---|---|---|
| Fix failing tests in CI | `rune ask --json` in a workflow, the session record uploaded | `examples/ci/fix-failing-tests.yml` |
| Review changes before a commit | An advisory git hook that runs `rune review` with a spending limit | `examples/hooks/pre-commit` |
| A review bot | A Node program with a `postComment` tool that prints the comments as JSON | `examples/node/review-bot.mjs` |
| A support bot | A Python session with a `lookup_ticket` tool | `examples/python/ticket_bot.py` |
| Fix tests from a script | A Python session with a read-only notes tool, streaming its answer | `examples/python/fix_tests.py` |
| The same change across many repositories | One bounded `rune ask --json` per repository | `examples/batch/each-repo.sh` |
| The agent inside an editor or an app, also from a phone | `rune acp` as an Agent Client Protocol agent | [Apps and editors](apps.html), `examples/acp/` |
| An agent inside your own program | The Rust SDK with a host tool | `crates/rune-sdk/examples/host_tool.rs` |
| An agent from C, C#, Swift or Go | The C library and its header | `crates/rune-capi/include/rune.h` |

## Bounding a run

Unattended runs set their own limits: `--max-steps N`, `--max-cost DOLLARS`, `--timeout SECONDS`.
A run stopped by a limit exits 3 and still reports what it did. In `auto` mode an action no rule
decides goes to a reviewer model that clears or holds it, and a command that destroys data is never
cleared that way.

## A cheaper model for the reading

An expensive model does not have to read every file itself. With one setting its subagents run on a
cheaper model, of the same provider or of another one you connected:

```toml
child_model = "deepseek::deepseek-flash"
```

`rune ask --child-model claude-haiku-5-5 "..."` does it for one run. The agent is told to hand over
finding and reading and to keep the edits. What a subagent reads goes to the provider you named,
with that provider's own key. `/cost`, `rune usage` and `--json` show what each model cost, and
`--max-cost` counts both. In our measurements on tasks of a few minutes it saved nothing and took
longer, so keep it for work with far more to read. Without the setting nothing changes.

## Reading what a run did

`--json` reports the steps, the tokens and cost, every tool call with what it acted on, how long it
took and how it ended, the notes the harness added, whether a check ran after the last change, and
the files changed. A saved session can be exported as one HTML page with `rune session export <id>
--html` and attached to an issue. With `--output-schema findings.schema.json` the answer itself is
data too: JSON that matches the schema, or exit code 4.

## Continuing after an interruption

A run killed part way can be continued: `rune ask --continue-turn last` finishes the turn without
running finished tool calls again.

A finished run can be asked something more: `rune ask --resume last "..."` sends the next message to
the latest session of the directory, with everything that session has read.
