// A harness adapter (specification `harness-v1`) that drives `rune acp`.
//
// The binary owns the model, the credentials and the conversation; this module
// starts it, speaks the Agent Client Protocol to it over standard input and
// output, and translates in both directions: session updates become harness
// stream parts, permission requests become tool approval requests, and calls
// to tools the app defines become host tool calls the app answers.

import { readFileSync } from "node:fs";
import { isAbsolute, relative, resolve as resolvePath } from "node:path";

import { Connection, RuneAcpError, resolveRuneBinary, startHostProcess, startSandboxProcess } from "./connection.js";

export { RuneAcpError, resolveRuneBinary };

/** This package's version, sent as the client version in `initialize`. */
const VERSION = JSON.parse(readFileSync(new URL("./package.json", import.meta.url), "utf8")).version;

/** The identifier used in harness metadata and lifecycle state. */
export const HARNESS_ID = "rune";

const PROTOCOL_VERSION = 1;
const TOOL_NAME = /^[A-Za-z0-9_-]{1,64}$/;

/** Rune's permission mode for each harness permission mode. */
const MODE_FOR_PERMISSION = {
  "allow-reads": "ask",
  "allow-edits": "ask",
  "allow-all": "full_access",
};

/** Harness finish reasons for the protocol's stop reasons. */
const FINISH_FOR_STOP = {
  end_turn: "stop",
  max_tokens: "length",
  max_turn_requests: "other",
  refusal: "content-filter",
  cancelled: "other",
};

/** Live sessions with a suspended turn, so a continuation in this process can reattach. */
const suspended = new Map();

/**
 * Creates the adapter. Pass it as `harness` to the SDK's `HarnessAgent`.
 *
 * @param {import("./index.d.ts").RuneHarnessSettings} [settings]
 * @returns {import("./index.d.ts").RuneHarness}
 */
export function createRune(settings = {}) {
  if (settings === null || typeof settings !== "object") {
    throw new TypeError("the settings must be an object");
  }
  const where = settings.runIn ?? "host";
  if (where !== "host" && where !== "sandbox") {
    throw new TypeError("runIn must be `host` or `sandbox`");
  }
  if (settings.args !== undefined && (!Array.isArray(settings.args) || settings.args.some((arg) => typeof arg !== "string"))) {
    throw new TypeError("args must be an array of strings");
  }
  return {
    specificationVersion: "harness-v1",
    harnessId: HARNESS_ID,
    // Rune's own tools reach the stream as dynamic, provider-executed calls,
    // which the framework accepts without a static definition.
    builtinTools: {},
    supportsBuiltinToolApprovals: true,
    supportsBuiltinToolFiltering: false,
    doStart: (options) => RuneSession.start(settings, options),
  };
}

/** The adapter with default settings. */
export const rune = createRune();

class RuneSession {
  static async start(settings, options) {
    const state = options.continueFrom ?? options.resumeFrom?.continueFrom ?? options.resumeFrom;
    if (state !== undefined && state.harnessId !== HARNESS_ID) {
      throw new RuneAcpError(`the lifecycle state belongs to harness \`${state.harnessId}\`, not \`${HARNESS_ID}\``);
    }
    const live = options.continueFrom === undefined ? undefined : suspended.get(options.sessionId);
    if (live !== undefined && !live.ended) {
      suspended.delete(options.sessionId);
      return live;
    }
    const session = new RuneSession(settings, options, state?.data ?? null);
    await session.open(options.abortSignal);
    return session;
  }

  constructor(settings, options, data) {
    this.settings = settings;
    this.sessionId = options.sessionId;
    this.isResume = options.resumeFrom !== undefined || options.continueFrom !== undefined;
    this.permissionMode = options.permissionMode;
    this.sandboxSession = options.sandboxSession;
    this.cwd = settings.cwd === undefined ? options.sessionWorkDir : resolvePath(settings.cwd);
    this.requestTimeoutMs = settings.requestTimeoutMs ?? 30_000;
    this.runeSessionId = typeof data?.runeSessionId === "string" ? data.runeSessionId : null;
    this.opened = false;
    this.toolKey = null;
    this.appliedModel = null;
    this.appliedPreface = null;
    this.usage = null;
    this.modelId = null;
    this.turn = null;
    this.ended = false;
    this.connection = null;
    this.extensions = {};
  }

  async open(abortSignal) {
    const env = processEnv(this.settings);
    const args = this.settings.args ?? [];
    let handle;
    if ((this.settings.runIn ?? "host") === "sandbox") {
      if (this.sandboxSession === undefined) {
        throw new RuneAcpError("runIn `sandbox` needs the sandbox session the framework passes to doStart");
      }
      handle = await startSandboxProcess({
        sandboxSession: this.sandboxSession,
        command: this.settings.bin ?? "rune",
        args,
        cwd: this.cwd,
        env: limitsEnv(this.settings, { ...(this.settings.env ?? {}) }),
        abortSignal,
      });
    } else {
      const bin = resolveRuneBinary(this.settings.bin, env);
      handle = startHostProcess({ bin, args, cwd: this.cwd, env });
    }
    this.connection = new Connection(handle, {
      onRequest: (method, params) => this.answer(method, params),
      onNotification: (method, params) => this.notified(method, params),
      onClose: (error) => this.closed(error),
    });
    const abort = () => this.connection.close(0);
    abortSignal?.addEventListener("abort", abort, { once: true });
    try {
      abortSignal?.throwIfAborted();
      const info = await this.connection.request(
        "initialize",
        {
          protocolVersion: PROTOCOL_VERSION,
          // Kept apart from the answer: these arrive as `raw` parts.
          clientCapabilities: { session: { notices: {} } },
          clientInfo: { name: "rune-ai-sdk", version: VERSION },
        },
        this.requestTimeoutMs,
      );
      this.extensions = info?._meta?.rune ?? {};
    } catch (error) {
      await this.connection.close(0);
      throw abortSignal?.aborted ? (abortSignal.reason ?? error) : error;
    } finally {
      abortSignal?.removeEventListener("abort", abort);
    }
  }

  // Session lifecycle ------------------------------------------------------

  /** Opens the protocol session on the first turn, or reopens it when the tools change. */
  async prepare(settings) {
    const tools = hostTools(settings.tools ?? []);
    const key = JSON.stringify(tools);
    if (tools.length > 0 && !this.extensions.tools) {
      throw await unsupported("this rune binary does not accept tools defined by the app; update rune");
    }
    if (!this.opened || key !== this.toolKey) {
      const params = { cwd: this.cwd, mcpServers: [] };
      if (tools.length > 0) params._meta = { rune: { tools } };
      if (this.runeSessionId === null) {
        const result = await this.request("session/new", params);
        this.runeSessionId = result.sessionId;
      } else {
        await this.request("session/resume", { ...params, sessionId: this.runeSessionId });
      }
      this.opened = true;
      this.toolKey = key;
      this.appliedModel = null;
      const mode = MODE_FOR_PERMISSION[this.permissionMode];
      if (mode !== undefined) {
        await this.request("session/set_mode", { sessionId: this.runeSessionId, modeId: mode });
      }
    }
    if (settings.model !== undefined && settings.model !== this.appliedModel) {
      await this.request("session/set_config_option", {
        sessionId: this.runeSessionId,
        configId: "model",
        value: settings.model,
      });
      this.appliedModel = settings.model;
      this.usage = null;
    }
    if (this.usage === null) await this.readState();
  }

  async readState() {
    if (!this.extensions.state) return null;
    try {
      const state = await this.request("_rune/session/state", { sessionId: this.runeSessionId });
      this.modelId = typeof state?.model === "string" ? state.model : this.modelId;
      const used = {
        input: Number(state?.usage?.inputTokens ?? 0),
        output: Number(state?.usage?.outputTokens ?? 0),
      };
      const previous = this.usage;
      this.usage = used;
      return previous === null ? null : { input: used.input - previous.input, output: used.output - previous.output };
    } catch {
      return null;
    }
  }

  request(method, params) {
    return this.connection.request(method, params, this.requestTimeoutMs);
  }

  state(type) {
    return {
      type,
      harnessId: HARNESS_ID,
      specificationVersion: "harness-v1",
      data: { runeSessionId: this.runeSessionId, cwd: this.cwd },
    };
  }

  // Turns ------------------------------------------------------------------

  async doPromptTurn(options) {
    this.requireOpen();
    if (this.turn !== null && !this.turn.finished) {
      throw new RuneAcpError("a turn is already running in this session");
    }
    if (options.responseFormat?.type === "json") {
      throw await unsupported("rune does not produce structured output through this adapter");
    }
    await this.prepare(options);
    const blocks = this.preface(options);
    blocks.push(...promptBlocks(options.prompt));
    return this.run(blocks, options);
  }

  async doContinueTurn(options) {
    this.requireOpen();
    if (this.turn !== null && (!this.turn.finished || this.turn.buffer.length > 0)) {
      const turn = this.turn;
      const control = turn.attach(options.emit, this.modelId);
      this.watchAbort(turn, options.abortSignal);
      return control;
    }
    // The turn did not survive the process that ran it, so it is run again
    // from the saved conversation: lossy, as the contract allows.
    await this.prepare(options);
    const blocks = this.preface(options);
    blocks.push({ type: "text", text: "Continue the task you were working on when you were interrupted." });
    return this.run(blocks, options);
  }

  run(blocks, options) {
    const turn = new Turn(this);
    this.turn = turn;
    const control = turn.attach(options.emit, this.modelId);
    this.watchAbort(turn, options.abortSignal);
    this.connection.request("session/prompt", { sessionId: this.runeSessionId, prompt: blocks }).then(
      async (result) => {
        const stop = typeof result?.stopReason === "string" ? result.stopReason : "end_turn";
        const used = await this.readState();
        if (turn.abortReason !== undefined) {
          turn.finish(turn.abortReason);
          return;
        }
        turn.complete(stop, used);
      },
      (error) => turn.finish(turn.abortReason ?? error),
    );
    return control;
  }

  watchAbort(turn, signal) {
    if (signal === undefined) return;
    const abort = () => this.cancelTurn(turn, signal.reason ?? new RuneAcpError("the turn was aborted", { code: "ABORTED" }));
    if (signal.aborted) abort();
    else signal.addEventListener("abort", abort, { once: true });
  }

  cancelTurn(turn, reason) {
    if (turn.finished || turn.abortReason !== undefined) return;
    turn.abortReason = reason;
    turn.rejectPending();
    this.connection.notify("session/cancel", { sessionId: this.runeSessionId });
    // A process that does not stop the turn is ended instead.
    const timer = setTimeout(() => {
      if (!turn.finished) this.connection.close(0);
    }, 10_000);
    timer.unref?.();
  }

  /** Instructions and skills, sent ahead of the prompt whenever they change. */
  preface(settings) {
    const parts = [];
    if (settings.instructions) parts.push(`Instructions from the app:\n\n${settings.instructions}`);
    for (const skill of settings.skills ?? []) {
      const files = (skill.files ?? []).map((file) => `\n\n--- ${file.path} ---\n${file.content}`).join("");
      parts.push(`Skill \`${skill.name}\`: ${skill.description}\n\n${skill.content}${files}`);
    }
    const text = parts.join("\n\n");
    if (text === "" || text === this.appliedPreface) return [];
    this.appliedPreface = text;
    return [{ type: "text", text }];
  }

  // Requests from rune -------------------------------------------------------

  async answer(method, params) {
    const turn = this.turn;
    if (method === "session/request_permission") {
      if (turn === null || turn.finished || turn.abortReason !== undefined) {
        return { outcome: { outcome: "cancelled" } };
      }
      return turn.permission(params);
    }
    if (method === this.extensions.toolCallMethod || method === "_rune/tool/call") {
      if (turn === null || turn.finished || turn.abortReason !== undefined) {
        return { content: [{ type: "text", text: "the turn was cancelled" }], isError: true };
      }
      return turn.hostToolCall(params);
    }
    const error = new Error(`this client does not handle ${method}`);
    error.rpcCode = -32601;
    throw error;
  }

  notified(method, params) {
    if (method !== "session/update" || params.sessionId !== this.runeSessionId) return;
    const turn = this.turn;
    if (turn === null || turn.finished) return;
    turn.update(params.update ?? {});
  }

  closed(error) {
    this.ended = true;
    suspended.delete(this.sessionId);
    if (this.turn !== null && !this.turn.finished) this.turn.finish(this.turn.abortReason ?? error);
  }

  requireOpen() {
    if (this.ended || this.connection === null || this.connection.closed) {
      throw new RuneAcpError("this session has ended", { code: "CLOSED" });
    }
  }

  // Lifecycle methods --------------------------------------------------------

  async doCompact() {
    throw await unsupported("rune compacts on its own; this adapter has no manual compaction");
  }

  async doSuspendTurn() {
    const turn = this.turn;
    if (turn !== null) turn.suspend();
    if (!this.ended) suspended.set(this.sessionId, this);
    return this.state("continue-turn");
  }

  async doDetach() {
    return this.stopProcess();
  }

  async doStop() {
    return this.stopProcess();
  }

  async doDestroy() {
    if (this.ended) return;
    if (this.opened) {
      await this.request("session/close", { sessionId: this.runeSessionId }).catch(() => {});
    }
    await this.end();
  }

  /** Rune keeps the conversation on disk, so stopping the process loses nothing a resume needs. */
  async stopProcess() {
    const state = this.state("resume-session");
    if (this.turn !== null && !this.turn.finished) {
      this.cancelTurn(this.turn, new RuneAcpError("the session was stopped", { code: "STOPPED" }));
    }
    await this.end();
    return state;
  }

  async end() {
    suspended.delete(this.sessionId);
    if (this.connection !== null) await this.connection.close();
    this.ended = true;
  }
}

/**
 * One prompt turn. Events go to the attached `emit`; while the turn waits for
 * the app (an approval, a tool result) or is suspended, they are held and
 * delivered to whichever control the framework continues with.
 */
class Turn {
  constructor(session) {
    this.session = session;
    this.sink = null;
    this.parked = false;
    this.suspended = false;
    this.buffer = [];
    this.finished = false;
    this.outcome = null;
    this.abortReason = undefined;
    this.text = null;
    this.reasoning = null;
    this.nextBlock = 0;
    this.calls = new Map();
    this.hostCalls = new Map();
    this.announcedHostCalls = [];
    this.approvals = new Map();
    this.approvedGates = new Map();
    this.deniedGates = 0;
    this.nextApproval = 0;
    // Set while the last step ended waiting for the app; a continuation then
    // starts by closing that step, as a replay from the runtime would.
    this.awaitingApp = false;
  }

  /** Binds a new control to this turn; a previous control finishes cleanly. */
  attach(emit, modelId) {
    const previous = this.sink;
    let resolveDone;
    let rejectDone;
    const done = new Promise((resolveTurn, rejectTurn) => {
      resolveDone = resolveTurn;
      rejectDone = rejectTurn;
    });
    // The framework observes `done`; an unobserved failure must not crash the host.
    done.catch(() => {});
    const resumed = this.awaitingApp && (previous !== null || this.suspended);
    this.sink = { emit, resolve: resolveDone, reject: rejectDone };
    this.suspended = false;
    previous?.resolve();
    this.parked = false;
    this.deliver({ type: "stream-start", ...(modelId ? { modelId } : {}) }, true);
    if (resumed) {
      this.awaitingApp = false;
      this.deliver({ type: "finish-step", finishReason: { unified: "tool-calls", raw: undefined }, usage: usage(null) }, true);
    }
    this.flush();
    return {
      done,
      submitToolResult: (input) => this.submitToolResult(input),
      submitToolApproval: (input) => this.submitToolApproval(input),
      submitUserMessage: (text) => this.steer(text),
    };
  }

  deliver(part, direct = false) {
    if (direct && this.sink !== null) {
      this.sink.emit(part);
      return;
    }
    if (this.sink !== null && !this.parked) this.sink.emit(part);
    else this.buffer.push(part);
  }

  flush() {
    if (this.sink === null || this.parked) return;
    const held = this.buffer.splice(0);
    for (const part of held) this.sink.emit(part);
    if (this.finished) this.settle();
  }

  settle() {
    const sink = this.sink;
    if (sink === null || this.parked) return;
    if (this.outcome === true) sink.resolve();
    else sink.reject(this.outcome);
  }

  /** Stops delivery until the app answers or the framework continues the turn. */
  park() {
    this.parked = true;
  }

  unpark() {
    if (this.approvals.size > 0 || [...this.hostCalls.values()].some((call) => call.waiting)) return;
    this.parked = false;
    this.flush();
  }

  suspend() {
    const sink = this.sink;
    this.parked = true;
    this.sink = null;
    this.suspended = true;
    sink?.resolve();
  }

  // Stream assembly -----------------------------------------------------------

  closeBlocks() {
    if (this.text !== null) {
      this.deliver({ type: "text-end", id: this.text });
      this.text = null;
    }
    if (this.reasoning !== null) {
      this.deliver({ type: "reasoning-end", id: this.reasoning });
      this.reasoning = null;
    }
  }

  chunk(kind, delta) {
    if (typeof delta !== "string" || delta === "") return;
    const field = kind === "text" ? "text" : "reasoning";
    const other = kind === "text" ? "reasoning" : "text";
    if (this[other] !== null) {
      this.deliver({ type: `${other}-end`, id: this[other] });
      this[other] = null;
    }
    if (this[field] === null) {
      this[field] = `${field}-${this.nextBlock++}`;
      this.deliver({ type: `${kind}-start`, id: this[field] });
    }
    this.deliver({ type: `${kind}-delta`, id: this[field], delta });
  }

  update(update) {
    switch (update.sessionUpdate) {
      case "agent_message_chunk":
        this.chunk("text", update.content?.text);
        return;
      case "agent_thought_chunk":
        this.chunk("reasoning", update.content?.text);
        return;
      case "tool_call":
        this.toolStarted(update);
        return;
      case "tool_call_update":
        this.toolUpdated(update);
        return;
      case "user_message_chunk":
        // The prompt the app just sent, echoed back.
        return;
      default:
        this.deliver({ type: "raw", rawValue: update });
    }
  }

  toolStarted(update) {
    const id = String(update.toolCallId ?? "");
    const name = String(update.name ?? "tool");
    if (id === "" || this.calls.has(id)) return;
    this.closeBlocks();
    if (this.session.toolKey !== null && hostToolNames(this.session.toolKey).has(name)) {
      // The app runs this one; it is reported when rune asks for the result.
      this.calls.set(id, { id, name, host: true });
      this.announcedHostCalls.push({ id, name, input: update.rawInput });
      return;
    }
    const gates = this.approvedGates.get(name);
    if (gates !== undefined && gates.length > 0) {
      // The call the app just approved: keep the approval's id so its result
      // lands on the call the app saw.
      const [gate, ...extra] = gates;
      this.approvedGates.delete(name);
      for (const other of extra) this.result(other, name, { approved: true }, false);
      this.calls.set(id, { id: gate, name });
      return;
    }
    this.calls.set(id, { id, name });
    this.toolCall(id, name, update.rawInput ?? {}, update.title);
  }

  toolCall(id, name, input, title) {
    this.deliver({
      type: "tool-call",
      toolCallId: id,
      toolName: name,
      input: JSON.stringify(input ?? {}),
      providerExecuted: true,
      dynamic: true,
      ...(title ? { providerMetadata: { [HARNESS_ID]: { title: String(title) } } } : {}),
    });
  }

  toolUpdated(update) {
    const status = update.status;
    if (status !== "completed" && status !== "failed") return;
    const id = String(update.toolCallId ?? "");
    let call = this.calls.get(id);
    if (call === undefined) {
      if (status === "failed" && this.deniedGates > 0) {
        // A call the app refused; its approval already carries the result.
        this.deniedGates -= 1;
        return;
      }
      call = { id, name: "rune_tool" };
      this.calls.set(id, call);
      this.toolCall(id, call.name, {}, undefined);
    }
    if (call.host || call.done) return;
    call.done = true;
    const text = updateText(update);
    const isError = status === "failed";
    this.result(call.id, call.name, isError ? (text ?? "the call failed") : text === null ? { status } : text, isError);
  }

  result(id, name, result, isError) {
    this.deliver({
      type: "tool-result",
      toolCallId: id,
      toolName: name,
      result: result ?? { status: "completed" },
      ...(isError ? { isError: true } : {}),
      dynamic: true,
    });
  }

  /** Ends the step where the turn waits for the app, so the framework can pause there. */
  waitStep() {
    this.closeBlocks();
    this.awaitingApp = true;
    this.deliver({ type: "finish-step", finishReason: { unified: "tool-calls", raw: undefined }, usage: usage(null) });
  }

  complete(stop, used) {
    this.closeBlocks();
    for (const [name, gates] of this.approvedGates) {
      for (const gate of gates) this.result(gate, name, { approved: true }, false);
    }
    this.approvedGates.clear();
    const finishReason = { unified: FINISH_FOR_STOP[stop] ?? "other", raw: stop };
    const turnUsage = usage(used);
    const metadata = { [HARNESS_ID]: { sessionId: this.session.runeSessionId, stopReason: stop } };
    this.deliver({ type: "finish-step", finishReason, usage: turnUsage, harnessMetadata: metadata });
    this.deliver({ type: "finish", finishReason, totalUsage: turnUsage, harnessMetadata: metadata });
    this.finish(true);
  }

  finish(outcome) {
    if (this.finished) return;
    this.finished = true;
    this.outcome = outcome;
    this.rejectPending();
    // A failure is reported to the framework now, even while parked, since
    // nothing will answer a turn that has ended.
    if (outcome !== true) this.parked = false;
    this.flush();
  }

  rejectPending() {
    for (const approval of this.approvals.values()) approval.answer({ outcome: { outcome: "cancelled" } });
    this.approvals.clear();
    for (const call of this.hostCalls.values()) {
      if (call.waiting) call.answer({ content: [{ type: "text", text: "the turn was cancelled" }], isError: true });
    }
    this.hostCalls.clear();
  }

  // Approvals -----------------------------------------------------------------

  permission(params) {
    const call = params.toolCall ?? {};
    const name = String(call.name ?? "tool");
    const id = `approval-${call.toolCallId ?? this.nextApproval++}`;
    const allow = { outcome: { outcome: "selected", optionId: "allow_once" } };
    if (this.session.permissionMode === "allow-all") return allow;
    if (this.session.permissionMode === "allow-edits" && editInside(call, name, this.session.cwd)) return allow;
    return new Promise((answer) => {
      this.approvals.set(id, { id, name, answer });
      this.closeBlocks();
      const input = { title: call.title ?? name, kind: call.kind ?? "other" };
      const changes = (call.content ?? []).filter((item) => item?.type === "diff").map((item) => ({ path: item.path, oldText: item.oldText ?? null, newText: item.newText }));
      if (changes.length > 0) input.changes = changes;
      this.toolCall(id, name, input, call.title);
      this.deliver({ type: "tool-approval-request", approvalId: id, toolCallId: id });
      this.waitStep();
      this.park();
    });
  }

  async submitToolApproval({ approvalId, approved, reason }) {
    const approval = this.approvals.get(approvalId);
    if (approval === undefined) return;
    this.approvals.delete(approvalId);
    this.awaitingApp = false;
    if (approved) {
      const gates = this.approvedGates.get(approval.name) ?? [];
      gates.push(approval.id);
      this.approvedGates.set(approval.name, gates);
      approval.answer({ outcome: { outcome: "selected", optionId: "allow_once" } });
    } else {
      this.deniedGates += 1;
      this.result(approval.id, approval.name, reason ? `denied: ${reason}` : "denied by the app", true);
      approval.answer({ outcome: { outcome: "selected", optionId: "reject_once" } });
    }
    this.unpark();
  }

  // Tools the app runs --------------------------------------------------------

  hostToolCall(params) {
    const name = String(params.name ?? "");
    const args = params.arguments ?? {};
    const argsKey = JSON.stringify(args);
    let index = this.announcedHostCalls.findIndex((call) => call.name === name && JSON.stringify(call.input ?? {}) === argsKey);
    if (index < 0) index = this.announcedHostCalls.findIndex((call) => call.name === name);
    const id = index >= 0 ? this.announcedHostCalls.splice(index, 1)[0].id : `host-${this.hostCalls.size + 1}-${Date.now()}`;
    return new Promise((answer) => {
      this.hostCalls.set(id, { id, name, waiting: true, answer });
      this.closeBlocks();
      this.deliver({ type: "tool-call", toolCallId: id, toolName: name, input: argsKey });
      this.waitStep();
      this.park();
    });
  }

  async submitToolResult({ toolCallId, output, isError, toolResult }) {
    const call = this.hostCalls.get(toolCallId);
    if (call === undefined || !call.waiting) return;
    call.waiting = false;
    this.hostCalls.delete(toolCallId);
    this.awaitingApp = false;
    const answer = toolAnswer(output, isError, toolResult);
    call.answer({ content: [{ type: "text", text: answer.text }], isError: answer.isError });
    this.deliver({
      type: "tool-result",
      toolCallId,
      toolName: call.name,
      result: jsonValue(output) ?? answer.text,
      ...(answer.isError ? { isError: true } : {}),
    });
    this.unpark();
  }

  async steer(text) {
    if (!this.session.extensions.steer) {
      throw await unsupported("this rune binary does not accept messages during a turn; update rune");
    }
    await this.session.request("_rune/session/steer", { sessionId: this.session.runeSessionId, text });
  }
}

// Helpers ---------------------------------------------------------------------

function processEnv(settings) {
  return limitsEnv(settings, { ...process.env, ...(settings.env ?? {}) });
}

/** Adds the approval deadline to `RUNE_LIMITS`, keeping limits already set there. */
function limitsEnv(settings, env) {
  if (settings.approvalTimeoutMs !== undefined) {
    const limit = `acp_permission_timeout_ms=${Math.max(1, Math.floor(settings.approvalTimeoutMs))}`;
    env.RUNE_LIMITS = env.RUNE_LIMITS ? `${env.RUNE_LIMITS},${limit}` : limit;
  }
  return env;
}

function hostTools(specs) {
  return specs.map((spec) => {
    if (typeof spec?.name !== "string" || !TOOL_NAME.test(spec.name)) {
      throw new TypeError(`tool name ${JSON.stringify(spec?.name)} must be 1 to 64 letters, digits, _ or -`);
    }
    const schema = spec.inputSchema;
    return {
      name: spec.name,
      description: typeof spec.description === "string" && spec.description.trim() !== "" ? spec.description.trim() : `The app's ${spec.name} tool.`,
      inputSchema: schema?.type === "object" ? schema : { type: "object", properties: {} },
    };
  });
}

const toolNameCache = new Map();
function hostToolNames(key) {
  let names = toolNameCache.get(key);
  if (names === undefined) {
    names = new Set(JSON.parse(key).map((tool) => tool.name));
    toolNameCache.clear();
    toolNameCache.set(key, names);
  }
  return names;
}

/** Converts a harness prompt (a string or one user message) to protocol content blocks. */
export function promptBlocks(prompt) {
  if (typeof prompt === "string") return [{ type: "text", text: prompt }];
  const content = prompt?.content;
  if (typeof content === "string") return [{ type: "text", text: content }];
  const blocks = [];
  for (const part of Array.isArray(content) ? content : []) {
    if (part?.type === "text") {
      blocks.push({ type: "text", text: part.text });
    } else if (part?.type === "image" || (part?.type === "file" && String(part.mediaType ?? "").startsWith("image/"))) {
      const data = base64(part.image ?? part.data);
      if (data !== null) blocks.push({ type: "image", mimeType: part.mediaType ?? part.mimeType ?? "image/png", data });
    } else if (part?.type === "file" && typeof part.data === "string" && String(part.mediaType ?? "").startsWith("text/")) {
      blocks.push({ type: "resource", resource: { uri: part.filename ?? "attachment", text: part.data } });
    }
  }
  if (blocks.length === 0) blocks.push({ type: "text", text: "" });
  return blocks;
}

function base64(data) {
  if (typeof data === "string") return data.startsWith("data:") ? data.slice(data.indexOf(",") + 1) : data;
  if (data instanceof Uint8Array) return Buffer.from(data).toString("base64");
  if (data instanceof ArrayBuffer) return Buffer.from(new Uint8Array(data)).toString("base64");
  return null;
}

function updateText(update) {
  const texts = [];
  for (const item of Array.isArray(update.content) ? update.content : []) {
    const text = item?.content?.text ?? item?.text;
    if (typeof text === "string") texts.push(text);
  }
  return texts.length > 0 ? texts.join("\n") : null;
}

function editInside(call, name, cwd) {
  const kind = name === "apply_patch" ? "edit" : call.kind;
  if (kind !== "edit") return false;
  const diffs = (call.content ?? []).filter((item) => item?.type === "diff" && typeof item.path === "string");
  if (diffs.length === 0) return false;
  return diffs.every((item) => {
    const path = relative(cwd, resolvePath(cwd, item.path));
    return path !== "" && !path.startsWith("..") && !isAbsolute(path);
  });
}

function usage(used) {
  return {
    inputTokens: { total: used?.input, noCache: undefined, cacheRead: undefined, cacheWrite: undefined },
    outputTokens: { total: used?.output, text: undefined, reasoning: undefined },
  };
}

function toolAnswer(output, isError, toolResult) {
  const model = toolResult?.output;
  if (model !== undefined && model !== null && typeof model === "object") {
    switch (model.type) {
      case "text":
        return { text: String(model.value), isError: Boolean(isError) };
      case "json":
        return { text: JSON.stringify(model.value), isError: Boolean(isError) };
      case "error-text":
        return { text: String(model.value), isError: true };
      case "error-json":
        return { text: JSON.stringify(model.value), isError: true };
      case "execution-denied":
        return { text: model.reason ? `denied: ${model.reason}` : "denied by the app", isError: true };
      case "content":
        return {
          text: (model.value ?? []).filter((item) => item?.type === "text").map((item) => item.text).join("\n"),
          isError: Boolean(isError),
        };
      default:
        break;
    }
  }
  if (output !== null && typeof output === "object" && output.type === "execution-denied") {
    return { text: output.reason ? `denied: ${output.reason}` : "denied by the app", isError: true };
  }
  const text = typeof output === "string" ? output : (JSON.stringify(output) ?? String(output));
  return { text, isError: Boolean(isError) };
}

function jsonValue(value) {
  if (value === undefined || value === null) return null;
  try {
    return JSON.parse(JSON.stringify(value));
  } catch {
    return null;
  }
}

/** The framework's capability error when the SDK is installed, a plain error otherwise. */
async function unsupported(message) {
  try {
    const { HarnessCapabilityUnsupportedError } = await import("@ai-sdk/harness");
    return new HarnessCapabilityUnsupportedError({ message, harnessId: HARNESS_ID });
  } catch {
    const error = new RuneAcpError(message, { code: "UNSUPPORTED" });
    error.name = "HarnessCapabilityUnsupportedError";
    error.harnessId = HARNESS_ID;
    return error;
  }
}
