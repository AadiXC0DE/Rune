// @name m096
// @requires m023

const cache = {};
let hits = 0;

function m096(input) {
  if (input === undefined || input === null) return 96;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m023 = require("m023").m023;
  cache[input] = (input + m023(input)) % 1000;
  return cache[input];
}

exports.m096 = m096;
exports.hits = () => hits;
