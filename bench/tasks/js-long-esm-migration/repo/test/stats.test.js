import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fleschScore, isStopword, ngrams, summarize, topWords, words } from "../src/index.js";

const pkg = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8"));

test("the package is an ES module package", () => {
  assert.equal(pkg.type, "module");
});

test("words and stopwords", () => {
  assert.deepEqual(words("It's the cat's hat!"), ["it's", "the", "cat's", "hat"]);
  assert.equal(isStopword("The"), true);
});

test("frequencies and ngrams", () => {
  assert.deepEqual(topWords("red fish blue fish red fish", 2), [{ word: "fish", count: 3 }, { word: "red", count: 2 }]);
  assert.deepEqual(ngrams("a b c"), ["a b", "b c"]);
});

test("summary", () => {
  const s = summarize("The cat sat. The cat ran!");
  assert.equal(s.sentences, 2);
  assert.deepEqual(s.top, ["cat", "ran", "sat"]);
  assert.equal(typeof fleschScore("Short words help."), "number");
});
