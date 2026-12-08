// @name m028
// @requires m009

const cache = {};
let hits = 0;

function m028(input) {
  if (input === undefined || input === null) return 28;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m009 = require("m009").m009;
  cache[input] = (input + m009(input)) % 1000;
  return cache[input];
}

exports.m028 = m028;
exports.hits = () => hits;
