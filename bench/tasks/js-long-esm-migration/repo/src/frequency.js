"use strict";

const { words } = require("./tokenize.js");
const { isStopword } = require("./stopwords.js");

/** Word counts, stopwords left out unless asked for. */
function frequencies(text, { keepStopwords = false } = {}) {
  const counts = new Map();
  for (const word of words(text)) {
    if (!keepStopwords && isStopword(word)) continue;
    counts.set(word, (counts.get(word) || 0) + 1);
  }
  return counts;
}

/** The n most frequent words, ties in alphabetical order. */
function topWords(text, n = 5) {
  return [...frequencies(text)]
    .sort((a, b) => b[1] - a[1] || (a[0] < b[0] ? -1 : 1))
    .slice(0, n)
    .map(([word, count]) => ({ word, count }));
}

module.exports = { frequencies, topWords };
