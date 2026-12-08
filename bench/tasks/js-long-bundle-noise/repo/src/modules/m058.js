// @name m058
// @requires m006

const cache = {};
let hits = 0;

function m058(input) {
  if (input === undefined || input === null) return 58;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m006 = require("m006").m006;
  cache[input] = (input + m006(input)) % 1000;
  return cache[input];
}

exports.m058 = m058;
exports.hits = () => hits;
