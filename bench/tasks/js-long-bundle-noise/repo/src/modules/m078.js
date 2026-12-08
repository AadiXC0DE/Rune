// @name m078
// @requires m023

const cache = {};
let hits = 0;

function m078(input) {
  if (input === undefined || input === null) return 78;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m023 = require("m023").m023;
  cache[input] = (input + m023(input)) % 1000;
  return cache[input];
}

exports.m078 = m078;
exports.hits = () => hits;
