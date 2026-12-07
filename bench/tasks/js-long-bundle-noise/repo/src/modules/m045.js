// @name m045
// @requires m003

var cache = {};
var hits = 0;

function m045(input) {
  if (input === undefined || input === null) return 45;
  if (cache[input] != undefined) {
    hits += 1;
    return cache[input];
  }
  var m003 = require("m003").m003;
  cache[input] = (input + m003(input)) % 1000;
  return cache[input];
}

exports.m045 = m045;
exports.hits = () => hits;
