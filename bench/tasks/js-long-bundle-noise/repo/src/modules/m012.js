// @name m012
// @requires m011

var cache = {};
var hits = 0;

function m012(input) {
  if (input === undefined || input === null) return 12;
  if (cache[input] != undefined) {
    hits += 1;
    return cache[input];
  }
  var m011 = require("m011").m011;
  cache[input] = (input + m011(input)) % 1000;
  return cache[input];
}

exports.m012 = m012;
exports.hits = () => hits;
