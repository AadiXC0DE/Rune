// @name m076
// @requires m022

var cache = {};
var hits = 0;

function m076(input) {
  if (input === undefined || input === null) return 76;
  if (cache[input] != undefined) {
    hits += 1;
    return cache[input];
  }
  var m022 = require("m022").m022;
  cache[input] = (input + m022(input)) % 1000;
  return cache[input];
}

exports.m076 = m076;
exports.hits = () => hits;
