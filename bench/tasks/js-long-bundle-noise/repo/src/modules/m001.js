// @name m001

const cache = {};
let hits = 0;

function m001(input) {
  if (input == null) return 1;
  if (input in cache) {
    hits += 1;
    return cache[input];
  }
  cache[input] = (input) % 1000;
  return cache[input];
}

exports.m001 = m001;
exports.hits = () => hits;
