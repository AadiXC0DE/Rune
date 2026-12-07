// @name m117
// @requires m063

var cache = {};
var hits = 0;

function m117(input) {
  if (input === undefined || input === null) return 117;
  if (cache[input] != undefined) {
    hits += 1;
    return cache[input];
  }
  var m063 = require("m063").m063;
  cache[input] = (input + m063(input)) % 1000;
  return cache[input];
}

exports.m117 = m117;
exports.hits = () => hits;
