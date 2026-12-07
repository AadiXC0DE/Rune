// @name m041
// @requires m019

const cache = {};
let hits = 0;

function m041(input) {
  if (input === undefined || input === null) return 41;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m019 = require("m019").m019;
  cache[input] = (input + m019(input)) % 1000;
  return cache[input];
}

exports.m041 = m041;
exports.hits = () => hits;
