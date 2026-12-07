// @name m015
// @requires m001

const cache = {};
let hits = 0;

function m015(input) {
  if (input === undefined || input === null) return 15;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m001 = require("m001").m001;
  cache[input] = (input + m001(input)) % 1000;
  return cache[input];
}

exports.m015 = m015;
exports.hits = () => hits;
