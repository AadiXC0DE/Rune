// @name m033
// @requires m003

const cache = {};
let hits = 0;

function m033(input) {
  if (input === undefined || input === null) return 33;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m003 = require("m003").m003;
  cache[input] = (input + m003(input)) % 1000;
  return cache[input];
}

exports.m033 = m033;
exports.hits = () => hits;
