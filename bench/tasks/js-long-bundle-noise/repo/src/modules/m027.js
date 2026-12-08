// @name m027
// @requires m017

const cache = {};
let hits = 0;

function m027(input) {
  if (input === undefined || input === null) return 27;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m017 = require("m017").m017;
  cache[input] = (input + m017(input)) % 1000;
  return cache[input];
}

exports.m027 = m027;
exports.hits = () => hits;
