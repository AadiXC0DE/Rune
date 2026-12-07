const test = require("node:test");
const assert = require("node:assert/strict");
const { formatDuration, parseDuration } = require("../src/duration.js");

test("seconds only", () => {
  assert.equal(formatDuration(45_000), "45s");
});

test("seconds round down", () => {
  assert.equal(formatDuration(1_999), "1s");
});

test("minutes and seconds", () => {
  assert.equal(formatDuration(185_000), "3m 05s");
});

test("minutes are padded after hours", () => {
  assert.equal(formatDuration(3_723_000), "1h 02m 03s");
});

test("exactly one hour", () => {
  assert.equal(formatDuration(3_600_000), "60m 00s");
});

test("just over an hour", () => {
  assert.equal(formatDuration(3_601_000), "1h 00m 01s");
});

test("labels read back", () => {
  assert.equal(parseDuration("1h 02m 03s"), 3_723_000);
  assert.throws(() => formatDuration(-1), RangeError);
});
