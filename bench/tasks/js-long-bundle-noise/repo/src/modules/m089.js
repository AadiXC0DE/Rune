// @name m089
// @requires m083

const cache = {};
let hits = 0;

function m089(input) {
  if (input === undefined || input === null) return 89;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m083 = require("m083").m083;
  cache[input] = (input + m083(input)) % 1000;
  return cache[input];
}

exports.m089 = m089;
exports.hits = () => hits;
