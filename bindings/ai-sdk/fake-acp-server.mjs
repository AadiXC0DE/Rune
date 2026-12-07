// A stand-in for `rune acp` in the tests: newline-delimited JSON-RPC on
// standard input and output, with a scripted turn for each prompt word.
//
// Every frame it receives is appended to the file named by FAKE_ACP_LOG, so a
// test can check what the adapter sent.

import { appendFileSync } from "node:fs";
import { isAbsolute, join } from "node:path";
import { createInterface } from "node:readline";

if (!process.argv.includes("acp")) {
  process.stderr.write("expected the acp subcommand\n");
  process.exit(2);
}

const log = process.env.FAKE_ACP_LOG;
let nextId = 1000;
const waiting = new Map();
const sessions = new Map();
let cancelled = null;
let steered = null;
let usage = { inputTokens: 0, outputTokens: 0 };

function send(frame) {
  process.stdout.write(`${JSON.stringify(frame)}\n`);
}

function update(sessionId, body) {
  send({ jsonrpc: "2.0", method: "session/update", params: { sessionId, update: body } });
}

function chunk(sessionId, text, kind = "agent_message_chunk") {
  update(sessionId, { sessionUpdate: kind, content: { type: "text", text } });
}

function ask(method, params) {
  const id = nextId++;
  send({ jsonrpc: "2.0", id, method, params });
  return new Promise((resolve) => waiting.set(id, resolve));
}

const tick = () => new Promise((resolve) => setTimeout(resolve, 5));

async function permission(sessionId, cwd, path) {
  const answer = await ask("session/request_permission", {
    sessionId,
    toolCall: {
      toolCallId: "call-0",
      title: `Editing ${path}`,
      name: "write_file",
      kind: "edit",
      status: "pending",
      content: [{ type: "diff", path: isAbsolute(path) ? path : join(cwd, path), oldText: null, newText: "new" }],
    },
    options: [
      { optionId: "allow_once", name: "Allow once", kind: "allow_once" },
      { optionId: "allow_always", name: "Allow for this session", kind: "allow_always" },
      { optionId: "reject_once", name: "Reject", kind: "reject_once" },
    ],
  });
  const option = answer?.outcome?.optionId;
  if (option === "allow_once" || option === "allow_always") {
    update(sessionId, {
      sessionUpdate: "tool_call",
      toolCallId: "model-1",
      title: `Editing ${path}`,
      name: "write_file",
      kind: "edit",
      status: "in_progress",
      rawInput: { path, content: "new" },
    });
    update(sessionId, { sessionUpdate: "tool_call_update", toolCallId: "model-1", status: "completed" });
    chunk(sessionId, "written");
  } else {
    update(sessionId, {
      sessionUpdate: "tool_call_update",
      toolCallId: "model-1",
      status: "failed",
      content: [{ type: "content", content: { type: "text", text: "the user rejected write_file" } }],
    });
    chunk(sessionId, "refused");
  }
  return "end_turn";
}

async function turn(sessionId, word) {
  const session = sessions.get(sessionId);
  switch (word) {
    case "hello":
      chunk(sessionId, "thinking", "agent_thought_chunk");
      chunk(sessionId, "Hel");
      chunk(sessionId, "lo");
      update(sessionId, {
        sessionUpdate: "tool_call",
        toolCallId: "read-1",
        title: "Reading a.txt",
        name: "read_file",
        kind: "read",
        status: "in_progress",
        rawInput: { path: "a.txt" },
      });
      update(sessionId, {
        sessionUpdate: "tool_call_update",
        toolCallId: "read-1",
        status: "completed",
        content: [{ type: "content", content: { type: "text", text: "file body" } }],
      });
      update(sessionId, { sessionUpdate: "plan", entries: [] });
      chunk(sessionId, " done");
      return "end_turn";
    case "edit":
      return permission(sessionId, session.cwd, "notes.txt");
    case "outside":
      return permission(sessionId, session.cwd, join(session.cwd, "..", "elsewhere.txt"));
    case "tool": {
      update(sessionId, {
        sessionUpdate: "tool_call",
        toolCallId: "host-a",
        title: "Running lookup",
        name: "lookup",
        kind: "other",
        status: "in_progress",
        rawInput: { id: "7" },
      });
      const answer = await ask("_rune/tool/call", { sessionId, name: "lookup", arguments: { id: "7" } });
      update(sessionId, { sessionUpdate: "tool_call_update", toolCallId: "host-a", status: answer.isError ? "failed" : "completed" });
      chunk(sessionId, `got: ${answer.content.map((part) => part.text).join("")}${answer.isError ? " (error)" : ""}`);
      return "end_turn";
    }
    case "slow":
      chunk(sessionId, "working");
      cancelled = null;
      while (cancelled !== sessionId) await tick();
      return "cancelled";
    case "steer":
      steered = null;
      chunk(sessionId, "waiting");
      while (steered === null) await tick();
      chunk(sessionId, `steered: ${steered}`);
      return "end_turn";
    default:
      chunk(sessionId, `echo: ${word}`);
      return "end_turn";
  }
}

function answer(frame) {
  const { id, method, params = {} } = frame;
  const reply = (result) => send({ jsonrpc: "2.0", id, result });
  const fail = (message) => send({ jsonrpc: "2.0", id, error: { code: -32602, message } });
  switch (method) {
    case "initialize":
      return reply({
        protocolVersion: 1,
        agentCapabilities: { loadSession: true },
        agentInfo: { name: "rune", version: "0.0.0" },
        authMethods: [],
        _meta: { rune: { tools: true, toolCallMethod: "_rune/tool/call", steer: true, state: true, fork: true } },
      });
    case "session/new": {
      if (!isAbsolute(params.cwd ?? "")) return fail("cwd must be absolute");
      const sessionId = `s-${sessions.size + 1}`;
      sessions.set(sessionId, { cwd: params.cwd, model: "test/model" });
      return reply({ sessionId, modes: {}, configOptions: [] });
    }
    case "session/resume":
      sessions.set(params.sessionId, { cwd: params.cwd, model: "test/model" });
      return reply({});
    case "session/set_mode":
      return reply({});
    case "session/set_config_option":
      sessions.get(params.sessionId).model = params.value;
      return reply({ configOptions: [] });
    case "session/close":
      sessions.delete(params.sessionId);
      return reply({});
    case "_rune/session/state":
      return reply({ sessionId: params.sessionId, model: sessions.get(params.sessionId)?.model, usage });
    case "_rune/session/steer":
      steered = params.text;
      return reply({});
    case "session/prompt": {
      const words = (params.prompt ?? []).filter((block) => block.type === "text").map((block) => block.text);
      const word = words[words.length - 1] ?? "";
      turn(params.sessionId, word).then((stopReason) => {
        usage = { inputTokens: usage.inputTokens + 10, outputTokens: usage.outputTokens + 5 };
        reply({ stopReason });
      });
      return undefined;
    }
    default:
      return send({ jsonrpc: "2.0", id, error: { code: -32601, message: `no method ${method}` } });
  }
}

createInterface({ input: process.stdin }).on("line", (line) => {
  if (!line.trim()) return;
  const frame = JSON.parse(line);
  if (log) appendFileSync(log, `${JSON.stringify(frame)}\n`);
  if (frame.method === undefined) {
    const resolve = waiting.get(frame.id);
    waiting.delete(frame.id);
    resolve?.(frame.result);
    return;
  }
  if (frame.id === undefined) {
    if (frame.method === "session/cancel") cancelled = frame.params.sessionId;
    return;
  }
  answer(frame);
});
