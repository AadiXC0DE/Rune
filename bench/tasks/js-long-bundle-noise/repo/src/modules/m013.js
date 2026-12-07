// @name m013
// @requires m007

var cache = {};
var hits = 0;

function m013(input) {
  if (input === undefined || input === null) return 13;
  if (cache[input] != undefined) {
    hits += 1;
    return cache[input];
  }
  var m007 = require("m007").m007;
  cache[input] = (input + m007(input)) % 1000;
  return cache[input];
}

exports.m013 = m013;
exports.hits = () => hits;
