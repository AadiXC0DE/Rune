// @name m077
// @requires m019, m025, m038,

const cache = {};
let hits = 0;

function m077(input) {
  if (input === undefined || input === null) return 77;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  const m019 = require("m019").m019;
  const m025 = require("m025").m025;
  cache[input] = (input + m019(input) + m025(input)) % 1000;
  return cache[input];
}

exports.m077 = m077;
exports.hits = () => hits;
