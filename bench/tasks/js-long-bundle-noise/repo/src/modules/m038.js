// @name m038
// @requires m027

const cache = {};
let hits = 0;

function m038(input) {
  if (input === undefined || input === null) return 38;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m027 = require("m027").m027;
  cache[input] = (input + m027(input)) % 1000;
  return cache[input];
}

exports.m038 = m038;
exports.hits = () => hits;
