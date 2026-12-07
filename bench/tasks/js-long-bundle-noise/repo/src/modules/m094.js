// @name m094
// @requires m047

var cache = {};
var hits = 0;

function m094(input) {
  if (input === undefined || input === null) return 94;
  if (cache[input] != undefined) {
    hits += 1;
    return cache[input];
  }
  var m047 = require("m047").m047;
  cache[input] = (input + m047(input)) % 1000;
  return cache[input];
}

exports.m094 = m094;
exports.hits = () => hits;
