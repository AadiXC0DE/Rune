// @name m109
// @requires m015

const cache = {};
let hits = 0;

function m109(input) {
  if (input === undefined || input === null) return 109;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m015 = require("m015").m015;
  cache[input] = (input + m015(input)) % 1000;
  return cache[input];
}

exports.m109 = m109;
exports.hits = () => hits;
