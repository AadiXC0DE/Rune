// @name m060
// @requires m001

const cache = {};
let hits = 0;

function m060(input) {
  if (input === undefined || input === null) return 60;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m001 = require("m001").m001;
  cache[input] = (input + m001(input)) % 1000;
  return cache[input];
}

exports.m060 = m060;
exports.hits = () => hits;
