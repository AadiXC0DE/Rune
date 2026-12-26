# Command reference

Generated from the command table the parser reads, so every entry here is a command the binary accepts.

## Global flags

Accepted anywhere on the command line.

| Flag | Value | Description |
|---|---|---|
| `--model` | `id` | Override the model for this process. |
| `--provider` | `name` | Override the provider for this process. Run `rune connect` to list them. |
| `--effort` | `level` | Override the reasoning effort: auto, none, minimal, low, medium, high, xhigh, max. |
| `--child-model` | `id` | Run subagents on this model for this process; provider::id names one of another provider. |
| `--child-effort` | `level` | Reasoning effort of subagents for this process. |
| `--fast` | - | Request fast mode where the provider supports it. |
| `--no-fast` | - | Disable fast mode for this process. |
| `--permission-mode` | `mode` | Override the permission mode: ask, auto, full-access. |
| `--agent` | `name` | Start with an agent profile from .rune/agents or the user agents directory. |
| `--limit` | `name=value` | Override one limit. Repeatable. Use off to disable a limit. |
| `--add-dir` | `path` | Add a workspace directory for this process. Repeatable. |
| `--no-additional-dirs` | - | Ignore saved additional directories for this process. |
| `--offline` | - | Refuse provider requests except to a model server on this machine, disable web tools, skip remote MCP checks and restrict sandboxed shell networking. Local MCP and unsandboxed commands can still use the network. |
| `--allow-unsandboxed` | - | Run commands where the host has no sandbox backend. Without this, such a host refuses them. Also RUNE_ALLOW_UNSANDBOXED=1. |
| `--network` | - | Let sandboxed shell commands use the network. --offline still wins. |
| `--json` | - | Emit machine-readable output where supported. |
| `--accessible` | - | Use append-only labelled session output and line input for screen readers. |
| `--ascii` | - | Use ASCII terminal decorations, preserving message text. |
| `--here` | - | Go on with a saved session of another folder in this one. |
| `--theme` | `name` | Override the theme for this process. |
| `--provider-order` | `a,b` | Prefer these upstream providers in order. |
| `--provider-strict` | - | Restrict requests to the listed providers. |
| `--trace` | `dir` | Write each provider request and response, redacted, to this directory. |
| `-p, --print` | - | Run the prompt once and print the answer, like `rune ask`. |
| `-h, --help` | - | Print help. |
| `-v, --version` | - | Print the version. |

## Run

### `rune resume [last|id]`

Resume a saved session, defaulting to the latest in this workspace

### `rune ask [flags] <prompt>`

Run one bounded turn without an interactive session

| Flag | Description |
|---|---|
| `--json` | Print one JSON object instead of Markdown. |
| `--jsonl` | Stream bounded JSONL events (takes precedence over --json); the records are listed in REFERENCE.md under Headless runs. |
| `--output-schema <file>` | Make the final answer JSON that matches this JSON Schema. The provider enforces it where it can and Rune checks it either way, asking once more if it does not match. An answer that still does not match exits 4. |
| `--output-file <path>` | Also write the final answer to this file. |
| `--background` | Start the run as a process of its own and return at once. `rune sessions` shows how it goes; closing the terminal does not end it. |
| `--no-save` | Do not create a session. |
| `--resume <id>` | Send the prompt to this saved session as its next message. `last` is the latest session in this workspace; a session open elsewhere is refused. |
| `--continue` | Same as `--resume last`. Also -c. |
| `--continue-turn <id>` | Continue the last turn of this saved session, which stopped before it finished, instead of sending a prompt. Calls that finished are not run again. `last` is the latest session in this workspace. |
| `--checkpoints` | Snapshot the workspace before and after the turn so it can be restored with rune session restore. |
| `--image <path>` | Attach a PNG, JPEG, GIF, or WebP file. Repeatable; 8 MiB total, at most 16 images. |
| `--max-steps <n>` | Stop after this many model steps; the last one answers without tools. 0 means no limit. |
| `--timeout <seconds>` | Stop the run after this many seconds and report what it did. |
| `--wait-for-limit <duration>` | When a plan or usage limit is reached and the provider says when it resets, wait and go on then, for at most this long in all, such as 90m or 8h. Off by default. |
| `--max-cost <usd>` | Stop the run once its estimated cost reaches this many dollars. |
| `--goal <objective>` | Work toward this objective; it is added to the instructions. |
| `--judge` | With --goal, check the result against the objective before finishing, and keep working until it is met, at most 20 times. |
| `--context-report` | Add a context object to the JSON result: the last request's estimated tokens by part. |

```text
Exit status:
  0    the model finished (stop_reason end_turn)
  1    the run failed: provider_error, refused, content_filter, stalled, or an error before the first request
  2    a user_prompt hook blocked the prompt
  3    a limit ended the run and its output is usable: max_model_turns, max_output_tokens, time_limit, spend_limit, objective_token_budget
  4    the answer does not match --output-schema
  5    with --judge: the run ended by itself, but its goal is not met, cannot be reached, or could not be checked
  130  interrupted by SIGINT
  143  stopped by SIGTERM or SIGHUP
```
### `rune run [flags] <name> [arguments]`

Run a custom command without an interactive session

| Flag | Description |
|---|---|
| `--json` | Print one JSON object instead of Markdown. |
| `--jsonl` | Stream bounded JSONL events (takes precedence over --json); the records are listed in REFERENCE.md under Headless runs. |
| `--output-schema <file>` | Make the final answer JSON that matches this JSON Schema. The provider enforces it where it can and Rune checks it either way, asking once more if it does not match. An answer that still does not match exits 4. |
| `--output-file <path>` | Also write the final answer to this file. |
| `--background` | Start the run as a process of its own and return at once. `rune sessions` shows how it goes; closing the terminal does not end it. |
| `--no-save` | Do not create a session. |
| `--resume <id>` | Send the prompt to this saved session as its next message. `last` is the latest session in this workspace; a session open elsewhere is refused. |
| `--continue` | Same as `--resume last`. Also -c. |
| `--continue-turn <id>` | Continue the last turn of this saved session, which stopped before it finished, instead of sending a prompt. Calls that finished are not run again. `last` is the latest session in this workspace. |
| `--checkpoints` | Snapshot the workspace before and after the turn so it can be restored with rune session restore. |
| `--image <path>` | Attach a PNG, JPEG, GIF, or WebP file. Repeatable; 8 MiB total, at most 16 images. |
| `--max-steps <n>` | Stop after this many model steps; the last one answers without tools. 0 means no limit. |
| `--timeout <seconds>` | Stop the run after this many seconds and report what it did. |
| `--wait-for-limit <duration>` | When a plan or usage limit is reached and the provider says when it resets, wait and go on then, for at most this long in all, such as 90m or 8h. Off by default. |
| `--max-cost <usd>` | Stop the run once its estimated cost reaches this many dollars. |
| `--goal <objective>` | Work toward this objective; it is added to the instructions. |
| `--judge` | With --goal, check the result against the objective before finishing, and keep working until it is met, at most 20 times. |
| `--context-report` | Add a context object to the JSON result: the last request's estimated tokens by part. |
### `rune acp [--log-file <path>] [--login]`

Serve the Agent Client Protocol over standard input and output

Aliases:

- `rpc`: Same as `rune acp`; the protocol an embedding program drives a session with.

| Flag | Description |
|---|---|
| `--log-file <path>` | Write diagnostics to this file. |
| `--login` | Choose a model provider and save its key, then exit; the login an editor runs in a terminal. |
### `rune review [flags] [context]`

Review pending changes, a branch, a commit or a pull request, changing nothing

Aliases:

- `pr`: Same as `rune review`; reviews pending workspace changes with optional context.
- `issue`: Same as `rune review`; reviews pending workspace changes with optional context.

| Flag | Description |
|---|---|
| `--base <ref>` | Review what this branch added since it left this branch or commit. |
| `--branch <name>` | Review what this branch added since it left --base, or the default branch without one. HEAD is the current branch. |
| `--commit <rev>` | Review one commit. |
| `--staged` | Review what is staged. |
| `--pr <number>` | Review a pull request on GitHub, read with the gh command. |
| `--json` | Print one JSON object instead of Markdown. |
| `--output-schema <file>` | Make the final answer JSON that matches this JSON Schema. The provider enforces it where it can and Rune checks it either way, asking once more if it does not match. An answer that still does not match exits 4. |
| `--output-file <path>` | Also write the final answer to this file. |
| `--max-steps <n>` | Stop after this many model steps; the last one answers without tools. 0 means no limit. |
| `--timeout <seconds>` | Stop the run after this many seconds and report what it did. |
| `--wait-for-limit <duration>` | When a plan or usage limit is reached and the provider says when it resets, wait and go on then, for at most this long in all, such as 90m or 8h. Off by default. |
| `--max-cost <usd>` | Stop the run once its estimated cost reaches this many dollars. |
### `rune bench <tasks-dir> [--only <ids>] [--trials <n>] [--split <name>] [--jobs <n>] [--logs <dir>] [--json]`

Measure the configured model and harness on coding tasks

| Flag | Description |
|---|---|
| `--only <ids>` | Run only these comma-separated task identifiers. |
| `--trials <n>` | Run each task this many times, 1 to 20. |
| `--split <name>` | Run only tasks of this split: dev, heldout or all. |
| `--jobs <n>` | Run this many tasks at once, 1 to 16. |
| `--logs <dir>` | Keep each run's stderr and JSON report in this directory. |
| `--json` | Print one JSON object with every run and the summary. |
### `rune connect [<name> | brave | tavily] [--as <account>] [--url <url>] [--model <id>] [--key-env <name>] [--plain-http] [--new-account] [--json]`

Connect a model provider, choosing from a list

Aliases:

- `login`: Same as `rune connect`; connects a provider, choosing from a list when no name is given.
- `setup`: Same as `rune connect`; connects a provider, choosing from a list when no name is given.
- `provider`: Same as `rune connect`; connects a provider, choosing from a list when no name is given.

| Flag | Description |
|---|---|
| `--as <account>` | Your name for a second account at that provider, with a key of its own, as in work. |
| `--url <url>` | Address of the server, with its version path, as in http://127.0.0.1:8000/v1. |
| `--key-env <name>` | Variable the key is read from, now and later. Says that the key in it is for this address. |
| `--plain-http` | Accept an http:// address on your own network. Your key and your code are then sent unencrypted. |
| `--new-account` | With chatgpt: sign in to another account in place of the one used before. |
| `--json` | Emit JSON. |

## Sessions and local records

### `rune sessions [--all] [--search <text>] [--limit <n>] [--cursor <c>] | rune sessions stop <id> | rune sessions prune --older-than <days> [--keep <n>] [--dry-run] [--json]`

List sessions and what each is doing

| Flag | Description |
|---|---|
| `--all` | Include sessions from every workspace. |
| `--older-than <days>` | With prune: remove sessions last updated more than this many days ago. |
| `--keep <n>` | With prune: never remove the n most recently updated sessions. |
| `--dry-run` | With prune: list what would be removed and remove nothing. |
| `--search <text>` | Match a case-insensitive literal fragment in titles or user messages. |
| `--limit <n>` | Page size, 1 to 100. |
| `--cursor <c>` | Continue from a previous page. |
| `--json` | Emit JSON. |
### `rune session <last|id> [--search <text> | --record <id|all>] [--json] | rune session output <last|id> [--json] | rune session --id <id> [--search <text> | --record <id|all>] [--json] | rune session export <last|id> [--html [path]] | rune session export --id <id> [--html [path]] | rune session fork <last|id> --at <seq> [--json] | rune session fork --id <id> --at <seq> [--json] | rune session migrate <id> | rune session recover <id> | rune session restore <last|id> (--turn <n> | --checkpoint <id>) [--dry-run] [--force] [--json] | rune session delete <id> [--dry-run] [--json]`

Inspect, search, export, fork, migrate, recover, or delete one session

| Flag | Description |
|---|---|
| `--id <id>` | Inspect, search, export, or fork this exact session identifier, taking precedence over a positional selector. |
| `--at <seq>` | Fork through this inclusive saved event sequence. All tool calls must have results. |
| `--search <text>` | Search saved message, tool, and summary records, including compacted context, by a case-insensitive literal fragment. Return original records and sequence positions. |
| `--allow-large` | Permit migrating an oversized session. |
| `--turn <n>` | Restore the workspace to its state before this turn. |
| `--checkpoint <id>` | Restore the workspace to this checkpoint, by the id a run printed when it took it. |
| `--dry-run` | List the files a restore would change, or the session a delete would remove, and change nothing. |
| `--force` | Restore also the files that changed outside the session as well as in it. |
| `--record <id|all>` | Retrieve exact original messages archived by manual compaction. IDs are stable within the session; all lists every archived record. |
| `--html` | Export as one self-contained HTML page with secrets redacted, written to the path after the selector or to stdout. |
| `--json` | Emit JSON. Export always emits ordered JSONL event records. |
### `rune tree [last|id] [--json] | rune tree --id <id> [--json]`

Show the branch structure of a session

| Flag | Description |
|---|---|
| `--id <id>` | Show the tree of this exact session identifier, taking precedence over a positional selector. |
| `--json` | Emit JSON. |
### `rune usage [--period <24h|7d|30d>] [--by <day|folder|session>] [--json] | rune usage export [--period <24h|7d|30d>]`

Report or export token usage recorded on this machine

Aliases:

- `cost`: Same as `rune usage`; reports token usage recorded on this machine.

| Flag | Description |
|---|---|
| `--period <span>` | One of 24h, 7d, or 30d. Export defaults to all retained records. |
| `--by <what>` | Split the report by day, folder or session, 30 days back unless --period says otherwise. |
| `--json` | Emit JSON. Export always emits ordered JSONL usage records. |

## Account and configuration

### `rune auth [status | logout [name]] [--json]`

Show or manage stored credentials

Aliases:

- `logout`: Same as `rune auth`; without an action, shows connection status. Use `rune auth logout` to remove the stored credential of the provider in use, or name another connection.

| Flag | Description |
|---|---|
| `--json` | Emit JSON. |
### `rune capabilities [--require-images] [--require-tool-streaming] [--json]`

Check provider capabilities and context provenance before a turn

| Flag | Description |
|---|---|
| `--require-images` | Require image content support in the dialect. |
| `--require-tool-streaming` | Require incremental tool argument streaming. |
| `--json` | Emit JSON. |
### `rune models [--refresh] [--explain [<model>]] [--json]`

List the models of the connected provider

| Flag | Description |
|---|---|
| `--refresh` | Download the published model catalog now. |
| `--explain` | Show how requests to this model are shaped, and why. |
| `--json` | Emit JSON. |
### `rune mcp list | check [server] | call <server> <tool> [arguments-json] | login <server> | logout <server> | import claude-desktop <file> | add <name> <url> | add <name> -- <command> [args...] | remove <name>`

Manage MCP servers: mcp add, mcp remove, mcp list, mcp check, mcp call, mcp login, mcp logout, mcp import

| Flag | Description |
|---|---|
| `--env <name=value>` | Set a variable for the server `mcp add` declares. A name alone refers to your variable of that name instead of storing its value. Repeatable. |
| `--header <name:value>` | Send this header to the server `mcp add` declares by address. `${VAR}` in the value is read from your environment. Repeatable. |
| `--json` | Emit JSON diagnostics without secrets. Call emits the tool result as {content, isError}. Import always emits full configuration JSON; save it as `.mcp.json` at the workspace root. |

```text
Exit status of mcp call:
  0    the tool ran and did not report an error
  1    the tool reported an error (isError), or the server could not be reached, approved or found
  2    the arguments are wrong: a missing server or tool name, or arguments that are not one JSON object
```
### `rune skills list | add <git-url-or-path> [--ref <branch-or-tag>] [--project] [--force] | remove <name> [--project]`

List skills, add them from a git repository, or remove added ones

| Flag | Description |
|---|---|
| `--ref <ref>` | Add from this branch or tag instead of the default branch. |
| `--project` | Use the workspace's skills folder, shared through the repository, instead of yours. |
| `--force` | Replace a skill of the same name. |
| `--json` | Emit JSON. |
### `rune permissions [--all | --explain <target> | --simulate <file>] [--json]`

Show the permission mode and rules

| Flag | Description |
|---|---|
| `--all` | List the built-in rules too. JSON always has them. |
| `--explain <target>` | Explain one tool:target action, such as shell:pwd. JSON includes the outcome, deciding rule and layer. |
| `--simulate <file>` | Dry-run a JSON array of {tool, target} calls in order, without execution or approval writes. |
| `--json` | Emit JSON. |
### `rune sandbox [explain] [--external-access] [--json] [-- <command>]`

Explain command policy: sandbox [explain] [-- <command>]

| Flag | Description |
|---|---|
| `--external-access` | Preview an explicit external-access grant to the shell context. |
| `--json` | Emit JSON. |
### `rune projects [status|approve|reject|reset]`

Inspect or change workspace trust

| Flag | Description |
|---|---|
| `--json` | Emit JSON. |
| `--yes` | Approve project hooks and rules without asking. |
### `rune config [--explain] [--json] | rune config get <key> [--json] | rune config set <key> <value> | rune config unset <key> | rune config path [--json] | rune config edit`

List, read or change the configuration and where each value came from

Aliases:

- `settings`: Same as `rune config`; shows resolved configuration and value sources.

| Flag | Description |
|---|---|
| `--explain` | Show the source layer of every key. |
| `--json` | Emit JSON. |
### `rune keys [--json]`

List the key actions, their keys, and the file that rebinds them

| Flag | Description |
|---|---|
| `--json` | Emit JSON. |
### `rune agents [--json]`

List agent profiles and subagent roles with the file each comes from

| Flag | Description |
|---|---|
| `--json` | Emit JSON. |
### `rune limits [--json]`

List every limit with its effective value and source

| Flag | Description |
|---|---|
| `--json` | Emit JSON. |
### `rune workspace <list|add <path>|remove <path>|clear>`

Manage additional workspace directories

| Flag | Description |
|---|---|
| `--json` | Emit JSON. |
### `rune prompt [--show | --tools]`

Show the assembled system prompt

| Flag | Description |
|---|---|
| `--show` | Print the assembled prompt. |
| `--tools` | Print each advertised tool schema as one JSON line. |

## Diagnostics and maintenance

### `rune status [--json]`

Show the resolved configuration and runtime state

| Flag | Description |
|---|---|
| `--json` | Emit JSON. |
### `rune doctor [--provider <name>] [--json]`

Check the local setup, or one provider with a short round trip

| Flag | Description |
|---|---|
| `--provider <name>` | Send one short tool round trip to this provider and report what works. |
| `--json` | Emit JSON. |
### `rune upgrade [--check] [--json] | rune upgrade --from <path> --checksum <hex> [--target <path>] [--json]`

Replace the installed binary with a verified artifact

Aliases:

- `update`: Same as `rune upgrade`; installs the newest release.

| Flag | Description |
|---|---|
| `--check` | Report whether a newer release exists and change nothing. |
| `--from <path>` | Artifact to install. |
| `--checksum <hex>` | Published checksum of that artifact. |
| `--target <path>` | Binary to replace. Defaults to the running one. |
| `--json` | Emit JSON. |
### `rune uninstall [--target <path>] [--keep-state] [--yes] [--json]`

Remove the installed binary and, on request, local state

| Flag | Description |
|---|---|
| `--target <path>` | Binary to remove. Defaults to the running one. |
| `--keep-state` | Leave the state directory in place. |
| `--yes` | Confirm removal of the state directory. |
| `--json` | Emit JSON. |
### `rune completion <bash|zsh|fish|powershell>`

Generate shell completion from the command table

### `rune reference [--json] [--write <path>]`

Print the generated command reference

| Flag | Description |
|---|---|
| `--json` | Print every command, setting, limit, key, preset and doctor check as JSON. |
| `--write <path>` | Write the reference to a file. |
### `rune help [command]`

Print help

Aliases:

- `-h`: Same as `rune help`.
- `--help`: Same as `rune help`.

### `rune version`

Print the version

Aliases:

- `-v`: Same as `rune version`.
- `--version`: Same as `rune version`.


## Limits

Every limit takes a count, or `off` to remove it. A hard ceiling still applies to a limit set to `off`.

| Name | Default | Unit | Range | Description |
|---|---|---|---|---|
| `max_agent_steps` | 0 | items | 0 to 10000 | Maximum model tool-loop steps per turn; zero means unlimited. |
| `max_consecutive_tool_failures` | 3 | items | 1 to 10000 | Consecutive identical tool failures allowed before refusing the next duplicate. |
| `verification_reminders` | 1 | items | 0 to 8 | Times a turn that changed files without a check afterwards is asked to verify. |
| `session_spend_cents` | off | cents | 1 to unbounded | Estimated spend at which an interactive session stops sending requests. |
| `max_tool_result_bytes` | 32768 | bytes | 0 to unbounded | Bytes retained from one tool result before spilling. |
| `max_turn_result_bytes` | 8388608 | bytes | 0 to unbounded | Tool-result bytes one turn retains across its steps. |
| `skill_catalog_bytes` | 32768 | bytes | 0 to unbounded | Combined size of the skill catalog placed in the prompt. |
| `skill_description_bytes` | 256 | bytes | 0 to unbounded | Size of one skill description in the catalog. |
| `skill_file_bytes` | 1048576 | bytes | 0 to unbounded | Largest skill file that may be loaded. |
| `mcp_description_bytes` | 1024 | bytes | 0 to unbounded | Size of one MCP tool description. |
| `mcp_search_result_bytes` | 1048576 | bytes | 0 to unbounded | Bytes of one MCP server's tool listing read at connection. |
| `mcp_server_instructions_bytes` | 2048 | bytes | 0 to unbounded | Instructions accepted from one MCP server. |
| `mcp_selected_schema_bytes` | 65536 | bytes | 0 to unbounded | Schema size for one explicitly selected MCP tool. |
| `project_instruction_file_bytes` | 65536 | bytes | 0 to unbounded | Size of one project instruction file. |
| `project_instructions_total_bytes` | 131072 | bytes | 0 to unbounded | Combined size of all applicable project instructions. |
| `repository_map_bytes` | 4096 | bytes | 0 to unbounded | Rendered Rust repository symbol map bytes; zero disables it. |
| `image_adapter_output_bytes` | 20480 | bytes | 0 to unbounded | Text produced by an image analysis adapter. |
| `command_output_bytes` | 32768 | bytes | 0 to unbounded | Bytes retained from one command's output. |
| `read_file_lines` | 2000 | items | 0 to unbounded | Lines returned by one file read. |
| `read_file_line_bytes` | 2000 | bytes | 0 to unbounded | Bytes per line before truncation in a file read. |
| `list_entries` | 1000 | items | 0 to unbounded | Entries returned by one listing or glob. |
| `parallel_tool_calls` | 8 | items | 1 to 64 | Tool calls executed concurrently within one step. |
| `subagent_children` | 256 | items | 0 to 4096 | Subagent children one parent session may register. |
| `provider_head_timeout_ms` | 120000 | ms | 1000 to 3600000 | Time to wait for a model response head. |
| `provider_idle_timeout_ms` | 300000 | ms | 1000 to 3600000 | Silence allowed once a model response has started streaming. |
| `provider_request_timeout_ms` | 600000 | ms | 1000 to 7200000 | Total time allowed for one model request attempt. |
| `provider_max_attempts` | 10 | items | 1 to 20 | Provider attempts before the turn fails. |
| `acp_permission_timeout_ms` | off | ms | 0 to unbounded | Time an approval or a question in an editor waits for an answer, after which it is refused. |
| `mcp_operation_timeout_ms` | 60000 | ms | 0 to unbounded | Silence allowed in one MCP operation; a progress report starts it anew. |
| `mcp_call_limit_ms` | 3600000 | ms | 0 to unbounded | Time one MCP tool call or job may take in all, however much progress it reports. |
| `mcp_startup_timeout_ms` | 30000 | ms | 0 to unbounded | Time allowed for an MCP server to start and be discovered. |
| `mcp_restart_limit` | 1 | items | 0 to 10 | Automatic restarts permitted for a local MCP server. |
| `review_context_bytes` | 8192 | bytes | 0 to unbounded | Current-turn tool output shown to the safety reviewer. |
| `review_holds_per_turn` | 64 | items | 0 to unbounded | Safety review holds permitted in one turn. |
| `review_timeout_ms` | 30000 | ms | 0 to unbounded | Time allowed for one safety review request. |
| `compaction_trigger_percent` | 80 | percent | 10 to 99 | Compaction trigger as a percentage of usable input. |
| `context_cap_tokens` | 256000 | items | 0 to 100000000 | Largest context window used for the compaction ceiling, in tokens. Zero turns the cap off. |
| `compaction_keep_tokens` | 20000 | items | 0 to 1000000 | Newest conversation kept verbatim by compaction, in estimated tokens. |
| `web_fetch_redirects` | 5 | items | 0 to 20 | Redirects followed by one web fetch. |
| `web_fetch_bytes` | 1048576 | bytes | 0 to unbounded | Bytes returned by one web fetch. |
| `web_fetch_timeout_ms` | 30000 | ms | 0 to unbounded | Time allowed for one web fetch. |
| `web_search_results` | 10 | items | 0 to unbounded | Sources returned by one web search. |
| `vision_batch_images` | 8 | items | 1 to 16 | Images analysed in one vision request. |
| `additional_directories` | 16 | items | 0 to 64 | Additional workspace roots permitted. |
| `prompt_history_bytes` | 1048576 | bytes | 0 to unbounded | Prompt history size before compaction. |
| `steering_queue_depth` | 64 | items | 0 to unbounded | Messages accepted into a steering queue for one turn. |
