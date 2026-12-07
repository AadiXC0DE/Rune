// Drives the adapter through the harness-v1 contract against a scripted
// stand-in for `rune acp`, so these tests need neither the binary, a provider,
// nor the network.

import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Readable, Writable } from "node:stream";
import { after, before, test } from "node:test";
import { fileURLToPath } from "node:url";

import { HARNESS_ID, createRune, promptBlocks, resolveRuneBinary } from "./index.js";

const server = fileURLToPath(new URL("./fake-acp-server.mjs", import.meta.url));
let root;
let workDir;
let logFile;

before(() => {
  root = mkdtempSync(join(tmpdir(), "rune-ai-sdk-"));
  workDir = join(root, "work");
  writeFileSync(join(root, "placeholder"), "");
  logFile = join(root, "frames.jsonl");
});

after(() => {
  rmSync(root, { recursive: true, force: true });
});

function harness(extra = {}) {
  return createRune({
    bin: process.execPath,
    args: [server],
    cwd: root,
    env: { FAKE_ACP_LOG: logFile },
    ...extra,
  });
}

function frames() {
  try {
    return readFileSync(logFile, "utf8").trim().split("\n").filter(Boolean).map((line) => JSON.parse(line));
  } catch {
    return [];
  }
}

function clearLog() {
  writeFileSync(logFile, "");
}

async function start(adapter, options = {}) {
  return adapter.doStart({ sessionId: `test-${Math.random()}`, sessionWorkDir: workDir, ...options });
}

function collector() {
  const parts = [];
  const waiters = [];
  return {
    parts,
    emit(part) {
      parts.push(part);
      for (const waiter of [...waiters]) {
        if (waiter.match(part)) {
          waiters.splice(waiters.indexOf(waiter), 1);
          waiter.resolve(part);
        }
      }
    },
    next(match) {
      const found = parts.find(match);
      if (found) return Promise.resolve(found);
      return new Promise((resolve) => waiters.push({ match, resolve }));
    },
  };
}

function settings(extra = {}) {
  return { skills: [], tools: [], ...extra };
}

const text = (parts) => parts.filter((part) => part.type === "text-delta").map((part) => part.delta).join("");

test("a turn streams text, reasoning, built-in tool calls and usage", async () => {
  const session = await start(harness());
  try {
    assert.equal(session.isResume, false);
    const out = collector();
    const control = await session.doPromptTurn(settings({ prompt: "hello", emit: out.emit }));
    await control.done;
    const types = out.parts.map((part) => part.type);
    assert.deepEqual(types, [
      "stream-start",
      "reasoning-start",
      "reasoning-delta",
      "reasoning-end",
      "text-start",
      "text-delta",
      "text-delta",
      "text-end",
      "tool-call",
      "tool-result",
      "raw",
      "text-start",
      "text-delta",
      "text-end",
      "finish-step",
      "finish",
    ]);
    assert.equal(out.parts[0].modelId, "test/model");
    assert.equal(text(out.parts), "Hello done");
    const call = out.parts.find((part) => part.type === "tool-call");
    assert.deepEqual(
      { id: call.toolCallId, name: call.toolName, input: JSON.parse(call.input), providerExecuted: call.providerExecuted, dynamic: call.dynamic },
      { id: "read-1", name: "read_file", input: { path: "a.txt" }, providerExecuted: true, dynamic: true },
    );
    const result = out.parts.find((part) => part.type === "tool-result");
    assert.equal(result.result, "file body");
    const finish = out.parts.at(-1);
    assert.deepEqual(finish.finishReason, { unified: "stop", raw: "end_turn" });
    assert.equal(finish.totalUsage.inputTokens.total, 10);
    assert.equal(finish.totalUsage.outputTokens.total, 5);
    assert.equal(finish.harnessMetadata[HARNESS_ID].sessionId, "s-1");
  } finally {
    await session.doDestroy();
  }
});

test("instructions, skills and the model reach rune once, before the prompt", async () => {
  clearLog();
  const session = await start(harness());
  try {
    const turnSettings = settings({
      instructions: "Answer in French.",
      skills: [{ name: "style", description: "House style", content: "Use short lines." }],
      model: "other/model",
    });
    let out = collector();
    await (await session.doPromptTurn({ ...turnSettings, prompt: "first", emit: out.emit })).done;
    assert.equal(out.parts[0].modelId, "other/model");
    out = collector();
    await (await session.doPromptTurn({ ...turnSettings, prompt: "second", emit: out.emit })).done;
    const prompts = frames().filter((frame) => frame.method === "session/prompt");
    assert.equal(prompts.length, 2);
    assert.equal(prompts[0].params.prompt.length, 2);
    assert.match(prompts[0].params.prompt[0].text, /Answer in French\.[\s\S]*Skill `style`: House style[\s\S]*Use short lines\./);
    assert.deepEqual(prompts[1].params.prompt, [{ type: "text", text: "second" }]);
    const models = frames().filter((frame) => frame.method === "session/set_config_option");
    assert.deepEqual(models.map((frame) => frame.params.value), ["other/model"]);
    const created = frames().find((frame) => frame.method === "session/new");
    assert.equal(created.params.cwd, root);
  } finally {
    await session.doDestroy();
  }
});

test("a permission request becomes an approval the app grants", async () => {
  clearLog();
  const session = await start(harness(), { permissionMode: "allow-reads" });
  try {
    const out = collector();
    const control = await session.doPromptTurn(settings({ prompt: "edit", emit: out.emit }));
    const request = await out.next((part) => part.type === "tool-approval-request");
    const call = out.parts.find((part) => part.type === "tool-call");
    assert.equal(call.toolCallId, request.toolCallId);
    assert.equal(call.toolName, "write_file");
    assert.equal(JSON.parse(call.input).changes[0].newText, "new");
    await out.next((part) => part.type === "finish-step");
    assert.equal(out.parts.at(-1).finishReason.unified, "tool-calls");
    await control.submitToolApproval({ approvalId: request.approvalId, approved: true });
    await control.done;
    const result = out.parts.find((part) => part.type === "tool-result");
    assert.equal(result.toolCallId, request.toolCallId, "the approved call's result lands on the call the app saw");
    assert.equal(result.isError, undefined);
    assert.match(text(out.parts), /written$/);
    const modes = frames().filter((frame) => frame.method === "session/set_mode");
    assert.deepEqual(modes.map((frame) => frame.params.modeId), ["ask"]);
    const answer = frames().find((frame) => frame.id === 1000 && frame.method === undefined);
    assert.equal(answer.result.outcome.optionId, "allow_once");
  } finally {
    await session.doDestroy();
  }
});

test("an approval the app refuses is denied to rune and reported as a failed call", async () => {
  clearLog();
  const session = await start(harness());
  try {
    const out = collector();
    const control = await session.doPromptTurn(settings({ prompt: "edit", emit: out.emit }));
    const request = await out.next((part) => part.type === "tool-approval-request");
    await control.submitToolApproval({ approvalId: request.approvalId, approved: false, reason: "not now" });
    await control.done;
    const results = out.parts.filter((part) => part.type === "tool-result");
    assert.equal(results.length, 1, "rune's own failure report for the refused call is not repeated");
    assert.equal(results[0].isError, true);
    assert.match(results[0].result, /not now/);
    assert.match(text(out.parts), /refused$/);
    const answer = frames().find((frame) => frame.id === 1000 && frame.method === undefined);
    assert.equal(answer.result.outcome.optionId, "reject_once");
  } finally {
    await session.doDestroy();
  }
});

test("a turn paused for approval continues on a new control", async () => {
  const session = await start(harness(), { permissionMode: "allow-reads" });
  try {
    const first = collector();
    const control = await session.doPromptTurn(settings({ prompt: "edit", emit: first.emit }));
    const request = await first.next((part) => part.type === "tool-approval-request");
    await first.next((part) => part.type === "finish-step");

    const second = collector();
    const continued = await session.doContinueTurn(settings({ emit: second.emit }));
    await control.done;
    assert.deepEqual(second.parts.map((part) => part.type), ["stream-start", "finish-step"]);
    await continued.submitToolApproval({ approvalId: request.approvalId, approved: true });
    await continued.done;
    assert.equal(first.parts.filter((part) => part.type === "finish").length, 0);
    assert.equal(second.parts.at(-1).type, "finish");
    assert.match(text(second.parts), /written$/);
  } finally {
    await session.doDestroy();
  }
});

test("allow-edits approves edits inside the working directory and asks about others", async () => {
  clearLog();
  const session = await start(harness(), { permissionMode: "allow-edits" });
  try {
    let out = collector();
    await (await session.doPromptTurn(settings({ prompt: "edit", emit: out.emit }))).done;
    assert.equal(out.parts.some((part) => part.type === "tool-approval-request"), false);
    assert.match(text(out.parts), /written$/);

    out = collector();
    const control = await session.doPromptTurn(settings({ prompt: "outside", emit: out.emit }));
    const request = await out.next((part) => part.type === "tool-approval-request");
    await control.submitToolApproval({ approvalId: request.approvalId, approved: false });
    await control.done;
    assert.match(text(out.parts), /refused$/);
  } finally {
    await session.doDestroy();
  }
});

test("allow-all runs rune in full access", async () => {
  clearLog();
  const session = await start(harness(), { permissionMode: "allow-all" });
  try {
    const out = collector();
    await (await session.doPromptTurn(settings({ prompt: "edit", emit: out.emit }))).done;
    assert.equal(out.parts.some((part) => part.type === "tool-approval-request"), false);
    const modes = frames().filter((frame) => frame.method === "session/set_mode");
    assert.deepEqual(modes.map((frame) => frame.params.modeId), ["full_access"]);
  } finally {
    await session.doDestroy();
  }
});

test("a tool the app defines is called on the app and its result reaches rune", async () => {
  clearLog();
  const session = await start(harness());
  try {
    const out = collector();
    const tools = [{ name: "lookup", description: "Look a ticket up.", inputSchema: { type: "object", properties: { id: { type: "string" } } } }];
    const control = await session.doPromptTurn(settings({ prompt: "tool", tools, emit: out.emit }));
    const call = await out.next((part) => part.type === "tool-call");
    assert.deepEqual(
      { id: call.toolCallId, name: call.toolName, input: JSON.parse(call.input), providerExecuted: call.providerExecuted },
      { id: "host-a", name: "lookup", input: { id: "7" }, providerExecuted: undefined },
    );
    await control.submitToolResult({ toolCallId: "host-a", output: { title: "Broken login" } });
    await control.done;
    const result = out.parts.find((part) => part.type === "tool-result");
    assert.deepEqual(result.result, { title: "Broken login" });
    assert.match(text(out.parts), /got: \{"title":"Broken login"\}$/);
    const created = frames().find((frame) => frame.method === "session/new");
    assert.deepEqual(created.params._meta.rune.tools.map((tool) => tool.name), ["lookup"]);
  } finally {
    await session.doDestroy();
  }
});

test("a denied tool result reaches rune as a failed call", async () => {
  const session = await start(harness());
  try {
    const out = collector();
    const tools = [{ name: "lookup", inputSchema: { type: "object" } }];
    const control = await session.doPromptTurn(settings({ prompt: "tool", tools, emit: out.emit }));
    await out.next((part) => part.type === "tool-call");
    const output = { type: "execution-denied", reason: "blocked" };
    await control.submitToolResult({
      toolCallId: "host-a",
      output,
      toolResult: { type: "tool-result", toolCallId: "host-a", toolName: "lookup", output },
    });
    await control.done;
    assert.match(text(out.parts), /got: denied: blocked \(error\)$/);
  } finally {
    await session.doDestroy();
  }
});

test("aborting a turn cancels it in rune and rejects done", async () => {
  clearLog();
  const session = await start(harness());
  try {
    const out = collector();
    const abort = new AbortController();
    const control = await session.doPromptTurn(settings({ prompt: "slow", emit: out.emit, abortSignal: abort.signal }));
    await out.next((part) => part.type === "text-delta");
    abort.abort(new Error("stop please"));
    await assert.rejects(Promise.resolve(control.done), /stop please/);
    assert.ok(frames().some((frame) => frame.method === "session/cancel"));
    // The session still takes turns afterwards.
    const next = collector();
    await (await session.doPromptTurn(settings({ prompt: "again", emit: next.emit }))).done;
    assert.equal(text(next.parts), "echo: again");
  } finally {
    await session.doDestroy();
  }
});

test("a message during a turn is handed to rune as steering", async () => {
  const session = await start(harness());
  try {
    const out = collector();
    const control = await session.doPromptTurn(settings({ prompt: "steer", emit: out.emit }));
    await out.next((part) => part.type === "text-delta");
    await control.submitUserMessage("more detail");
    await control.done;
    assert.match(text(out.parts), /steered: more detail$/);
  } finally {
    await session.doDestroy();
  }
});

test("a stopped session resumes the same rune session in a new process", async () => {
  clearLog();
  const adapter = harness();
  const session = await start(adapter);
  const out = collector();
  await (await session.doPromptTurn(settings({ prompt: "one", emit: out.emit }))).done;
  const state = await session.doStop();
  assert.equal(state.type, "resume-session");
  assert.equal(state.harnessId, HARNESS_ID);
  assert.equal(state.specificationVersion, "harness-v1");
  assert.equal(state.data.runeSessionId, "s-1");
  await assert.rejects(Promise.resolve(session.doPromptTurn(settings({ prompt: "x", emit() {} }))), /ended/);

  clearLog();
  const resumed = await start(adapter, { resumeFrom: state });
  try {
    assert.equal(resumed.isResume, true);
    const again = collector();
    await (await resumed.doPromptTurn(settings({ prompt: "two", emit: again.emit }))).done;
    assert.equal(text(again.parts), "echo: two");
    const reopen = frames().find((frame) => frame.method === "session/resume");
    assert.equal(reopen.params.sessionId, "s-1");
    assert.equal(frames().some((frame) => frame.method === "session/new"), false);
  } finally {
    await resumed.doDestroy();
  }
  await assert.rejects(adapter.doStart({ sessionId: "x", sessionWorkDir: workDir, resumeFrom: { ...state, harnessId: "other" } }), /belongs to harness/);
});

test("a suspended turn is continued by a later start in this process", async () => {
  const adapter = harness();
  const session = await start(adapter, { sessionId: "suspend-me" });
  try {
    const first = collector();
    const control = await session.doPromptTurn(settings({ prompt: "hello", emit: first.emit }));
    await first.next((part) => part.type === "stream-start");
    const state = await session.doSuspendTurn();
    await control.done;
    assert.equal(state.type, "continue-turn");
    const again = await adapter.doStart({ sessionId: "suspend-me", sessionWorkDir: workDir, continueFrom: state });
    assert.equal(again, session);
    const second = collector();
    const continued = await again.doContinueTurn(settings({ emit: second.emit }));
    await continued.done;
    assert.equal(text(first.parts) + text(second.parts), "Hello done");
    assert.equal(second.parts.at(-1).type, "finish");
  } finally {
    await session.doDestroy();
  }
});

test("structured output and manual compaction are reported as unsupported", async () => {
  const session = await start(harness());
  try {
    await assert.rejects(
      Promise.resolve(session.doPromptTurn(settings({ prompt: "x", responseFormat: { type: "json" }, emit() {} }))),
      (error) => error.name === "HarnessCapabilityUnsupportedError",
    );
    await assert.rejects(Promise.resolve(session.doCompact()), (error) => error.name === "HarnessCapabilityUnsupportedError");
  } finally {
    await session.doDestroy();
  }
});

test("runIn sandbox starts rune through the sandbox session", async () => {
  const commands = [];
  const sandboxSession = {
    description: "test sandbox",
    async spawn(options) {
      commands.push(options);
      const child = spawn(process.execPath, [server, "acp"], {
        cwd: root,
        env: { ...process.env, ...options.env },
        stdio: ["pipe", "pipe", "pipe"],
      });
      const exit = new Promise((resolve) => child.on("close", (code) => resolve({ exitCode: code ?? 1 })));
      return {
        stdin: Writable.toWeb(child.stdin),
        stdout: Readable.toWeb(child.stdout),
        stderr: Readable.toWeb(child.stderr),
        wait: () => exit,
        kill: async () => child.kill(),
      };
    },
  };
  const adapter = createRune({ runIn: "sandbox", bin: "/opt/rune/bin/rune", env: { FAKE_ACP_LOG: logFile }, approvalTimeoutMs: 600000 });
  const session = await adapter.doStart({ sessionId: "sandboxed", sessionWorkDir: "/workspace/s1", sandboxSession });
  try {
    const out = collector();
    await (await session.doPromptTurn(settings({ prompt: "hello", emit: out.emit }))).done;
    assert.equal(text(out.parts), "Hello done");
    assert.equal(commands[0].command, "/opt/rune/bin/rune acp");
    assert.equal(commands[0].workingDirectory, "/workspace/s1");
    assert.equal(commands[0].stdin, true);
    assert.equal(commands[0].env.RUNE_LIMITS, "acp_permission_timeout_ms=600000");
  } finally {
    await session.doDestroy();
  }
});

test("the adapter describes itself as a harness-v1 adapter", () => {
  const adapter = createRune();
  assert.equal(adapter.specificationVersion, "harness-v1");
  assert.equal(adapter.harnessId, "rune");
  assert.deepEqual(adapter.builtinTools, {});
  assert.equal(adapter.supportsBuiltinToolApprovals, true);
  assert.throws(() => createRune({ runIn: "cloud" }), /runIn/);
  assert.throws(() => createRune({ args: "acp" }), /args/);
});

test("the binary comes from the option, RUNE_BIN or PATH and a bad source is reported", () => {
  assert.equal(resolveRuneBinary(process.execPath), process.execPath);
  assert.throws(() => resolveRuneBinary(join(root, "missing-rune")), /not an executable file/);
  assert.throws(() => resolveRuneBinary(undefined, { RUNE_BIN: join(root, "missing-rune") }), /RUNE_BIN is set/);
  assert.throws(() => resolveRuneBinary(undefined, { PATH: root }), /no rune executable/);
});

test("a prompt message becomes protocol content blocks", () => {
  assert.deepEqual(promptBlocks("hi"), [{ type: "text", text: "hi" }]);
  assert.deepEqual(
    promptBlocks({
      role: "user",
      content: [
        { type: "text", text: "look" },
        { type: "image", image: new Uint8Array([1, 2, 3]), mediaType: "image/png" },
        { type: "file", data: "notes", mediaType: "text/plain", filename: "n.txt" },
      ],
    }),
    [
      { type: "text", text: "look" },
      { type: "image", mimeType: "image/png", data: "AQID" },
      { type: "resource", resource: { uri: "n.txt", text: "notes" } },
    ],
  );
});
