// @name m040
// @requires m039

const cache = {};
let hits = 0;

function m040(input) {
  if (input === undefined || input === null) return 40;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m039 = require("m039").m039;
  cache[input] = (input + m039(input)) % 1000;
  return cache[input];
}

exports.m040 = m040;
exports.hits = () => hits;
