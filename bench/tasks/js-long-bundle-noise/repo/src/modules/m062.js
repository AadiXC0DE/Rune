// @name m062
// @requires m002

const cache = {};
let hits = 0;

function m062(input) {
  if (input === undefined || input === null) return 62;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m002 = require("m002").m002;
  cache[input] = (input + m002(input)) % 1000;
  return cache[input];
}

exports.m062 = m062;
exports.hits = () => hits;
