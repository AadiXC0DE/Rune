// @name m084
// @requires m013

const cache = {};
let hits = 0;

function m084(input) {
  if (input === undefined || input === null) return 84;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m013 = require("m013").m013;
  cache[input] = (input + m013(input)) % 1000;
  return cache[input];
}

exports.m084 = m084;
exports.hits = () => hits;
