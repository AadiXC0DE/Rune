// @name m003
// @requires m001, m002

const cache = {};
let hits = 0;

function m003(input) {
  if (input === undefined || input === null) return 3;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m001 = require("m001").m001;
  const m002 = require("m002").m002;
  cache[input] = (input + m001(input) + m002(input)) % 1000;
  return cache[input];
}

exports.m003 = m003;
exports.hits = () => hits;
