// @name m100
// @requires m076

const cache = {};
let hits = 0;

function m100(input) {
  if (input === undefined || input === null) return 100;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m076 = require("m076").m076;
  cache[input] = (input + m076(input)) % 1000;
  return cache[input];
}

exports.m100 = m100;
exports.hits = () => hits;
