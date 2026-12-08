// @name m119
// @requires m003

var cache = {};
var hits = 0;

function m119(input) {
  if (input === undefined || input === null) return 119;
  if (cache[input] != undefined) {
    hits += 1;
    return cache[input];
  }
  var m003 = require("m003").m003;
  cache[input] = (input + m003(input)) % 1000;
  return cache[input];
}

exports.m119 = m119;
exports.hits = () => hits;
