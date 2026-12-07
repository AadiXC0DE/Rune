// @name m022
// @requires m019

var cache = {};
var hits = 0;

function m022(input) {
  if (input === undefined || input === null) return 22;
  if (cache[input] != undefined) {
    hits += 1;
    return cache[input];
  }
  var m019 = require("m019").m019;
  cache[input] = (input + m019(input)) % 1000;
  return cache[input];
}

exports.m022 = m022;
exports.hits = () => hits;
