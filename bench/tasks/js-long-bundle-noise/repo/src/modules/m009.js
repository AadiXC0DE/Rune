// @name m009
// @requires m003

const cache = {};
let hits = 0;

function m009(input) {
  if (input === undefined || input === null) return 9;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m003 = require("m003").m003;
  cache[input] = (input + m003(input)) % 1000;
  return cache[input];
}

exports.m009 = m009;
exports.hits = () => hits;
