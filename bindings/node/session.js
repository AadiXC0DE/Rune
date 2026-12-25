// Sessions over `rune rpc`: newline-delimited JSON-RPC on the child's stdio.

import { spawn } from "node:child_process";
import { resolve as resolvePath } from "node:path";

import { RuneError, checkFolder } from "./errors.js";
import { resolveBinary } from "./index.js";

const PROTOCOL_VERSION = 1;
/** The largest message Rune reads, in bytes. */
const MAX_MESSAGE = 8 * 1024 * 1024;
/** How many notices are kept for the next turn of a session; the oldest go first. */
const KEPT_NOTICES = 64;
const TOOL_NAME = /^[A-Za-z0-9_-]{1,64}$/;

const KINDS = {
  agent_message_chunk: "text",
  agent_thought_chunk: "thought",
  tool_call: "tool_call",
  tool_call_update: "tool_update",
  plan: "plan",
  usage_update: "usage",
  current_mode_update: "mode",
  notice: "notice",
};

/** An error Rune answered a request with. */
export class RuneRequestError extends RuneError {
  constructor(message, code, data) {
    super("REQUEST", message);
    this.name = "RuneRequestError";
    this.rpcCode = code;
    this.data = data;
  }
}

/**
 * Checks a tool definition and returns it, so a mistake fails where it is
 * written rather than when the model calls the tool.
 */
export function tool(definition) {
  const { name, description, execute } = definition ?? {};
  if (typeof name !== "string" || !TOOL_NAME.test(name)) {
    throw new TypeError(`tool name ${JSON.stringify(name)} must be 1 to 64 letters, digits, _ or -`);
  }
  if (typeof description !== "string" || description.trim() === "") {
    throw new TypeError(`tool ${name} needs a description`);
  }
  if (typeof execute !== "function") {
    throw new TypeError(`tool ${name} needs an execute function`);
  }
  const parameters = definition.parameters ?? { type: "object", properties: {} };
  if (parameters?.type !== "object") {
    throw new TypeError(`tool ${name} parameters must be a JSON schema of type object`);
  }
  return {
    name,
    description: description.trim(),
    parameters,
    readOnly: Boolean(definition.readOnly),
    requiresApproval: Boolean(definition.requiresApproval),
    execute,
  };
}

/**
 * Starts `rune rpc` and initializes it. Close it when done.
 *
 * @param {{bin?: string, cwd?: string, env?: Record<string,string>, args?: string[], timeoutMs?: number}} [options]
 */
export async function createRune(options = {}) {
  const rune = new RuneProcess(options);
  try {
    await rune.initialize();
  } catch (error) {
    await rune.close();
    throw error;
  }
  return rune;
}

class RuneProcess {
  constructor(options) {
    this.timeoutMs = options.timeoutMs ?? 30_000;
    this.nextId = 1;
    this.pending = new Map();
    this.sessions = new Map();
    // Notices about a session that came before the answer that names it.
    this.early = new Map();
    // What Rune asked of this program and waits for, by the id of the request.
    this.asked = new Map();
    this.stderr = "";
    this.closed = false;
    // Why the program is gone, once it is: nothing sent to it is answered.
    this.failure = null;
    checkFolder(options.cwd);
    const bin = resolveBinary({ bin: options.bin, cwd: options.cwd });
    this.child = spawn(bin, [...(options.args ?? []), "rpc"], {
      cwd: options.cwd,
      env: options.env ?? process.env,
      stdio: ["pipe", "pipe", "pipe"],
      windowsHide: true,
    });
    this.child.stdin.on("error", () => {});
    this.child.stderr.setEncoding("utf8");
    this.child.stderr.on("data", (chunk) => {
      this.stderr += chunk;
    });
    let buffered = "";
    this.child.stdout.setEncoding("utf8");
    this.child.stdout.on("data", (chunk) => {
      buffered += chunk;
      let newline = buffered.indexOf("\n");
      while (newline >= 0) {
        const line = buffered.slice(0, newline).trim();
        buffered = buffered.slice(newline + 1);
        if (line) this.dispatch(line);
        newline = buffered.indexOf("\n");
      }
    });
    this.exited = new Promise((resolveExit) => {
      this.child.on("close", (code, signal) => {
        const said = this.stderr.trim();
        this.fail(new RuneRequestError(`rune exited (${signal ?? code})${said && `: ${said}`}`, -32000));
        resolveExit(code);
      });
    });
    this.child.on("error", (error) => this.fail(error));
  }

  /** Lets everyone who waits know that the program is gone. */
  fail(error) {
    this.failure ??= error;
    for (const waiter of this.pending.values()) waiter.reject(error);
    this.pending.clear();
    for (const session of this.sessions.values()) session.ended(error);
  }

  async initialize() {
    this.info = await this.request("initialize", {
      protocolVersion: PROTOCOL_VERSION,
      clientCapabilities: { session: { notices: {} } },
      clientInfo: { name: "rune-node", version: "0.1.18" },
    });
  }

  /**
   * Opens a session in `cwd`, offering `tools` to the model and answering
   * approvals with `approve`; without `approve` every such call is refused.
   */
  async session(options = {}) {
    const tools = (options.tools ?? []).map((definition) => tool(definition));
    const params = { mcpServers: options.mcpServers ?? [] };
    if (options.cwd) params.cwd = resolvePath(options.cwd);
    if (tools.length) {
      params._meta = {
        rune: {
          tools: tools.map(({ name, description, parameters, readOnly, requiresApproval }) => ({
            name,
            description,
            inputSchema: parameters,
            readOnly,
            requiresApproval,
          })),
        },
      };
    }
    const result = await this.request("session/new", params);
    return this.add(new Session(this, result.sessionId, tools, options.approve));
  }

  /** Takes in a session that was just opened, with what was said of it before. */
  add(session) {
    session.unheard = this.early.get(session.id) ?? [];
    this.early.delete(session.id);
    this.sessions.set(session.id, session);
    return session;
  }

  request(method, params, timeoutMs = this.timeoutMs) {
    if (this.closed) return Promise.reject(new RuneError("CLOSED", "this rune process is closed"));
    if (this.failure) return Promise.reject(this.failure);
    const id = this.nextId++;
    const line = JSON.stringify({ jsonrpc: "2.0", id, method, params });
    const excess = tooLarge(line);
    if (excess) return Promise.reject(new RuneError("TOO_LARGE", excess));
    return new Promise((resolveRequest, rejectRequest) => {
      const timer =
        timeoutMs > 0
          ? setTimeout(() => {
              this.pending.delete(id);
              rejectRequest(new RuneError("TIMEOUT", `rune did not answer ${method} in time`));
            }, timeoutMs)
          : null;
      this.pending.set(id, {
        resolve: (value) => {
          if (timer) clearTimeout(timer);
          resolveRequest(value);
        },
        reject: (error) => {
          if (timer) clearTimeout(timer);
          rejectRequest(error);
        },
      });
      this.write(line);
    });
  }

  notify(method, params) {
    this.write(JSON.stringify({ jsonrpc: "2.0", method, params }));
  }

  write(line) {
    if (this.closed || !this.child.stdin.writable) return;
    this.child.stdin.write(`${line}\n`);
  }

  dispatch(line) {
    let frame;
    try {
      frame = JSON.parse(line);
    } catch {
      return;
    }
    if (frame.method === undefined) {
      const waiter = this.pending.get(frame.id);
      if (!waiter) return;
      this.pending.delete(frame.id);
      if (frame.error) {
        waiter.reject(new RuneRequestError(frame.error.message ?? "rune reported an error", frame.error.code, frame.error.data));
      } else {
        waiter.resolve(frame.result);
      }
      return;
    }
    const params = frame.params ?? {};
    if (frame.id !== undefined) {
      this.answer(frame.id, frame.method, params);
      return;
    }
    if (frame.method === "$/cancel_request") {
      this.asked.get(params.requestId)?.abort();
      return;
    }
    if (frame.method === "session/update") {
      const session = this.sessions.get(params.sessionId);
      const update = params.update ?? {};
      const event = { kind: KINDS[update.sessionUpdate] ?? "other", data: update };
      if (session) {
        session.event(event);
      } else if (event.kind === "notice") {
        const early = this.early.get(params.sessionId) ?? [];
        this.early.set(params.sessionId, early);
        keep(early, event);
      }
    }
  }

  async answer(id, method, params) {
    let line;
    const controller = new AbortController();
    this.asked.set(id, controller);
    try {
      const session = this.sessions.get(params.sessionId);
      let result;
      if (method === "_rune/tool/call") {
        if (!session) throw new Error("the call names no session this program opened");
        result = await session.runTool(params.name, params.arguments ?? {}, controller.signal);
      } else if (method === "session/request_permission") {
        result = session
          ? await session.permission(params)
          : { outcome: { outcome: "selected", optionId: "reject_once" } };
      } else {
        throw new Error(`this program does not handle ${method}`);
      }
      line = JSON.stringify({ jsonrpc: "2.0", id, result });
      const excess = tooLarge(line);
      if (excess) {
        const failure = failed(`the tool returned too much: ${excess}; ask it for less`);
        line = JSON.stringify({ jsonrpc: "2.0", id, result: failure });
      }
    } catch (error) {
      const said = { code: -32603, message: String(error?.message ?? error) };
      line = JSON.stringify({ jsonrpc: "2.0", id, error: said });
    } finally {
      this.asked.delete(id);
    }
    this.write(line);
  }

  /** Ends the process and every session it holds. */
  async close() {
    if (this.closed) return;
    this.closed = true;
    this.child.stdin.end();
    const timer = setTimeout(() => this.child.kill(), 10_000);
    await this.exited;
    clearTimeout(timer);
  }
}

/** Keeps a notice for the next turn. */
function keep(notices, event) {
  notices.push(event);
  if (notices.length > KEPT_NOTICES) notices.shift();
}

/** Says that a message is one Rune would not read, or nothing. */
function tooLarge(line) {
  const size = Buffer.byteLength(line);
  if (size <= MAX_MESSAGE) return undefined;
  return `the message holds ${size} bytes, and Rune takes at most ${MAX_MESSAGE}`;
}

/** What a call that failed is answered with. */
function failed(text) {
  return { content: [{ type: "text", text }], isError: true };
}

class Session {
  constructor(rune, id, tools, approve) {
    this.rune = rune;
    this.id = id;
    this.tools = new Map(tools.map((definition) => [definition.name, definition]));
    this.approve = approve;
    this.listener = null;
    this.turn = Promise.resolve();
    // Notices that came while no turn ran.
    this.unheard = [];
  }

  event(event) {
    if (this.listener) this.listener(event);
    else if (event.kind === "notice") keep(this.unheard, event);
  }

  ended(error) {
    this.onEnded?.(error);
  }

  /** Sends a prompt and resolves with the turn's result once it ends. */
  async prompt(text, options = {}) {
    let result;
    for await (const item of this.stream(text)) {
      if (item.stopReason !== undefined) result = item;
      else options.onEvent?.(item);
    }
    return result;
  }

  /**
   * Sends a prompt and yields each event as it happens, then the result
   * (`{stopReason, text, events, toolCalls, usage, verification,
   * verificationFacts}`). One turn runs at a time. Leaving the loop before the
   * result stops the turn. A `notice` that came while no turn ran, such as one
   * about the opening of the session, is the first thing the next turn yields.
   */
  async *stream(text) {
    const previous = this.turn;
    let release;
    this.turn = new Promise((resolveTurn) => {
      release = resolveTurn;
    });
    await previous;
    const queue = [];
    let wake = null;
    const push = (item) => {
      queue.push(item);
      wake?.();
    };
    for (const event of this.unheard.splice(0)) push({ event });
    this.listener = (event) => push({ event });
    this.onEnded = (error) => push({ error });
    let answered = false;
    // Whether the program took all the turn had to say, up to its result.
    let heard = false;
    const settle = (item) => {
      answered = true;
      push(item);
    };
    const reply = this.rune
      .request("session/prompt", { sessionId: this.id, prompt: [{ type: "text", text }] }, 0)
      .then((outcome) => settle({ outcome }), (error) => settle({ error }));
    const events = [];
    try {
      while (true) {
        if (queue.length === 0) {
          await new Promise((resolveWake) => {
            wake = resolveWake;
          });
          wake = null;
          continue;
        }
        const item = queue.shift();
        if (item.event) {
          events.push(item.event);
          yield item.event;
          continue;
        }
        if (item.error) throw item.error;
        heard = true;
        const outcome = item.outcome ?? {};
        const proof = outcome._meta?.rune ?? {};
        const textParts = events.filter((event) => event.kind === "text").map((event) => event.data?.content?.text ?? "");
        yield {
          stopReason: outcome.stopReason ?? "",
          text: textParts.join(""),
          events,
          toolCalls: events.filter((event) => event.kind === "tool_call").map((event) => event.data),
          usage: outcome.usage,
          verification: proof.verification,
          verificationFacts: proof.verification_facts,
        };
        return;
      }
    } finally {
      this.onEnded = null;
      if (!answered) this.cancel();
      await reply;
      this.listener = null;
      // What came behind the result is for the next turn. The rest of a turn that was
      // left is of no use to it.
      const behind = heard ? queue.splice(0) : [];
      for (const { event } of behind) if (event?.kind === "notice") keep(this.unheard, event);
      release();
    }
  }

  /** Hands text to the running turn at its next step; rejects when none runs. */
  steer(text) {
    return this.rune.request("_rune/session/steer", { sessionId: this.id, text });
  }

  /** Stops the running turn; its prompt resolves with stopReason `cancelled`. */
  cancel() {
    this.rune.notify("session/cancel", { sessionId: this.id });
  }

  /** The model, mode, message count, token use and whether a turn runs. */
  state() {
    return this.rune.request("_rune/session/state", { sessionId: this.id });
  }

  /** A new session that starts from a copy of this conversation. */
  async fork() {
    const result = await this.rune.request("_rune/session/fork", { sessionId: this.id });
    return this.rune.add(new Session(this.rune, result.sessionId, [...this.tools.values()], this.approve));
  }

  /** Switches the permission mode: `ask`, `auto`, `full_access` or `plan`. */
  setMode(mode) {
    return this.rune.request("session/set_mode", { sessionId: this.id, modeId: mode });
  }

  /** Closes the session; its saved record stays. */
  async close() {
    await this.rune.request("session/close", { sessionId: this.id });
    this.rune.sessions.delete(this.id);
  }

  async runTool(name, args, signal) {
    const definition = this.tools.get(name);
    if (!definition) {
      return failed(`no tool named ${name}`);
    }
    try {
      const value = await definition.execute(args, { signal });
      const text = typeof value === "string" ? value : JSON.stringify(value) ?? String(value);
      return { content: [{ type: "text", text }], isError: false };
    } catch (error) {
      return failed(String(error?.message ?? error));
    }
  }

  async permission(params) {
    const call = params.toolCall ?? {};
    let answer = false;
    try {
      answer = await this.approve?.({
        sessionId: this.id,
        tool: String(call.name ?? ""),
        title: String(call.title ?? ""),
        arguments: call.rawInput ?? {},
      });
    } catch (error) {
      // Thrown where the prompt was sent, and the turn is stopped.
      this.ended(error);
      return { outcome: { outcome: "cancelled" } };
    }
    const option =
      answer === true || answer === "once"
        ? "allow_once"
        : answer === "always"
          ? "allow_always"
          : "reject_once";
    return { outcome: { outcome: "selected", optionId: option } };
  }
}
