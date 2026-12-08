// @name m080
// @requires m052

const cache = {};
let hits = 0;

function m080(input) {
  if (input === undefined || input === null) return 80;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m052 = require("m052").m052;
  cache[input] = (input + m052(input)) % 1000;
  return cache[input];
}

exports.m080 = m080;
exports.hits = () => hits;
