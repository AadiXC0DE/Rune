"use strict";

function groupBy(items, keyOf) {
  const out = {};
  for (const item of items) {
    const key = keyOf(item);
    (out[key] ||= []).push(item);
  }
  return out;
}

/** Stable sort on several keys; a key written "-name" sorts that key descending. */
function sortBy(items, ...keys) {
  const specs = keys.map((k) => (k.startsWith("-") ? { key: k.slice(1), dir: -1 } : { key: k, dir: 1 }));
  return items
    .map((item, index) => ({ item, index }))
    .sort((a, b) => {
      for (const { key, dir } of specs) {
        if (a.item[key] < b.item[key]) return -dir;
        if (a.item[key] > b.item[key]) return dir;
      }
      return a.index - b.index;
    })
    .map((entry) => entry.item);
}

/** Numbers from start up to, but not including, end; a negative step counts down. */
function range(start, end, step = 1) {
  if (step === 0) throw new RangeError("step must not be zero");
  const out = [];
  if (step > 0) {
    for (let i = start; i < end; i += step) out.push(i);
  } else {
    for (let i = start; i > end; i += step) out.push(i);
  }
  return out;
}

/** Tuples of the i-th elements, as many as the shortest array has. */
function zip(...arrays) {
  if (arrays.length === 0) return [];
  const length = Math.min(...arrays.map((a) => a.length));
  return Array.from({ length }, (_, i) => arrays.map((a) => a[i]));
}

module.exports = { groupBy, sortBy, range, zip };
