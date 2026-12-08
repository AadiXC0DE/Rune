const test = require("node:test");
const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const vm = require("node:vm");

const root = path.join(__dirname, "..");
const { bundle } = require(path.join(root, "build.js"));

function fixture(files) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "bundle-"));
  for (const [name, text] of Object.entries(files)) fs.writeFileSync(path.join(dir, name), text);
  return dir;
}

function mod(name, requires) {
  const head = `// @name ${name}\n` + (requires === undefined ? "" : `// @requires ${requires}\n`);
  return head + `exports.value = ${JSON.stringify(name)};\n`;
}

function before(order, a, b) {
  return order.indexOf(a) < order.indexOf(b);
}

test("shared dependencies are not cycles", () => {
  const dir = fixture({ "a.js": mod("a", "b, c"), "b.js": mod("b", "d"), "c.js": mod("c", "d"), "d.js": mod("d") });
  const result = bundle(dir);
  assert.equal(result.ok, true, result.log.join("\n"));
  assert.deepEqual(result.order, ["d", "b", "c", "a"]);
});

test("requires lists tolerate spacing and a trailing comma", () => {
  const dir = fixture({ "x.js": mod("x", "  y ,z,"), "y.js": mod("y"), "z.js": mod("z", "y,") });
  const result = bundle(dir);
  assert.equal(result.ok, true, result.log.join("\n"));
  assert.deepEqual(result.order, ["y", "z", "x"]);
  assert.match(result.code, /define\("x", \["y","z"\]/);
});

test("real cycles and unknown modules still fail", () => {
  const cyc = bundle(fixture({ "p.js": mod("p", "q"), "q.js": mod("q", "r"), "r.js": mod("r", "p") }));
  assert.equal(cyc.ok, false);
  assert.ok(cyc.log.some((l) => l === "error: dependency cycle: p -> q -> r -> p"), cyc.log.join("\n"));
  const missing = bundle(fixture({ "p.js": mod("p", "nope") }));
  assert.equal(missing.ok, false);
  assert.ok(missing.log.includes("error: p.js: unknown module 'nope'"));
});

test("the project bundle has every module once, after what it needs", () => {
  const result = bundle(path.join(root, "src", "modules"));
  assert.equal(result.ok, true);
  assert.equal(result.order.length, 120);
  assert.equal(new Set(result.order).size, 120);
  const warnings = result.log.filter((l) => l.startsWith("warning:")).length;
  assert.ok(warnings > 100, "lint warnings are still reported");
  for (const file of fs.readdirSync(path.join(root, "src", "modules"))) {
    const text = fs.readFileSync(path.join(root, "src", "modules", file), "utf8");
    const name = text.match(/^\/\/ @name (.+)$/m)[1];
    const line = text.match(/^\/\/ @requires (.*)$/m);
    const deps = line ? line[1].split(",").map((s) => s.trim()).filter(Boolean) : [];
    for (const dep of deps) assert.ok(before(result.order, dep, name), `${dep} before ${name}`);
  }
});

test("the bundle runs", () => {
  const run = spawnSync(process.execPath, ["build.js"], { cwd: root, encoding: "utf8" });
  assert.equal(run.status, 0);
  const code = fs.readFileSync(path.join(root, "dist", "bundle.js"), "utf8");
  const registry = new Map();
  const loaded = new Map();
  function load(name) {
    if (!loaded.has(name)) {
      const exports = {};
      loaded.set(name, exports);
      registry.get(name)((dep) => load(dep), exports);
    }
    return loaded.get(name);
  }
  vm.runInNewContext(code, { define: (name, deps, factory) => registry.set(name, factory) });
  assert.equal(registry.size, 120);
  const values = [];
  for (const name of ["m001", "m050", "m063", "m077", "m120"]) values.push(load(name)[name](7));
  assert.ok(values.every((v) => Number.isInteger(v)), String(values));
  assert.equal(JSON.stringify(load("m101").escapes), JSON.stringify({ dollar: "$$", quote: "$'" }));
});
