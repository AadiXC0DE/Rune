"use strict";
// Bundles src/modules/*.js into dist/bundle.js in dependency order.
//
// Each module names itself with a `// @name` line and lists what it needs with an optional
// `// @requires a, b` line. Lint findings are printed as warnings and never stop the build.

const fs = require("node:fs");
const path = require("node:path");

function parseModule(file, text) {
  const nameLine = text.match(/^\/\/ @name (.+)$/m);
  const requiresLine = text.match(/^\/\/ @requires (.*)$/m);
  const requires = requiresLine
    ? requiresLine[1].split(",").map((s) => s.trim()).filter((s) => s !== "")
    : [];
  return {
    file,
    name: nameLine ? nameLine[1].trim() : path.basename(file, ".js"),
    requires,
    text,
  };
}

function lint(mod, log) {
  mod.text.split("\n").forEach((line, index) => {
    const where = `${mod.file}:${index + 1}`;
    if (/^\s*var\s/.test(line)) {
      log.push(`warning: ${where}: prefer let or const over var`);
      log.push(`    | ${line.trim()}`);
    }
    if (/(^|[^=!])==(?!=)/.test(line) || /!=(?!=)/.test(line)) {
      log.push(`warning: ${where}: loose equality`);
      log.push(`    | ${line.trim()}`);
    }
  });
}

function order(mods, log) {
  const byName = new Map(mods.map((m) => [m.name, m]));
  const sorted = [];
  const done = new Set();
  const active = new Set();
  let ok = true;

  function visit(mod, trail) {
    if (done.has(mod.name)) return;
    if (active.has(mod.name)) {
      log.push(`error: dependency cycle: ${[...trail, mod.name].join(" -> ")}`);
      ok = false;
      return;
    }
    active.add(mod.name);
    for (const dep of mod.requires) {
      const target = byName.get(dep);
      if (!target) {
        log.push(`error: ${mod.file}: unknown module '${dep}'`);
        ok = false;
        continue;
      }
      visit(target, [...trail, mod.name]);
    }
    active.delete(mod.name);
    done.add(mod.name);
    sorted.push(mod);
  }

  for (const mod of mods) visit(mod, []);
  return { sorted, ok };
}

const TEMPLATE = "define(__NAME__, __DEPS__, function (require, exports) {\n__BODY__});\n";

function wrap(mod) {
  // Function replacements, so `$` sequences in a module are copied as they are.
  return TEMPLATE.replace("__NAME__", () => JSON.stringify(mod.name))
    .replace("__DEPS__", () => JSON.stringify(mod.requires))
    .replace("__BODY__", () => mod.text);
}

/** Bundles every module in `dir`. Returns the order, the bundle text and the log lines. */
function bundle(dir) {
  const files = fs.readdirSync(dir).filter((f) => f.endsWith(".js")).sort();
  const log = [];
  const mods = files.map((f) => parseModule(f, fs.readFileSync(path.join(dir, f), "utf8")));
  for (const mod of mods) {
    lint(mod, log);
  }
  const { sorted, ok } = order(mods, log);
  let code = `// bundle of ${sorted.length} modules\n`;
  for (const mod of sorted) {
    const piece = wrap(mod);
    log.push(`bundled ${mod.name} (${piece.length} bytes)`);
    code += piece;
  }
  return { ok, order: sorted.map((m) => m.name), code, log };
}

function main() {
  const root = __dirname;
  const result = bundle(path.join(root, "src", "modules"));
  for (const line of result.log) console.log(line);
  const errors = result.log.filter((l) => l.startsWith("error:")).length;
  if (!result.ok) {
    console.log(`build failed with ${errors} error(s)`);
    process.exitCode = 1;
    return;
  }
  fs.mkdirSync(path.join(root, "dist"), { recursive: true });
  fs.writeFileSync(path.join(root, "dist", "bundle.js"), result.code);
  console.log(`wrote dist/bundle.js with ${result.order.length} modules`);
}

module.exports = { bundle, parseModule };

if (require.main === module) main();
