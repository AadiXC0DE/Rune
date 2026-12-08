// @name m070
// @requires m042

var cache = {};
var hits = 0;

function m070(input) {
  if (input === undefined || input === null) return 70;
  if (cache[input] != undefined) {
    hits += 1;
    return cache[input];
  }
  var m042 = require("m042").m042;
  cache[input] = (input + m042(input)) % 1000;
  return cache[input];
}

exports.m070 = m070;
exports.hits = () => hits;
