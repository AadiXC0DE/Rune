// @name m064
// @requires m021

var cache = {};
var hits = 0;

function m064(input) {
  if (input === undefined || input === null) return 64;
  if (cache[input] != undefined) {
    hits += 1;
    return cache[input];
  }
  var m021 = require("m021").m021;
  cache[input] = (input + m021(input)) % 1000;
  return cache[input];
}

exports.m064 = m064;
exports.hits = () => hits;
