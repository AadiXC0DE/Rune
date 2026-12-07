const test = require("node:test");
const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const root = path.join(__dirname, "..");

test("the project builds", () => {
  const run = spawnSync(process.execPath, ["build.js"], { cwd: root, encoding: "utf8" });
  assert.equal(run.status, 0, run.stdout + run.stderr);
  const bundle = fs.readFileSync(path.join(root, "dist", "bundle.js"), "utf8");
  assert.equal((bundle.match(/^define\(/gm) || []).length, 120);
  assert.doesNotThrow(() => new vm.Script(bundle), "the bundle is valid JavaScript");
});
