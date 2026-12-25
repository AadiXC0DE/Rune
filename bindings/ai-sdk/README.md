# @rune-sh/ai-sdk

A harness adapter that lets an app built on the AI SDK's `HarnessAgent` pick
Rune as its coding agent. It implements the SDK's `harness-v1` adapter contract
over `rune acp`: it starts the binary, speaks the Agent Client Protocol to it on
standard input and output, and translates sessions, streamed output, tool
calls, approvals and cancellation in both directions.

The package has no dependencies. It is marked `"private": true` while the
harness interface in the SDK is experimental, so it cannot be published by
accident; use it from this repository for now.

## Usage

```js
import { HarnessAgent } from "@ai-sdk/harness/agent";
import { createRune } from "@rune-sh/ai-sdk";

const agent = new HarnessAgent({
  harness: createRune(),
  permissionMode: "allow-edits",
});

const session = await agent.createSession({ sandboxSession });
try {
  const result = await agent.stream({ session, prompt: "Fix the failing test in src/parse.rs" });
  for await (const part of result.stream) {
    if (part.type === "text-delta") process.stdout.write(part.text);
  }
} finally {
  await session.destroy();
}
```

Run `rune connect` once first: the binary uses the provider, model and key that
saved. `createSession` needs a sandbox session, as every harness does; with the
default `runIn: "host"`, Rune runs on this machine in the session's work
directory (or `cwd`), so pair it with a local sandbox or pass `cwd`.

## Settings

| Setting | Default | Meaning |
| --- | --- | --- |
| `runIn` | `"host"` | `"host"` starts the binary on this machine. `"sandbox"` starts it through the sandbox session's `spawn`, in the session's work directory; the binary must be installed in the sandbox. |
| `bin` | `RUNE_BIN`, then `rune` on `PATH` | The binary. In a sandbox it is the command to run (`rune` by default). |
| `args` | `[]` | Arguments placed before `acp`, such as `["--offline"]`. |
| `env` | none | Environment added to the process's own (on the host) or the sandbox's. |
| `cwd` | the session work directory | Where Rune works and where its session is opened. |
| `approvalTimeoutMs` | none | How long Rune waits for an approval before denying the call; without it, as long as the session lives. It is passed as `acp_permission_timeout_ms` in `RUNE_LIMITS`. |
| `requestTimeoutMs` | 30 seconds | Deadline for each protocol request except a prompt. |

`rune` is the adapter with default settings.

## What maps to what

| Harness | Rune over ACP |
| --- | --- |
| `doStart` | starts `rune acp` and sends `initialize`. The Rune session is opened on the first turn with `session/new` (or `session/resume` when the state names one), in `cwd`. |
| `permissionMode` | `allow-reads` and `allow-edits` set mode `ask`; `allow-all` sets `full_access`. Under `allow-edits` an edit whose every changed file is inside `cwd` is approved without asking. |
| `model` | `session/set_config_option` with `model`, sent when it changes. |
| `instructions`, `skills` | sent as text ahead of the prompt whenever they change. |
| `tools` (host tools) | listed under `_meta.rune.tools`; when the list changes the session is reopened with `session/resume`. A call arrives as `_rune/tool/call` and is emitted as a `tool-call`; `submitToolResult` answers it. |
| `doPromptTurn` | `session/prompt`. |
| text and reasoning | `agent_message_chunk` and `agent_thought_chunk` become `text-*` and `reasoning-*` parts. |
| Rune's own tools | `tool_call` and `tool_call_update` become `tool-call` (provider executed, dynamic) and `tool-result` parts, keyed by Rune's tool names (`read_file`, `edit_file`, `shell`, ...). |
| approvals | `session/request_permission` becomes a `tool-call` and a `tool-approval-request`, then a `finish-step` so the agent can pause. `submitToolApproval` answers `allow_once` or `reject_once`. Nothing is approved unless the app approves it. |
| `submitUserMessage` | `_rune/session/steer`. |
| `abortSignal` | `session/cancel`; pending approvals and tool calls are cancelled and `done` rejects with the abort reason. A process that does not stop within ten seconds is ended. |
| `finish` | the prompt's `stopReason` (`end_turn` is `stop`, `max_tokens` is `length`, `refusal` is `content-filter`); usage is the change in `_rune/session/state` over the turn. |
| `doSuspendTurn`, `doContinueTurn` | the turn keeps running in the process and its output is held; a continuation in the same process receives it. |
| `doStop`, `doDetach` | end the process and return the Rune session id; Rune keeps the conversation on disk, so a later `doStart({ resumeFrom })` reopens it. |
| `doDestroy` | `session/close`, then ends the process. |
| plans, usage, notices of Rune and other updates | `raw` parts. |

## Limits

- Structured output (`responseFormat` of type `json`) and manual compaction
  throw `HarnessCapabilityUnsupportedError`; Rune compacts on its own.
- Built-in tool filtering (`activeTools` for Rune's own tools) is not
  supported, and `builtinTools` is empty: Rune's tools reach the stream as
  dynamic calls.
- History reads (`readHistory`) are not implemented.
- A turn continued after its process ended is run again from the saved
  conversation with a request to carry on, which may redo work in flight.
- Rune's tool results carry their status; the output itself stays in Rune's
  conversation, except for failures that report a reason.
- An approval left unanswered is denied when `approvalTimeoutMs` passes.

## Tests

```sh
node --test bindings/ai-sdk/*.test.mjs
```

The tests drive the adapter through the contract against a scripted stand-in
for `rune acp` (`fake-acp-server.mjs`), so they need neither the binary nor the
network.
