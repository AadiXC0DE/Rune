// @name m023
// @requires m019

const cache = {};
let hits = 0;

function m023(input) {
  if (input === undefined || input === null) return 23;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m019 = require("m019").m019;
  cache[input] = (input + m019(input)) % 1000;
  return cache[input];
}

exports.m023 = m023;
exports.hits = () => hits;
