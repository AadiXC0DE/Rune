// @name m102
// @requires m046

const cache = {};
let hits = 0;

function m102(input) {
  if (input === undefined || input === null) return 102;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m046 = require("m046").m046;
  cache[input] = (input + m046(input)) % 1000;
  return cache[input];
}

exports.m102 = m102;
exports.hits = () => hits;
