import test from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { readdirSync, readFileSync, writeFileSync, mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import * as lib from "../src/index.js";

const root = fileURLToPath(new URL("..", import.meta.url));

function sources() {
  const out = [];
  for (const dir of ["src", "bin"]) {
    for (const name of readdirSync(join(root, dir))) {
      if (name.endsWith(".js") || name.endsWith(".cjs") || name.endsWith(".mjs")) out.push(join(dir, name));
    }
  }
  return out;
}

test("no CommonJS is left in src or bin", () => {
  const files = sources();
  assert.ok(files.length >= 8, files.join(", "));
  for (const file of files) {
    assert.ok(file.endsWith(".js"), `${file} keeps the .js name`);
    const text = readFileSync(join(root, file), "utf8");
    assert.doesNotMatch(text, /\brequire\s*\(/, file);
    assert.doesNotMatch(text, /module\.exports|\bexports\.\w+\s*=/, file);
    assert.doesNotMatch(text, /__dirname|__filename|createRequire/, file);
    if (file !== join("bin", "cli.js")) assert.match(text, /^export /m, file);
  }
});

test("every function is a named export of the index", () => {
  const names = [
    "words", "sentences", "tokenize", "isStopword", "stopwordCount", "frequencies", "topWords",
    "ngrams", "commonNgrams", "syllables", "fleschScore", "summarize", "formatSummary",
  ];
  for (const name of names) assert.equal(typeof lib[name], "function", name);
  assert.equal(lib.default, undefined);
});

test("behaviour is unchanged", () => {
  assert.equal(lib.stopwordCount(), 36);
  assert.equal(lib.syllables("table"), 1);
  assert.equal(lib.syllables("banana"), 3);
  assert.equal(lib.fleschScore("The cat sat on the mat."), 116.1);
  assert.deepEqual(lib.sentences("One. Two!  Three? ..."), ["One.", "Two!", "Three?"]);
  assert.deepEqual(lib.commonNgrams("to be or not to be to be"), ["to be"]);
  const counts = lib.frequencies("The THE the dog", { keepStopwords: true });
  assert.equal(counts.get("the"), 3);
});

test("the command line tool still works", () => {
  const dir = mkdtempSync(join(tmpdir(), "textstats-"));
  const file = join(dir, "in.txt");
  writeFileSync(file, "Green eggs and ham. I like green eggs and ham!");
  const run = spawnSync(process.execPath, [join(root, "bin", "cli.js"), file], { encoding: "utf8" });
  assert.equal(run.status, 0, run.stderr);
  assert.equal(run.stdout, [
    "words: 10",
    "sentences: 2",
    "top words: eggs, green, ham",
    "phrases: and ham, eggs and, green eggs",
    `reading ease: ${lib.fleschScore("Green eggs and ham. I like green eggs and ham!")}`,
  ].join("\n") + "\n");
  const bad = spawnSync(process.execPath, [join(root, "bin", "cli.js")], { encoding: "utf8" });
  assert.equal(bad.status, 2);
});
