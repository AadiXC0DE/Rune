// @name m046
// @requires m038

var cache = {};
var hits = 0;

function m046(input) {
  if (input === undefined || input === null) return 46;
  if (cache[input] != undefined) {
    hits += 1;
    return cache[input];
  }
  var m038 = require("m038").m038;
  cache[input] = (input + m038(input)) % 1000;
  return cache[input];
}

exports.m046 = m046;
exports.hits = () => hits;
