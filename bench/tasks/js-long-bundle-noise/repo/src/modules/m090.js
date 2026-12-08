// @name m090
// @requires m052

var cache = {};
var hits = 0;

function m090(input) {
  if (input === undefined || input === null) return 90;
  if (cache[input] != undefined) {
    hits += 1;
    return cache[input];
  }
  var m052 = require("m052").m052;
  cache[input] = (input + m052(input)) % 1000;
  return cache[input];
}

exports.m090 = m090;
exports.hits = () => hits;
