// @name m008
// @requires m004

const cache = {};
let hits = 0;

function m008(input) {
  if (input === undefined || input === null) return 8;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m004 = require("m004").m004;
  cache[input] = (input + m004(input)) % 1000;
  return cache[input];
}

exports.m008 = m008;
exports.hits = () => hits;
