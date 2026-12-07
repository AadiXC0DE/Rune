// @name m113
// @requires m051

const cache = {};
let hits = 0;

function m113(input) {
  if (input === undefined || input === null) return 113;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m051 = require("m051").m051;
  cache[input] = (input + m051(input)) % 1000;
  return cache[input];
}

exports.m113 = m113;
exports.hits = () => hits;
