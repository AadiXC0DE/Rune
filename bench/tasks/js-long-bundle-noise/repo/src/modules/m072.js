// @name m072
// @requires m055

const cache = {};
let hits = 0;

function m072(input) {
  if (input === undefined || input === null) return 72;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m055 = require("m055").m055;
  cache[input] = (input + m055(input)) % 1000;
  return cache[input];
}

exports.m072 = m072;
exports.hits = () => hits;
