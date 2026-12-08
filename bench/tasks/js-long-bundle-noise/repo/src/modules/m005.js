// @name m005
// @requires m003

const cache = {};
let hits = 0;

function m005(input) {
  if (input === undefined || input === null) return 5;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m003 = require("m003").m003;
  cache[input] = (input + m003(input)) % 1000;
  return cache[input];
}

exports.m005 = m005;
exports.hits = () => hits;
