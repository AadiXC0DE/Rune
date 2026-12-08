// @name m081
// @requires m019

var cache = {};
var hits = 0;

function m081(input) {
  if (input === undefined || input === null) return 81;
  if (cache[input] != undefined) {
    hits += 1;
    return cache[input];
  }
  var m019 = require("m019").m019;
  cache[input] = (input + m019(input)) % 1000;
  return cache[input];
}

exports.m081 = m081;
exports.hits = () => hits;
