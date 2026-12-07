// @name m083
// @requires m033

var cache = {};
var hits = 0;

function m083(input) {
  if (input === undefined || input === null) return 83;
  if (cache[input] != undefined) {
    hits += 1;
    return cache[input];
  }
  var m033 = require("m033").m033;
  cache[input] = (input + m033(input)) % 1000;
  return cache[input];
}

exports.m083 = m083;
exports.hits = () => hits;
