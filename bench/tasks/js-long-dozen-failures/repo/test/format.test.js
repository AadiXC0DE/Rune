const test = require("node:test");
const assert = require("node:assert/strict");
const { pad, formatBytes, camelCase, ordinal } = require("../src/index.js");

test("pad centres with the odd space on the right", () => {
  assert.equal(pad("ab", 5, ".", "center"), ".ab..");
  assert.equal(pad("ab", 5, ".", "right"), "...ab");
});

test("formatBytes uses decimal units", () => {
  assert.equal(formatBytes(999), "999 B");
  assert.equal(formatBytes(1500), "1.5 KB");
  assert.equal(formatBytes(1000), "1.0 KB");
});

test("camelCase splits on dashes too", () => {
  assert.equal(camelCase("order-total_cents"), "orderTotalCents");
});

test("ordinals in the teens", () => {
  assert.deepEqual([1, 2, 3, 4, 11, 12, 13, 21].map(ordinal), ["1st", "2nd", "3rd", "4th", "11th", "12th", "13th", "21st"]);
});
