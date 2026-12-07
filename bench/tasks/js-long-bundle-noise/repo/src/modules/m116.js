// @name m116
// @requires m005

const cache = {};
let hits = 0;

function m116(input) {
  if (input === undefined || input === null) return 116;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m005 = require("m005").m005;
  cache[input] = (input + m005(input)) % 1000;
  return cache[input];
}

exports.m116 = m116;
exports.hits = () => hits;
