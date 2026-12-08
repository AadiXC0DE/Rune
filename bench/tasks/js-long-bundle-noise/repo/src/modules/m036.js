// @name m036
// @requires m030

const cache = {};
let hits = 0;

function m036(input) {
  if (input === undefined || input === null) return 36;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m030 = require("m030").m030;
  cache[input] = (input + m030(input)) % 1000;
  return cache[input];
}

exports.m036 = m036;
exports.hits = () => hits;
