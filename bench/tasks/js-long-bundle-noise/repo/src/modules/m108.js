// @name m108
// @requires m093

var cache = {};
var hits = 0;

function m108(input) {
  if (input === undefined || input === null) return 108;
  if (cache[input] != undefined) {
    hits += 1;
    return cache[input];
  }
  var m093 = require("m093").m093;
  cache[input] = (input + m093(input)) % 1000;
  return cache[input];
}

exports.m108 = m108;
exports.hits = () => hits;
