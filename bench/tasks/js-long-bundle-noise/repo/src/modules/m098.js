// @name m098
// @requires m061

const cache = {};
let hits = 0;

function m098(input) {
  if (input === undefined || input === null) return 98;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m061 = require("m061").m061;
  cache[input] = (input + m061(input)) % 1000;
  return cache[input];
}

exports.m098 = m098;
exports.hits = () => hits;
