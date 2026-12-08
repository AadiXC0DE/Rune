// @name m104
// @requires m092

const cache = {};
let hits = 0;

function m104(input) {
  if (input === undefined || input === null) return 104;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m092 = require("m092").m092;
  cache[input] = (input + m092(input)) % 1000;
  return cache[input];
}

exports.m104 = m104;
exports.hits = () => hits;
