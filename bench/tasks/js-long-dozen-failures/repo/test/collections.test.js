const test = require("node:test");
const assert = require("node:assert/strict");
const { groupBy, sortBy, range, zip } = require("../src/index.js");

test("groupBy keeps every item", () => {
  assert.deepEqual(groupBy([1, 2, 3, 4], (n) => (n % 2 ? "odd" : "even")), { odd: [1, 3], even: [2, 4] });
});

test("sortBy honours descending keys", () => {
  const rows = [{ a: 1, b: 2 }, { a: 2, b: 1 }, { a: 1, b: 3 }];
  assert.deepEqual(sortBy(rows, "a", "-b"), [{ a: 1, b: 3 }, { a: 1, b: 2 }, { a: 2, b: 1 }]);
});

test("range counts down with a negative step", () => {
  assert.deepEqual(range(0, 5), [0, 1, 2, 3, 4]);
  assert.deepEqual(range(5, 0, -2), [5, 3, 1]);
});

test("zip stops at the shortest array", () => {
  assert.deepEqual(zip([1, 2, 3], ["a", "b"]), [[1, "a"], [2, "b"]]);
});
