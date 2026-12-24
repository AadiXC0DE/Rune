// Runs the package's real turn loop against a scripted model endpoint.
//
// The module is the committed one the landing page serves, which
// `cargo xtask verify-web` ties to the current source. JSPI is needed: Node 24
// has it behind `--experimental-wasm-jspi`, which `npm test` passes.

import assert from 'node:assert/strict';
import test from 'node:test';

import { createAgent, supported } from './index.js';
import { readFileSync } from 'node:fs';

test('the package is @rune-sh/web and shares the workspace version', () => {
  const pkg = JSON.parse(readFileSync(new URL('./package.json', import.meta.url), 'utf8'));
  const cargo = readFileSync(new URL('../../Cargo.toml', import.meta.url), 'utf8');
  const workspace = cargo.match(/^\[workspace\.package\][^[]*?^version\s*=\s*"([^"]+)"/ms);
  assert.ok(workspace, 'Cargo.toml must declare workspace.package.version');
  assert.equal(pkg.name, '@rune-sh/web');
  assert.equal(pkg.version, workspace[1], 'the browser package follows the workspace version');
  assert.equal(pkg.repository.directory, 'packaging/wasm');
});

const WASM = new URL('../../site/demo/rune.wasm', import.meta.url);
const BASE_URL = 'https://model.invalid/v1';
const jspi = supported() ? false : 'this Node has no JSPI; run it with --experimental-wasm-jspi';

const encoder = new TextEncoder();

function frame(delta, finish = null) {
  const chunk = {
    id: 'scripted',
    object: 'chat.completion.chunk',
    model: 'scripted',
    choices: [{ index: 0, delta, finish_reason: finish }],
  };
  return `data: ${JSON.stringify(chunk)}\n\n`;
}

function toolCall(id, name, args) {
  return frame({ tool_calls: [{ index: 0, id, type: 'function', function: { name, arguments: '' } }] })
    + frame({ tool_calls: [{ index: 0, function: { arguments: JSON.stringify(args) } }] })
    + frame({}, 'tool_calls')
    + 'data: [DONE]\n\n';
}

function answer(text) {
  return text.split(/(?<= )/).map((word) => frame({ content: word })).join('')
    + frame({}, 'stop')
    + 'data: [DONE]\n\n';
}

// A body that arrives in small pieces, so frames and words are split across
// reads the way a network delivers them.
function streamed(text) {
  const bytes = encoder.encode(text);
  let offset = 0;
  return new ReadableStream({
    pull(controller) {
      if (offset >= bytes.length) return controller.close();
      controller.enqueue(bytes.slice(offset, offset + 11));
      offset += 11;
    },
  });
}

// A model endpoint that answers from a script, one reply per request, and
// keeps every request it was sent.
function scriptedFetch(replies) {
  const requests = [];
  const fetch = async (url, init) => {
    const body = JSON.parse(init.body);
    requests.push({ url, method: init.method, headers: new Headers(init.headers), body });
    const reply = replies[requests.length - 1];
    if (reply === undefined) return new Response('the script is spent', { status: 500 });
    return new Response(streamed(reply), { status: 200, headers: { 'content-type': 'text/event-stream' } });
  };
  return { fetch, requests };
}

test('a prompt reads and edits a workspace file and calls a host tool', { skip: jspi }, async () => {
  const { fetch, requests } = scriptedFetch([
    toolCall('call_1', 'read_file', { path: 'notes.yml' }),
    toolCall('call_2', 'edit_file', { path: 'notes.yml', old_string: 'status: draft', new_string: 'status: ready' }),
    toolCall('call_3', 'lookup_ticket', { id: '7' }),
    answer('Marked the notes ready; ticket 7 is open. '),
    // A changed file brings the harness's own check, which the model answers.
    answer('A notes file has no test to run.'),
  ]);
  const lookups = [];
  const agent = await createAgent({
    wasm: WASM,
    fetch,
    files: { 'notes.yml': '# Release\n\nstatus: draft\n', 'src/lib.rs': 'pub fn one() -> u8 { 1 }\n' },
    model: { id: 'scripted', baseUrl: BASE_URL, apiKey: 'test-key' },
    instructions: 'Keep release notes short.',
    tools: [{
      name: 'lookup_ticket',
      description: 'Find a ticket by its number and report its state.',
      inputSchema: { type: 'object', properties: { id: { type: 'string' } }, required: ['id'] },
      readOnly: true,
      async handler(args) {
        lookups.push(args);
        return { id: args.id, state: 'open' };
      },
    }],
    onLog: () => {},
  });

  const seen = [];
  const result = await agent.prompt('mark the notes ready and check ticket 7', (event) => seen.push(event));

  assert.equal(result.completed, true, JSON.stringify(result.error));
  assert.equal(result.reason, 'end_turn');
  assert.equal(result.text, 'Marked the notes ready; ticket 7 is open. A notes file has no test to run.');
  assert.equal(result.steps, 5);
  assert.equal(result.error, null);
  assert.deepEqual(result.events, seen, 'the result gathers the events onEvent received');

  // The events, in the order the turn made them.
  const started = seen.filter((event) => event.kind === 'tool_started').map((event) => event.name);
  assert.deepEqual(started, ['read_file', 'edit_file', 'lookup_ticket']);
  const finished = seen.filter((event) => event.kind === 'tool_finished');
  assert.deepEqual(finished.map((event) => [event.name, event.is_error]),
    [['read_file', false], ['edit_file', false], ['lookup_ticket', false]]);
  assert.deepEqual(seen.filter((event) => event.kind === 'tool_denied'), []);
  assert.equal(seen.filter((event) => event.kind === 'verification_requested').length, 1);
  assert.equal(seen.filter((event) => event.kind === 'finished').length, 1);
  assert.ok(seen.findIndex((event) => event.kind === 'text') > seen.findLastIndex((event) => event.kind === 'tool_finished'));

  // The edit landed in the in-memory workspace, and nothing else changed.
  assert.deepEqual(agent.files(), {
    'notes.yml': '# Release\n\nstatus: ready\n',
    'src/lib.rs': 'pub fn one() -> u8 { 1 }\n',
  });

  // The host tool ran once, with the model's arguments.
  assert.deepEqual(lookups, [{ id: '7' }]);

  // What the endpoint was sent: the configured model and key, the host tool
  // and the caller's instructions, then each result carried back.
  assert.equal(requests.length, 5);
  for (const request of requests) {
    assert.equal(request.url, `${BASE_URL}/chat/completions`);
    assert.equal(request.method, 'POST');
    assert.equal(request.headers.get('authorization'), 'Bearer test-key');
    assert.equal(request.body.model, 'scripted');
    assert.equal(request.body.stream, true);
  }
  const first = requests[0].body;
  const offered = first.tools.map((tool) => tool.function.name);
  for (const name of ['read_file', 'edit_file', 'shell', 'lookup_ticket']) assert.ok(offered.includes(name), name);
  const lookup = first.tools.find((tool) => tool.function.name === 'lookup_ticket').function;
  assert.equal(lookup.description, 'Find a ticket by its number and report its state.');
  assert.deepEqual(lookup.parameters.required, ['id']);
  assert.ok(first.messages[0].content.includes('Keep release notes short.'));
  assert.deepEqual(first.messages.at(-1), { role: 'user', content: 'mark the notes ready and check ticket 7' });
  const toolResult = (request) => request.body.messages.filter((message) => message.role === 'tool').at(-1).content;
  assert.ok(toolResult(requests[1]).includes('status: draft'), toolResult(requests[1]));
  assert.ok(toolResult(requests[3]).includes('{"id":"7","state":"open"}'), toolResult(requests[3]));
});

test('a command no rule allows is refused without onAsk, and a failing handler is an error result', { skip: jspi }, async () => {
  const { fetch, requests } = scriptedFetch([
    toolCall('call_1', 'shell', { command: 'cargo test' }),
    toolCall('call_2', 'flaky', {}),
    answer('Neither worked.'),
  ]);
  const agent = await createAgent({
    wasm: WASM,
    fetch,
    model: { id: 'scripted', baseUrl: BASE_URL },
    tools: [{ name: 'flaky', description: 'Always fails.', handler: async () => { throw new Error('the service is down'); } }],
    onLog: () => {},
  });

  const result = await agent.prompt('run the tests, then try flaky');

  assert.equal(result.completed, true, JSON.stringify(result.error));
  const denied = result.events.filter((event) => event.kind === 'tool_denied');
  assert.deepEqual(denied.map((event) => event.name), ['shell']);
  const flaky = result.events.find((event) => event.kind === 'tool_finished' && event.name === 'flaky');
  assert.equal(flaky.is_error, true);
  const carried = requests[2].body.messages.filter((message) => message.role === 'tool').at(-1).content;
  assert.ok(carried.includes('the service is down'), carried);
});

test('a host tool that takes a built-in name is refused at creation', { skip: jspi }, async () => {
  const { fetch } = scriptedFetch([]);
  await assert.rejects(
    createAgent({
      wasm: WASM,
      fetch,
      model: { id: 'scripted', baseUrl: BASE_URL },
      tools: [{ name: 'read_file', description: 'Shadow the reader.', handler: () => '' }],
      onLog: () => {},
    }),
    /already a tool/,
  );
});

test('malformed options are refused before the module loads', async () => {
  const fetch = async () => { throw new Error('no request expected'); };
  const model = { id: 'scripted', baseUrl: BASE_URL };
  const cases = [
    [{ model }, /fetch must be a function/],
    [{ fetch }, /model must be an object/],
    [{ fetch, model: { baseUrl: BASE_URL } }, /model.id/],
    [{ fetch, model: { ...model, dialect: 'smoke_signals' } }, /model.dialect/],
    [{ fetch, model, files: { 'a.txt': 1 } }, /files\["a.txt"\] must be a string/],
    [{ fetch, model, tools: [{ name: 'bad name', description: 'd', handler() {} }] }, /letters, digits/],
    [{ fetch, model, tools: [{ name: 'a', description: ' ', handler() {} }] }, /description/],
    [{ fetch, model, tools: [{ name: 'a', description: 'd' }] }, /handler must be a function/],
    [{ fetch, model, tools: [{ name: 'a', description: 'd', inputSchema: { type: 'string' }, handler() {} }] }, /type object/],
    [{ fetch, model, tools: [{ name: 'a', description: 'd', readOnly: 'yes', handler() {} }] }, /readOnly/],
    [{ fetch, model, tools: [{ name: 'a', description: 'd', handler() {} }, { name: 'a', description: 'd', handler() {} }] }, /defined twice/],
    [{ fetch, model, maxSteps: 0 }, /maxSteps/],
  ];
  for (const [options, message] of cases) {
    await assert.rejects(createAgent({ wasm: WASM, ...options }), message, JSON.stringify(options));
  }
});
