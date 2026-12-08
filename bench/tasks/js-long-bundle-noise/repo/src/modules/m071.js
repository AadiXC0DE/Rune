// @name m071
// @requires m053

const cache = {};
let hits = 0;

function m071(input) {
  if (input === undefined || input === null) return 71;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m053 = require("m053").m053;
  cache[input] = (input + m053(input)) % 1000;
  return cache[input];
}

exports.m071 = m071;
exports.hits = () => hits;
