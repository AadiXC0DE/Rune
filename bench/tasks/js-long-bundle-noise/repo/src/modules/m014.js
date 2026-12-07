// @name m014
// @requires m010

const cache = {};
let hits = 0;

function m014(input) {
  if (input === undefined || input === null) return 14;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m010 = require("m010").m010;
  cache[input] = (input + m010(input)) % 1000;
  return cache[input];
}

exports.m014 = m014;
exports.hits = () => hits;
