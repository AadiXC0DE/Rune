// @name m093
// @requires m063

var cache = {};
var hits = 0;

function m093(input) {
  if (input === undefined || input === null) return 93;
  if (cache[input] != undefined) {
    hits += 1;
    return cache[input];
  }
  var m063 = require("m063").m063;
  cache[input] = (input + m063(input)) % 1000;
  return cache[input];
}

exports.m093 = m093;
exports.hits = () => hits;
