// Runs review-bot.mjs against the built binary and a scripted endpoint.

import assert from "node:assert/strict";
import { execFile, execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const here = fileURLToPath(new URL(".", import.meta.url));
const root = resolve(here, "..", "..");
const bin =
  process.env.RUNE_BINARY ??
  join(process.env.CARGO_TARGET_DIR ?? join(root, "target"), "debug", process.platform === "win32" ? "rune.exe" : "rune");

/** Serves one scripted turn per request; the last turn repeats. */
async function scripted(turns) {
  const requests = [];
  const server = createServer((request, response) => {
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
          choices: [{ index: 0, delta: { tool_calls: [{ index, id: call.id, type: "function", function: { name: call.name, arguments: JSON.stringify(call.arguments) } }] } }],
        }),
      );
      events.push({ choices: [{ index: 0, delta: {}, finish_reason: calls.length ? "tool_calls" : "stop" }] });
      events.push({ choices: [], usage: { prompt_tokens: 12, completion_tokens: 3 } });
      response.writeHead(200, { "content-type": "text/event-stream" });
      response.end(events.map((event) => `data: ${JSON.stringify(event)}\n\n`).join("") + "data: [DONE]\n\n");
    });
  });
  await new Promise((done) => server.listen(0, "127.0.0.1", done));
  const { port } = server.address();
  return { requests, baseUrl: `http://127.0.0.1:${port}/v1`, close: () => new Promise((done) => server.close(done)) };
}

test("the review bot prints the comments the model posted", async (t) => {
  const provider = await scripted([
    {
      toolCalls: [
        { id: "c1", name: "postComment", arguments: { file: "app.js", line: 2, body: "A negative total is never checked." } },
        { id: "c2", name: "postComment", arguments: { file: "app.js", line: 3, body: "No test covers the discount." } },
      ],
    },
    { text: "Two comments posted." },
  ]);
  const dir = mkdtempSync(join(tmpdir(), "rune-review-bot-"));
  t.after(async () => {
    await provider.close();
    rmSync(dir, { recursive: true, force: true });
  });
  const repository = join(dir, "repo");
  mkdirSync(repository);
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
    RUNE_API_KEY_ENV: "RUNE_EXAMPLES_TEST_KEY",
    RUNE_EXAMPLES_TEST_KEY: "test-key",
    RUNE_BIN: bin,
    GIT_AUTHOR_NAME: "Example",
    GIT_AUTHOR_EMAIL: "example@example.invalid",
    GIT_COMMITTER_NAME: "Example",
    GIT_COMMITTER_EMAIL: "example@example.invalid",
    PATH: process.env.PATH ?? "",
  };
  for (const name of ["SystemRoot", "windir", "TEMP", "TMP"]) {
    if (process.env[name]) env[name] = process.env[name];
  }
  const git = (...args) => execFileSync("git", args, { cwd: repository, env });
  writeFileSync(join(repository, "app.js"), "export const total = (price) => price;\n");
  git("init", "-q");
  git("config", "core.autocrlf", "false");
  git("add", "-A");
  git("commit", "-q", "-m", "start");
  writeFileSync(
    join(repository, "app.js"),
    "export const total = (price, discount) =>\n  price - discount;\n// discount applies to members\n",
  );

  const { stdout, stderr, code } = await new Promise((done) => {
    execFile(process.execPath, [join(here, "review-bot.mjs"), repository], { env, timeout: 120_000 }, (error, out, err) =>
      done({ stdout: out, stderr: err, code: error ? error.code : 0 }),
    );
  });
  assert.equal(code, 0, stderr);
  assert.deepEqual(JSON.parse(stdout), [
    { file: "app.js", line: 2, body: "A negative total is never checked." },
    { file: "app.js", line: 3, body: "No test covers the discount." },
  ]);
  const offered = provider.requests[0].tools.map((entry) => entry.function.name);
  assert.ok(offered.includes("postComment"));
  assert.match(JSON.stringify(provider.requests[0].messages), /price - discount/);
});
