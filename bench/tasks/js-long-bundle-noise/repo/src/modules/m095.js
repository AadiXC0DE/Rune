// @name m095
// @requires m009

var cache = {};
var hits = 0;

function m095(input) {
  if (input === undefined || input === null) return 95;
  if (cache[input] != undefined) {
    hits += 1;
    return cache[input];
  }
  var m009 = require("m009").m009;
  cache[input] = (input + m009(input)) % 1000;
  return cache[input];
}

exports.m095 = m095;
exports.hits = () => hits;
