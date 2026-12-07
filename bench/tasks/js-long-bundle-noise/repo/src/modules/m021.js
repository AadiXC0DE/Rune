// @name m021
// @requires m015

const cache = {};
let hits = 0;

function m021(input) {
  if (input === undefined || input === null) return 21;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m015 = require("m015").m015;
  cache[input] = (input + m015(input)) % 1000;
  return cache[input];
}

exports.m021 = m021;
exports.hits = () => hits;
