// @name m059
// @requires m001

const cache = {};
let hits = 0;

function m059(input) {
  if (input === undefined || input === null) return 59;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m001 = require("m001").m001;
  cache[input] = (input + m001(input)) % 1000;
  return cache[input];
}

exports.m059 = m059;
exports.hits = () => hits;
