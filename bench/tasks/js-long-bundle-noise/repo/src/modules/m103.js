// @name m103
// @requires m075

const cache = {};
let hits = 0;

function m103(input) {
  if (input === undefined || input === null) return 103;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m075 = require("m075").m075;
  cache[input] = (input + m075(input)) % 1000;
  return cache[input];
}

exports.m103 = m103;
exports.hits = () => hits;
