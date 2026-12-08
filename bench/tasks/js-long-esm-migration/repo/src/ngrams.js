"use strict";

const { words } = require("./tokenize.js");

function ngrams(text, n = 2) {
  const list = words(text);
  const out = [];
  for (let i = 0; i + n <= list.length; i++) out.push(list.slice(i, i + n).join(" "));
  return out;
}

function commonNgrams(text, n = 2, limit = 3) {
  const counts = new Map();
  for (const gram of ngrams(text, n)) counts.set(gram, (counts.get(gram) || 0) + 1);
  return [...counts]
    .filter(([, c]) => c > 1)
    .sort((a, b) => b[1] - a[1] || (a[0] < b[0] ? -1 : 1))
    .slice(0, limit)
    .map(([gram]) => gram);
}

module.exports = { ngrams, commonNgrams };
