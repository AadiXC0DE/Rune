// @name m037
// @requires m003

var cache = {};
var hits = 0;

function m037(input) {
  if (input === undefined || input === null) return 37;
  if (cache[input] != undefined) {
    hits += 1;
    return cache[input];
  }
  var m003 = require("m003").m003;
  cache[input] = (input + m003(input)) % 1000;
  return cache[input];
}

exports.m037 = m037;
exports.hits = () => hits;
