// @name m061
// @requires m059

const cache = {};
let hits = 0;

function m061(input) {
  if (input === undefined || input === null) return 61;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m059 = require("m059").m059;
  cache[input] = (input + m059(input)) % 1000;
  return cache[input];
}

exports.m061 = m061;
exports.hits = () => hits;
