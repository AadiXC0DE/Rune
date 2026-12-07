// @name m105
// @requires m035

const cache = {};
let hits = 0;

function m105(input) {
  if (input === undefined || input === null) return 105;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m035 = require("m035").m035;
  cache[input] = (input + m035(input)) % 1000;
  return cache[input];
}

exports.m105 = m105;
exports.hits = () => hits;
