// @name m091
// @requires m029

const cache = {};
let hits = 0;

function m091(input) {
  if (input === undefined || input === null) return 91;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m029 = require("m029").m029;
  cache[input] = (input + m029(input)) % 1000;
  return cache[input];
}

exports.m091 = m091;
exports.hits = () => hits;
