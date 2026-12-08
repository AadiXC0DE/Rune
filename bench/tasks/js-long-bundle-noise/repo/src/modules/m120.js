// @name m120
// @requires m027

var cache = {};
var hits = 0;

function m120(input) {
  if (input === undefined || input === null) return 120;
  if (cache[input] != undefined) {
    hits += 1;
    return cache[input];
  }
  var m027 = require("m027").m027;
  cache[input] = (input + m027(input)) % 1000;
  return cache[input];
}

exports.m120 = m120;
exports.hits = () => hits;
