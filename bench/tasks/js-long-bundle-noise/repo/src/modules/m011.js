// @name m011
// @requires m001

var cache = {};
var hits = 0;

function m011(input) {
  if (input === undefined || input === null) return 11;
  if (cache[input] != undefined) {
    hits += 1;
    return cache[input];
  }
  var m001 = require("m001").m001;
  cache[input] = (input + m001(input)) % 1000;
  return cache[input];
}

exports.m011 = m011;
exports.hits = () => hits;
