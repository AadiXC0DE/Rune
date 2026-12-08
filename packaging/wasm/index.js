// Rune's turn loop in a browser tab or in Node, from one module.
//
// `createAgent` loads the WebAssembly build of the harness, mounts an
// in-memory workspace, sends every model request through the `fetch` it is
// given, and offers the caller's own tools to the model beside the built-in
// ones. The loop, the file tools, the permission rules and the provider
// dialects are the same code the native binary runs.
//
// The module waits on the network and on tool handlers through JavaScript
// Promise Integration (`WebAssembly.Suspending` and `WebAssembly.promising`).
// Current Chrome, Edge, Firefox and Safari ship it; Node 24 has it behind
// `--experimental-wasm-jspi`.

import { createHarness, supported, WORKSPACE_ROOT } from './harness.js';

export { createHarness, supported, WORKSPACE_ROOT };

const DIALECTS = new Set(['chat_completions', 'anthropic', 'responses', 'gemini']);
const TOOL_NAME = /^[A-Za-z0-9_-]{1,64}$/;

/** The module that ships beside this file. */
export const DEFAULT_WASM = new URL('./rune.wasm', import.meta.url);

function checkTools(tools) {
  if (!Array.isArray(tools)) throw new TypeError('tools must be an array');
  const seen = new Set();
  return tools.map((tool, index) => {
    const where = `tools[${index}]`;
    if (!tool || typeof tool !== 'object') throw new TypeError(`${where} must be an object`);
    const { name, description, inputSchema, readOnly = false, handler } = tool;
    if (typeof name !== 'string' || !TOOL_NAME.test(name)) {
      throw new TypeError(`${where}.name ${JSON.stringify(name)} must be 1 to 64 letters, digits, _ or -`);
    }
    if (seen.has(name)) throw new TypeError(`${where}.name ${name} is defined twice`);
    seen.add(name);
    if (typeof description !== 'string' || !description.trim()) {
      throw new TypeError(`${where}.description must be a non-empty string`);
    }
    if (inputSchema !== undefined && (inputSchema === null || inputSchema.type !== 'object')) {
      throw new TypeError(`${where}.inputSchema must be a JSON schema of type object`);
    }
    if (typeof readOnly !== 'boolean') throw new TypeError(`${where}.readOnly must be a boolean`);
    if (typeof handler !== 'function') throw new TypeError(`${where}.handler must be a function`);
    const definition = { name, description, readOnly };
    if (inputSchema !== undefined) definition.inputSchema = inputSchema;
    return { definition, handler };
  });
}

function checkModel(model) {
  if (!model || typeof model !== 'object') throw new TypeError('model must be an object');
  const { id, baseUrl, dialect = 'chat_completions', apiKey = '', headers = {} } = model;
  if (typeof id !== 'string' || !id) throw new TypeError('model.id must be a non-empty string');
  if (typeof baseUrl !== 'string' || !baseUrl) throw new TypeError('model.baseUrl must be a non-empty string');
  if (!DIALECTS.has(dialect)) {
    throw new TypeError(`model.dialect must be one of ${[...DIALECTS].join(', ')}`);
  }
  if (typeof apiKey !== 'string') throw new TypeError('model.apiKey must be a string');
  const pairs = Array.isArray(headers) ? headers : Object.entries(headers);
  return { dialect, base_url: baseUrl, model: id, api_key: apiKey, headers: pairs.map(([k, v]) => [String(k), String(v)]) };
}

// Adapts a WHATWG fetch to the harness's transport: the request the harness
// built goes out as is, and the body comes back chunk by chunk, so the
// harness's own stream reducer reads the reply at the pace it arrives.
function transportOver(fetchFn, signal) {
  return async (request) => {
    const response = await fetchFn(request.url, {
      method: request.method,
      headers: request.headers,
      body: request.method === 'GET' ? undefined : request.body,
      signal: signal(),
    });
    const empty = { read: async () => ({ done: true }), cancel: async () => {} };
    return {
      status: response.status,
      contentType: response.headers.get('content-type') || '',
      retryAfter: response.headers.get('retry-after'),
      body: response.body ? response.body.getReader() : empty,
    };
  };
}

/**
 * Loads the harness and starts a conversation.
 *
 * Resolves once the module is instantiated and the session configured, and
 * rejects with the harness's reason when the configuration is refused.
 */
export async function createAgent(options = {}) {
  const {
    fetch: fetchFn,
    files = {},
    tools = [],
    model,
    instructions,
    wasm = DEFAULT_WASM,
    maxSteps,
    onAsk,
    onLog,
  } = options;
  if (typeof fetchFn !== 'function') throw new TypeError('fetch must be a function');
  if (!files || typeof files !== 'object') throw new TypeError('files must be an object of path to text');
  for (const [path, text] of Object.entries(files)) {
    if (typeof text !== 'string') throw new TypeError(`files[${JSON.stringify(path)}] must be a string`);
  }
  if (instructions !== undefined && typeof instructions !== 'string') {
    throw new TypeError('instructions must be a string');
  }
  if (maxSteps !== undefined && !(Number.isSafeInteger(maxSteps) && maxSteps > 0)) {
    throw new TypeError('maxSteps must be a positive integer');
  }
  const endpoint = checkModel(model);
  const offered = checkTools(tools);
  const handlers = new Map(offered.map(({ definition, handler }) => [definition.name, handler]));
  if (!supported()) {
    throw new Error(
      'this runtime cannot suspend WebAssembly on a promise (JSPI); use a current browser, '
      + 'or Node 24 with --experimental-wasm-jspi',
    );
  }

  // Events go to the prompt that is running; between prompts they are kept,
  // so a refused configuration can say why.
  let listener = null;
  let outside = [];
  let controller = null;
  const harness = await createHarness({
    wasm,
    files,
    transport: transportOver(fetchFn, () => controller?.signal),
    onEvent(event) {
      if (listener) listener(event);
      else outside.push(event);
    },
    onAsk,
    onLog,
    async onTool(name, args) {
      const handler = handlers.get(name);
      if (!handler) return { text: `no tool named ${name}`, is_error: true };
      try {
        const value = await handler(args ?? {});
        const text = typeof value === 'string' ? value : JSON.stringify(value) ?? String(value);
        return { text, is_error: false };
      } catch (err) {
        return { text: err && err.message ? err.message : String(err), is_error: true };
      }
    },
  });

  const config = { ...endpoint, workspace: WORKSPACE_ROOT, tools: offered.map(({ definition }) => definition) };
  if (instructions !== undefined) config.instructions = instructions;
  if (maxSteps !== undefined) config.max_steps = maxSteps;
  if (!harness.configure(config)) {
    const error = outside.find((event) => event.kind === 'error');
    throw new Error(error ? error.message : 'the harness refused the configuration');
  }
  outside = [];

  let running = false;
  return {
    /**
     * Runs one prompt to the end of its turn. `onEvent` receives each event
     * as the harness reports it; the result gathers them.
     */
    async prompt(text, onEvent) {
      if (typeof text !== 'string') throw new TypeError('prompt text must be a string');
      if (running) throw new Error('a turn is already running; cancel it or wait for it to finish');
      running = true;
      controller = typeof AbortController === 'function' ? new AbortController() : null;
      const events = [];
      let output = '';
      listener = (event) => {
        events.push(event);
        if (event.kind === 'text') output += event.delta;
        // A restarted step drops what the failed attempt streamed.
        if (event.kind === 'restarted') output = '';
        if (onEvent) {
          try { onEvent(event); } catch (err) { console.error(err); }
        }
      };
      try {
        const completed = await harness.prompt(text);
        const finished = events.findLast((event) => event.kind === 'finished');
        const error = events.findLast((event) => event.kind === 'error');
        return {
          completed: completed && Boolean(finished?.completed),
          reason: finished ? finished.reason : 'error',
          text: output,
          steps: finished ? finished.steps : 0,
          usage: finished
            ? { inputTokens: finished.input_tokens, outputTokens: finished.output_tokens }
            : null,
          error: error ? { code: error.code, message: error.message, hint: error.hint ?? null } : null,
          events,
        };
      } finally {
        listener = null;
        controller = null;
        running = false;
      }
    },
    /** The workspace files as they are now, path to text. */
    files() {
      return harness.files();
    },
    /** Stops the running turn and the request it is waiting on. */
    cancel() {
      harness.cancel();
      controller?.abort();
    },
    /** Queues a message for the running turn. Returns false when it could not be queued. */
    steer(text) {
      return harness.steer(String(text));
    },
    /** Forgets the conversation, keeping the files and the configuration. */
    reset() {
      harness.reset();
    },
  };
}
