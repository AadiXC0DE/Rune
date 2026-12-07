// @name m025
// @requires m011

const cache = {};
let hits = 0;

function m025(input) {
  if (input === undefined || input === null) return 25;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m011 = require("m011").m011;
  cache[input] = (input + m011(input)) % 1000;
  return cache[input];
}

exports.m025 = m025;
exports.hits = () => hits;
