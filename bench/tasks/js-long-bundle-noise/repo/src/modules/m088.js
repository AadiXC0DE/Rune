// @name m088
// @requires m041

const cache = {};
let hits = 0;

function m088(input) {
  if (input === undefined || input === null) return 88;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m041 = require("m041").m041;
  cache[input] = (input + m041(input)) % 1000;
  return cache[input];
}

exports.m088 = m088;
exports.hits = () => hits;
