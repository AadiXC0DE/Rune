// Sessions over `rune rpc`, against the built binary and a scripted endpoint.

import assert from "node:assert/strict";
import { existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { RuneRequestError, ask, askStream, createRune, tool } from "./index.js";

const root = resolve(fileURLToPath(new URL(".", import.meta.url)), "..", "..");
const bin =
  process.env.RUNE_BINARY ??
  join(root, "target", "debug", process.platform === "win32" ? "rune.exe" : "rune");

/** Serves one scripted turn per request; the last turn repeats. */
async function scripted(turns) {
  const requests = [];
  const server = createServer((request, response) => {
    if (request.method !== "POST") {
      response.writeHead(404).end();
      return;
    }
    let body = "";
    request.setEncoding("utf8");
    request.on("data", (chunk) => {
      body += chunk;
    });
    request.on("end", () => {
      requests.push(JSON.parse(body || "{}"));
      const turn = turns[Math.min(requests.length, turns.length) - 1];
      const events = [{ choices: [{ index: 0, delta: { role: "assistant" } }] }];
      if (turn.text !== undefined) events.push({ choices: [{ index: 0, delta: { content: turn.text } }] });
      const calls = turn.toolCalls ?? [];
      calls.forEach((call, index) =>
        events.push({
          choices: [{ index: 0, delta: { tool_calls: [{ index, id: call.id, type: "function", function: { name: call.name, arguments: JSON.stringify(call.arguments ?? {}) } }] } }],
        }),
      );
      events.push({ choices: [{ index: 0, delta: {}, finish_reason: calls.length ? "tool_calls" : "stop" }] });
      events.push({ choices: [], usage: { prompt_tokens: 12, completion_tokens: 3 } });
      const payload = events.map((event) => `data: ${JSON.stringify(event)}\n\n`).join("") + "data: [DONE]\n\n";
      response.writeHead(200, { "content-type": "text/event-stream" });
      response.end(payload);
    });
  });
  await new Promise((done) => server.listen(0, "127.0.0.1", done));
  const { port } = server.address();
  return { requests, baseUrl: `http://127.0.0.1:${port}/v1`, close: () => new Promise((done) => server.close(done)) };
}

/** An isolated home, workspace, endpoint and rune process for one test. */
async function fixture(t, turns) {
  const dir = mkdtempSync(join(tmpdir(), "rune-node-"));
  const workspace = join(dir, "workspace");
  mkdirSync(workspace);
  writeFileSync(join(workspace, "notes.txt"), "alpha\n");
  const provider = await scripted(turns);
  const env = {
    HOME: join(dir, "home"),
    USERPROFILE: join(dir, "home"),
    RUNE_HOME: join(dir, "state"),
    XDG_CONFIG_HOME: join(dir, "config"),
    XDG_DATA_HOME: join(dir, "data"),
    APPDATA: join(dir, "appdata"),
    LOCALAPPDATA: join(dir, "localappdata"),
    RUNE_PROVIDER: "chat_completions",
    RUNE_BASE_URL: provider.baseUrl,
    RUNE_MODEL: "scripted",
    RUNE_API_KEY_ENV: "RUNE_NODE_TEST_KEY",
    RUNE_NODE_TEST_KEY: "test-key",
    PATH: process.env.PATH ?? "",
  };
  for (const name of ["SystemRoot", "windir"]) {
    if (process.env[name]) env[name] = process.env[name];
  }
  const rune = await createRune({ bin, env, cwd: workspace });
  t.after(async () => {
    await rune.close();
    await provider.close();
    rmSync(dir, { recursive: true, force: true });
  });
  return { rune, provider, workspace, env };
}

test("askStream yields every record of a run of the real program", async (t) => {
  const { workspace, env } = await fixture(t, [
    { toolCalls: [{ id: "c1", name: "read_file", arguments: { path: "notes.txt" } }] },
    { text: "it says alpha" },
  ]);
  const events = [];
  for await (const event of askStream("read the notes", { bin, env, cwd: workspace, noSave: true })) events.push(event);
  const types = new Set(events.map((event) => event.type));
  for (const type of ["start", "prompt", "step_start", "tool_call", "tool_result", "text_delta", "step_finish", "final"]) {
    assert.ok(types.has(type), `${type} in ${[...types]}`);
  }
  assert.match(events.at(-1).result.output, /it says alpha/);
});

test("a prompt resolves with the answer and streams it", async (t) => {
  const { rune, workspace } = await fixture(t, [{ text: "hello from rune" }]);
  assert.equal(rune.info._meta.rune.tools, true);
  const session = await rune.session({ cwd: workspace });
  const kinds = [];
  const result = await session.prompt("say hello", { onEvent: (event) => kinds.push(event.kind) });
  assert.equal(result.stopReason, "end_turn");
  assert.equal(result.text, "hello from rune");
  assert.ok(kinds.includes("text"), kinds.join(","));
  const state = await session.state();
  assert.equal(state.messages, 2);
  assert.equal(state.running, false);
});

test("leaving a stream stops its turn and the next prompt gets its own answer", async (t) => {
  const { rune, provider, workspace } = await fixture(t, [
    { toolCalls: [{ id: "c1", name: "slow", arguments: {} }] },
    { text: "an answer" },
  ]);
  let release;
  const released = new Promise((done) => {
    release = done;
  });
  // Only so that a turn that is not stopped ends as well.
  const timer = setTimeout(release, 20_000);
  t.after(() => {
    clearTimeout(timer);
    release();
  });
  const slow = tool({
    name: "slow",
    description: "Wait for the test to release it.",
    readOnly: true,
    execute: () => released.then(() => "released"),
  });
  const session = await rune.session({ cwd: workspace, tools: [slow] });
  for await (const event of session.stream("a long task")) {
    if (event.kind === "tool_call") break;
  }
  const result = await session.prompt("what is 2+2?");
  assert.equal(result.stopReason, "end_turn");
  assert.equal(result.text, "an answer");
  // The first turn asked for nothing more, and this was the second's request.
  assert.equal(provider.requests.length, 2);
  assert.match(JSON.stringify(provider.requests[1].messages.at(-1)), /2\+2/);
});

test("what Rune said outside a turn opens the next one", async (t) => {
  const { rune, workspace } = await fixture(t, [{ text: "hello" }]);
  writeFileSync(join(workspace, ".mcp.json"), JSON.stringify({ mcpServers: { tickets: { command: "nothing" } } }));
  const session = await rune.session({ cwd: workspace });
  // The notice about the server comes on its own time.
  const waited = Date.now() + 30_000;
  while (session.unheard.length === 0 && Date.now() < waited) await new Promise((done) => setTimeout(done, 10));
  const first = await session.prompt("hello");
  assert.equal(first.events[0].kind, "notice");
  assert.match(first.events[0].data.title, /\.mcp\.json/);

  // Between two turns, and before the answer that names the session.
  const said = (sessionId, title) =>
    rune.dispatch(JSON.stringify({ method: "session/update", params: { sessionId, update: { sessionUpdate: "notice", title } } }));
  const notices = async () =>
    (await session.prompt("again")).events.filter((event) => event.kind === "notice").map((event) => event.data.title);
  said(session.id, "between");
  assert.deepEqual(await notices(), ["between"]);
  assert.deepEqual(await notices(), []);
  said("not-yet-open", "early");
  const opened = rune.add(new session.constructor(rune, "not-yet-open", []));
  assert.deepEqual(opened.unheard.map((event) => event.data.title), ["early"]);
  rune.sessions.delete(opened.id);
});

test("a JavaScript function is a tool the model can call", async (t) => {
  const { rune, provider, workspace } = await fixture(t, [
    { toolCalls: [{ id: "c1", name: "lookupTicket", arguments: { id: "T-7" } }] },
    { text: "ticket checked" },
  ]);
  const calls = [];
  const lookup = tool({
    name: "lookupTicket",
    description: "Look a ticket up in the tracker.",
    parameters: { type: "object", properties: { id: { type: "string" } }, required: ["id"] },
    readOnly: true,
    execute: async ({ id }) => {
      calls.push(id);
      return `${id} is open`;
    },
  });
  const session = await rune.session({ cwd: workspace, tools: [lookup] });
  const result = await session.prompt("check T-7");
  assert.equal(result.stopReason, "end_turn");
  assert.deepEqual(calls, ["T-7"]);
  const offered = provider.requests[0].tools.map((entry) => entry.function.name);
  assert.ok(offered.includes("lookupTicket"));
  assert.match(JSON.stringify(provider.requests.at(-1).messages), /T-7 is open/);
  assert.equal(result.toolCalls[0].name, "lookupTicket");
});

test("the result says what the turn used and whether it was checked", async (t) => {
  const { rune, provider, workspace } = await fixture(t, [
    { toolCalls: [{ id: "c1", name: "write_file", arguments: { path: "made.py", content: "x = 1\n" } }] },
    { text: "written" },
  ]);
  const session = await rune.session({ cwd: workspace });
  await session.setMode("full_access");
  const result = await session.prompt("write it");
  assert.equal(result.usage.inputTokens, 12 * provider.requests.length);
  assert.equal(result.usage.outputTokens, 3 * provider.requests.length);
  assert.equal(result.verification, "unverified");
  assert.ok(result.verificationFacts);
});

test("a tool that throws is a failed call", async (t) => {
  const { rune, provider, workspace } = await fixture(t, [
    { toolCalls: [{ id: "c1", name: "deploy", arguments: {} }] },
    { text: "could not" },
  ]);
  const deploy = tool({
    name: "deploy",
    description: "Deploy the site.",
    execute: () => {
      throw new Error("the site is frozen");
    },
  });
  const session = await rune.session({ cwd: workspace, tools: [deploy] });
  const result = await session.prompt("deploy");
  assert.equal(result.stopReason, "end_turn");
  assert.match(JSON.stringify(provider.requests.at(-1).messages), /the site is frozen/);
  const updates = result.events.filter((event) => event.kind === "tool_update");
  assert.equal(updates.at(-1).data.status, "failed");
});

test("what is too large is refused at once, and half an emoji is sent", async (t) => {
  const { rune, provider, workspace } = await fixture(t, [
    { toolCalls: [{ id: "c1", name: "floods", arguments: {} }] },
    { text: "one" },
    { toolCalls: [{ id: "c2", name: "cuts", arguments: {} }] },
    { text: "two" },
  ]);
  const large = "x".repeat(8 * 1024 * 1024);
  const floods = tool({ name: "floods", description: "Read a log.", execute: () => large });
  const cuts = tool({ name: "cuts", description: "Cut a text.", execute: () => "smile \u{1f600}".slice(0, 7) });
  const session = await rune.session({ cwd: workspace, tools: [floods, cuts] });
  await assert.rejects(session.prompt(large), (error) => {
    assert.equal(error.code, "TOO_LARGE");
    assert.match(error.message, /at most 8388608/);
    return true;
  });
  // Rune would wait 300 seconds for an answer that never comes.
  assert.equal((await session.prompt("go")).text, "one");
  assert.match(JSON.stringify(provider.requests.at(-1).messages), /returned too much/);
  assert.equal((await session.prompt("go")).text, "two");
  assert.match(JSON.stringify(provider.requests.at(-1).messages), /smile \ufffd/);
});

test("approval goes to the callback", async (t) => {
  // The shipped rules let a read run, and ask before a workflow is written.
  const workflow = ".github/workflows/ci.yml";
  const { rune, provider, workspace } = await fixture(t, [
    { toolCalls: [{ id: "c1", name: "read_file", arguments: { path: "notes.txt" } }] },
    { toolCalls: [{ id: "c2", name: "write_file", arguments: { path: workflow, content: "on: push\n" } }] },
    { text: "done" },
  ]);
  const asked = [];
  const session = await rune.session({
    cwd: workspace,
    approve: async (request) => {
      asked.push(request.tool);
      return true;
    },
  });
  await session.prompt("add the workflow");
  assert.deepEqual(asked, ["write_file"]);
  assert.match(JSON.stringify(provider.requests.at(-1).messages), /alpha/);
  assert.ok(existsSync(join(workspace, workflow)));
});

test("steering reaches a running turn", async (t) => {
  const { rune, provider, workspace } = await fixture(t, [
    { toolCalls: [{ id: "c1", name: "slow", arguments: {} }] },
    { text: "finished" },
  ]);
  let release;
  const released = new Promise((done) => {
    release = done;
  });
  let started;
  const running = new Promise((done) => {
    started = done;
  });
  const slow = tool({
    name: "slow",
    description: "Wait for the test.",
    readOnly: true,
    execute: async () => {
      started();
      await released;
      return "released";
    },
  });
  const session = await rune.session({ cwd: workspace, tools: [slow] });
  await assert.rejects(session.steer("too early"), (error) => {
    assert.ok(error instanceof RuneRequestError);
    assert.equal(error.data.code, "no_turn");
    return true;
  });
  const turn = session.prompt("go");
  await running;
  await session.steer("also mention the release");
  release();
  const result = await turn;
  assert.equal(result.stopReason, "end_turn");
  assert.match(JSON.stringify(provider.requests.at(-1).messages), /also mention the release/);
});

test("a tool is told when its turn is stopped", async (t) => {
  const { rune, workspace } = await fixture(t, [{ toolCalls: [{ id: "c1", name: "deploy", arguments: {} }] }]);
  let session;
  let told;
  const aborted = new Promise((done) => {
    told = done;
  });
  const deploy = tool({
    name: "deploy",
    description: "Deploy the site.",
    execute: (_args, { signal }) => {
      signal.addEventListener("abort", () => told("told"));
      session.cancel();
      return aborted;
    },
  });
  session = await rune.session({ cwd: workspace, tools: [deploy] });
  assert.equal((await session.prompt("deploy")).stopReason, "cancelled");
  assert.equal(await aborted, "told");
});

test("an approval that throws ends the prompt with its error", async (t) => {
  const { rune, workspace } = await fixture(t, [
    { toolCalls: [{ id: "c1", name: "write_file", arguments: { path: ".github/workflows/ci.yml", content: "on: push" } }] },
    { text: "an answer" },
  ]);
  const session = await rune.session({
    cwd: workspace,
    approve: () => {
      throw new Error("no such user");
    },
  });
  await session.setMode("ask");
  await assert.rejects(session.prompt("add the workflow"), /no such user/);
  assert.equal((await session.prompt("go on")).text, "an answer");
});

test("a folder that is not there is named", async () => {
  const cwd = join(tmpdir(), "nowhere-at-all");
  const named = (error) => error.code === "OPTIONS" && error.message.includes("nowhere-at-all: there is no such folder");
  await assert.rejects(createRune({ bin, cwd }), named);
  await assert.rejects(ask("go", { bin, cwd }), named);
});

test("a prompt after the program ended is refused", async (t) => {
  const { rune, workspace } = await fixture(t, [{ text: "one" }]);
  const session = await rune.session({ cwd: workspace });
  await session.prompt("first");
  rune.child.kill();
  await rune.exited;
  await assert.rejects(session.prompt("second"), (error) => {
    assert.ok(error instanceof RuneRequestError);
    // Nothing was said, and the greeting is not taken for the reason.
    assert.match(error.message, /^rune exited \(\w+\)$/);
    return true;
  });
  await assert.rejects(session.state(), /rune exited/);
});

test("fork starts a new session from the conversation", async (t) => {
  const { rune, workspace } = await fixture(t, [{ text: "one" }]);
  const session = await rune.session({ cwd: workspace });
  await session.prompt("first");
  const forked = await session.fork();
  assert.notEqual(forked.id, session.id);
  assert.equal((await forked.state()).messages, 2);
  await forked.prompt("second");
  assert.equal((await forked.state()).messages, 4);
  assert.equal((await session.state()).messages, 2);
});

test("a malformed tool fails where it is written", () => {
  assert.throws(() => tool({ name: "no spaces", description: "x", execute() {} }), /letters, digits/);
  assert.throws(() => tool({ name: "ok", description: " ", execute() {} }), /description/);
  assert.throws(() => tool({ name: "ok", description: "x" }), /execute/);
  assert.throws(
    () => tool({ name: "ok", description: "x", parameters: { type: "string" }, execute() {} }),
    /type object/,
  );
});
