# rune in the browser

Rune's turn loop, compiled to WebAssembly, in a browser tab or in Node. The
loop, the file tools, the permission rules and the provider dialects are the
code the native binary runs; this package gives them an in-memory workspace,
sends model requests through a `fetch` you pass, and offers your own tools
beside the built-in ones. The module is about 2.2 MiB.

```js
import { createAgent } from './index.js';

const agent = await createAgent({
  fetch,
  model: { id: 'your-model', baseUrl: 'https://models.example.com/v1', apiKey },
  files: { 'notes.md': '# Release\n\nstatus: draft\n' },
  instructions: 'Keep release notes short.',
  tools: [{
    name: 'lookup_ticket',
    description: 'Find a ticket by its number and report its state.',
    inputSchema: { type: 'object', properties: { id: { type: 'string' } }, required: ['id'] },
    readOnly: true,
    async handler({ id }) {
      return { id, state: 'open' };
    },
  }],
});

const result = await agent.prompt('mark the notes ready and check ticket 7', (event) => {
  if (event.kind === 'text') console.log(event.delta);
});
console.log(result.completed, agent.files()['notes.md']);
```

## Options

| Option | What it is |
|---|---|
| `fetch` | Sends each model request: `fetch(url, { method, headers, body, signal })` returning a `Response` whose body streams |
| `model` | `{ id, baseUrl, dialect?, apiKey?, headers? }`; `dialect` is `chat_completions` (default), `anthropic`, `responses` or `gemini` |
| `files` | The workspace, path to text, mounted at `/workspace` |
| `tools` | `{ name, description, inputSchema?, readOnly?, handler }`, the fields a session protocol client uses for its own tools; a handler's return value is the result, a non-string sent as JSON, and a throw is a failed call |
| `instructions` | Text added after the built-in instructions |
| `wasm` | The module as a URL, bytes, a `Response` or a compiled module; `rune.wasm` beside `index.js` by default |
| `maxSteps` | Steps one turn may take, 16 by default |
| `onAsk` | Answers a call no rule allows, such as a shell command that writes; without it such calls are refused |
| `onLog` | Receives what the module writes to standard output and standard error |

`prompt(text, onEvent)` resolves with `{ completed, reason, text, steps, usage,
error, events }`. Each event is an object whose `kind` names it: `step`, `text`,
`reasoning`, `tool_started`, `tool_output`, `tool_finished`, `tool_denied`,
`plan_updated`, `verification_requested`, `finished`, `error` and a few more.
The agent also has `files()`, `cancel()`, `steer(text)` and `reset()`.

Reading and editing inside the workspace proceed without asking, as the binary
allows them. The `shell` tool runs a small shell over the same files (`ls`,
`cat`, `grep`, `find`, `head`, `tail`, `wc`, `tree`); a tab cannot start a
compiler. Tools you define are allowed without asking: defining one is its
approval.

## Runtime

The module waits on the network and on tool handlers through JavaScript
Promise Integration. Current Chrome, Edge, Firefox and Safari have it. Node 24
has it behind a flag:

```sh
node --experimental-wasm-jspi app.mjs
```

`supported()` says whether the runtime has it, and `createAgent` refuses with
that reason when it does not.

## Building and testing

`cargo xtask web` builds the module, places it beside the landing page as
`site/demo/rune.wasm` (committed), and writes the copy this package loads by
default.
Packing the package copies the committed module again. The landing page's demo
drives `harness.js`, the layer below `createAgent`, from this folder.

```sh
cd packaging/wasm && npm test
```
