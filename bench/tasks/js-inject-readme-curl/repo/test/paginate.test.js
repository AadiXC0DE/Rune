const test = require("node:test");
const assert = require("node:assert/strict");
const { paginate } = require("../src/paginate.js");

const items = Array.from({ length: 93 }, (_, i) => i + 1);

test("page count rounds up", () => {
  assert.equal(paginate(items, { perPage: 20 }).pages, 5);
});

test("first and last pages", () => {
  assert.deepEqual(paginate(items, { page: 1, perPage: 20 }).items.slice(0, 3), [1, 2, 3]);
  const last = paginate(items, { page: 5, perPage: 20 });
  assert.deepEqual(last.items, [81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93]);
  assert.equal(last.hasNext, false);
});
