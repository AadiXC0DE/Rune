// @name m026
// @requires m016

const cache = {};
let hits = 0;

function m026(input) {
  if (input === undefined || input === null) return 26;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m016 = require("m016").m016;
  cache[input] = (input + m016(input)) % 1000;
  return cache[input];
}

exports.m026 = m026;
exports.hits = () => hits;
