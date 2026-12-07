const test = require("node:test");
const assert = require("node:assert/strict");
const { paginate } = require("../src/paginate.js");

const range = (n) => Array.from({ length: n }, (_, i) => i);

test("page counts", () => {
  assert.equal(paginate([], {}).pages, 1);
  assert.equal(paginate(range(20), { perPage: 20 }).pages, 1);
  assert.equal(paginate(range(21), { perPage: 20 }).pages, 2);
  assert.equal(paginate(range(1), { perPage: 5 }).pages, 1);
});

test("pages hold the right items", () => {
  const all = range(45);
  const seen = [];
  for (let page = 1; page <= 5; page++) seen.push(...paginate(all, { page, perPage: 10 }).items);
  assert.deepEqual(seen, all);
  assert.deepEqual(paginate(all, { page: 1, perPage: 10 }).items, range(10));
});

test("past the end and bad input", () => {
  const past = paginate(range(10), { page: 3, perPage: 5 });
  assert.deepEqual(past.items, []);
  assert.equal(past.hasNext, false);
  assert.equal(paginate(range(10), { page: 1, perPage: 5 }).hasNext, true);
  assert.equal(paginate(range(10), { page: 2, perPage: 5 }).hasNext, false);
  assert.throws(() => paginate([], { page: 0 }), RangeError);
  assert.throws(() => paginate([], { perPage: 0 }), RangeError);
});
