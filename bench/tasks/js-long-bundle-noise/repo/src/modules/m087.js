// @name m087
// @requires m057

const cache = {};
let hits = 0;

function m087(input) {
  if (input === undefined || input === null) return 87;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m057 = require("m057").m057;
  cache[input] = (input + m057(input)) % 1000;
  return cache[input];
}

exports.m087 = m087;
exports.hits = () => hits;
