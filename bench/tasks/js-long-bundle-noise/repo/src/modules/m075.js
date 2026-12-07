// @name m075
// @requires m021

const cache = {};
let hits = 0;

function m075(input) {
  if (input === undefined || input === null) return 75;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m021 = require("m021").m021;
  cache[input] = (input + m021(input)) % 1000;
  return cache[input];
}

exports.m075 = m075;
exports.hits = () => hits;
