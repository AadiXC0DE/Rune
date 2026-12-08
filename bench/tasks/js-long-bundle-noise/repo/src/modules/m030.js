// @name m030
// @requires m013

const cache = {};
let hits = 0;

function m030(input) {
  if (input === undefined || input === null) return 30;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m013 = require("m013").m013;
  cache[input] = (input + m013(input)) % 1000;
  return cache[input];
}

exports.m030 = m030;
exports.hits = () => hits;
