const test = require("node:test");
const assert = require("node:assert/strict");
const { isEmail, isIsoDate } = require("../src/index.js");

test("emails need a dotted domain", () => {
  assert.equal(isEmail("ana@example.org"), true);
  assert.equal(isEmail("ana@localhost"), false);
});

test("dates must exist", () => {
  assert.equal(isIsoDate("2028-02-29"), true);
  assert.equal(isIsoDate("2026-02-30"), false);
});
