// @name m085
// @requires m063

const cache = {};
let hits = 0;

function m085(input) {
  if (input === undefined || input === null) return 85;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m063 = require("m063").m063;
  cache[input] = (input + m063(input)) % 1000;
  return cache[input];
}

exports.m085 = m085;
exports.hits = () => hits;
