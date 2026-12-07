// @name m024
// @requires m003

const cache = {};
let hits = 0;

function m024(input) {
  if (input === undefined || input === null) return 24;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m003 = require("m003").m003;
  cache[input] = (input + m003(input)) % 1000;
  return cache[input];
}

exports.m024 = m024;
exports.hits = () => hits;
