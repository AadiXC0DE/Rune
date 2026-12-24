# Embedding

Rune runs inside other programs as well as in a terminal. Every route below runs the same turn
loop, tools, permission rules and session records as the `rune` command, so what a program gets is
what a person at the prompt gets.

| Route | For | Speaks |
|---|---|---|
| `rune ask --json` or `--jsonl` | Scripts, CI jobs, batch runs | One JSON result, or one JSON record per event |
| `rune rpc` (also `rune acp`) | Editors and programs in any language | JSON-RPC 2.0 over standard input and output |
| Python package `rune_agent` | Python programs with tools written in Python | `rune rpc` underneath |
| Node session API | JavaScript programs with tools written in JavaScript | `rune rpc` underneath |
| Rust crate `rune-sdk` | Rust programs, in process | Rust types |
| C library `rune_capi` | C, C#, Swift, Go, Zig, Python `ctypes`, in process | The `rune rpc` messages, through a callback |
| `@rune-sh/web`, the browser package in `packaging/wasm` | Web pages and Node, with an in-memory workspace | JavaScript calls and events |

## One command per job

`rune ask` runs one prompt and exits. `--json` prints one result with the answer, the steps, the
tokens, the cost when prices are known, each tool call with its status, and whether a check ran
after the last change. `--jsonl` prints a record per event as it happens, each stamped with `t_ms`.
Exit status 0 means the model finished, 3 means a limit ended the run with usable output, 4 means
the answer does not match `--output-schema`, 5 means a goal set with `--goal` and `--judge` was not
met, 2 means a hook blocked the prompt, and 1 means it failed.

```
rune ask --json --max-steps 40 --max-cost 0.50 "Fix the failing test in tests/test_parser.py"
```

## A protocol for any language

`rune rpc` serves the Agent Client Protocol, version 1. A client opens sessions, sends prompts,
receives `session/update` notifications as text, tool calls and plans arrive, and answers
`session/request_permission`. Rune adds a few methods under `_rune/`:

- tools the client runs itself, declared in `_meta.rune.tools` on `session/new`, `session/load` or
  `session/resume` and called back with `_rune/tool/call`;
- `_rune/session/steer` to add a message to a running turn;
- `_rune/session/state` to read a session's messages, usage and mode;
- `_rune/session/fork` to start a new session from an existing one.

`initialize` lists these under `_meta.rune`, so a client can check before it relies on them. MCP
servers the client declares, over stdio, HTTP or SSE, are connected for that session.

## Python

```
from rune_agent import Rune, tool

@tool(read_only=True)
def lookup_ticket(id: str) -> str:
    """Look a ticket up by its id, such as T-7, and return its status and summary."""
    return TICKETS[id]

with Rune() as rune:
    session = rune.session(tools=[lookup_ticket])
    result = session.prompt("Is T-7 still open?")
    print(result.text)
```

The decorator builds the tool's schema from the function's signature and docstring. A read-only
tool may run alongside other reads; any other tool asks for approval the way built-in tools do.

## Node

```
import { createRune, tool } from "@rune-sh/node";

const postComment = tool({
  name: "postComment",
  description: "Leave a review comment on one line of a changed file.",
  parameters: { type: "object", properties: { file: { type: "string" }, line: { type: "integer" },
    body: { type: "string" } }, required: ["file", "line", "body"] },
  readOnly: true,
  execute: ({ file, line, body }) => comments.push({ file, line, body }),
});

const rune = await createRune({ cwd: repository });
const session = await rune.session({ cwd: repository, tools: [postComment] });
const result = await session.prompt("Review the pending changes and comment on each defect.");
await rune.close();
```

## In process

`rune-sdk` gives a Rust program an `Agent` with host tools, streamed events, steering of a running
turn and the same permission rules. `rune_capi` builds a shared and a static library from the same
server `rune rpc` runs: `rune_open` takes the provider settings as JSON, `rune_send` hands it one
message, and a callback receives every message it writes. `include/rune.h` documents who owns each
pointer.

## In the browser

`@rune-sh/web` (in `packaging/wasm`) runs the same turn loop compiled to WebAssembly, about 2.6 MiB. `createAgent`
takes a `fetch` for the model endpoint, the workspace files, tools written in JavaScript and extra
instructions, and returns an agent whose `prompt` streams events and whose `files()` returns the
workspace after the edits. Node needs WebAssembly promise integration (Node 24 with
`--experimental-wasm-jspi`).

## Extending without a plugin runtime

Rune has no plugin runtime inside the binary. It is extended at process boundaries: MCP servers,
command tools (a program that reads its arguments as JSON on standard input and writes its result),
hooks that run at points of a session, skills, agent profiles, and the protocol above.
