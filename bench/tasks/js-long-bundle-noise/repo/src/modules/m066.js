// @name m066
// @requires m006

const cache = {};
let hits = 0;

function m066(input) {
  if (input === undefined || input === null) return 66;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m006 = require("m006").m006;
  cache[input] = (input + m006(input)) % 1000;
  return cache[input];
}

exports.m066 = m066;
exports.hits = () => hits;
