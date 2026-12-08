// @name m118
// @requires m065

var cache = {};
var hits = 0;

function m118(input) {
  if (input === undefined || input === null) return 118;
  if (cache[input] != undefined) {
    hits += 1;
    return cache[input];
  }
  var m065 = require("m065").m065;
  cache[input] = (input + m065(input)) % 1000;
  return cache[input];
}

exports.m118 = m118;
exports.hits = () => hits;
