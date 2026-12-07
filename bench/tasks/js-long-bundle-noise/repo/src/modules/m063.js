// @name m063
// @requires m021,m031,m037

var cache = {};
var hits = 0;

function m063(input) {
  if (input === undefined || input === null) return 63;
  if (cache[input] != undefined) {
    hits += 1;
    return cache[input];
  }
  var m021 = require("m021").m021;
  var m031 = require("m031").m031;
  cache[input] = (input + m021(input) + m031(input)) % 1000;
  return cache[input];
}

exports.m063 = m063;
exports.hits = () => hits;
