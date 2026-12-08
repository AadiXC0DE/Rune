// @name m114
// @requires m006

const cache = {};
let hits = 0;

function m114(input) {
  if (input === undefined || input === null) return 114;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m006 = require("m006").m006;
  cache[input] = (input + m006(input)) % 1000;
  return cache[input];
}

exports.m114 = m114;
exports.hits = () => hits;
