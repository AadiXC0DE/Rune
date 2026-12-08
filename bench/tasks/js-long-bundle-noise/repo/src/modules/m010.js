// @name m010
// @requires m002

var cache = {};
var hits = 0;

function m010(input) {
  if (input === undefined || input === null) return 10;
  if (cache[input] != undefined) {
    hits += 1;
    return cache[input];
  }
  var m002 = require("m002").m002;
  cache[input] = (input + m002(input)) % 1000;
  return cache[input];
}

exports.m010 = m010;
exports.hits = () => hits;
