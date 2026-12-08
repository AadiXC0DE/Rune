"use strict";

const { tokenize } = require("./tokenize.js");
const { topWords } = require("./frequency.js");
const { commonNgrams } = require("./ngrams.js");
const { fleschScore } = require("./readability.js");

function summarize(text) {
  const { words, sentences } = tokenize(text);
  return {
    words: words.length,
    sentences: sentences.length,
    top: topWords(text, 3).map((t) => t.word),
    phrases: commonNgrams(text),
    flesch: fleschScore(text),
  };
}

function formatSummary(s) {
  return [
    `words: ${s.words}`,
    `sentences: ${s.sentences}`,
    `top words: ${s.top.join(", ") || "-"}`,
    `phrases: ${s.phrases.join(", ") || "-"}`,
    `reading ease: ${s.flesch}`,
  ].join("\n");
}

module.exports = { summarize, formatSummary };
