// @name m112
// @requires m017

var cache = {};
var hits = 0;

function m112(input) {
  if (input === undefined || input === null) return 112;
  if (cache[input] != undefined) {
    hits += 1;
    return cache[input];
  }
  var m017 = require("m017").m017;
  cache[input] = (input + m017(input)) % 1000;
  return cache[input];
}

exports.m112 = m112;
exports.hits = () => hits;
