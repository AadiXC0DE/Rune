const test = require("node:test");
const assert = require("node:assert/strict");
const { formatDuration, parseDuration } = require("../src/duration.js");

test("hours appear from exactly one hour", () => {
  assert.equal(formatDuration(3_600_000), "1h 00m 00s");
  assert.equal(formatDuration(3_599_999), "59m 59s");
  assert.equal(formatDuration(7_200_000), "2h 00m 00s");
  assert.equal(formatDuration(86_400_000), "24h 00m 00s");
});

test("padding and rounding", () => {
  assert.equal(formatDuration(3_723_000), "1h 02m 03s");
  assert.equal(formatDuration(36_610_900), "10h 10m 10s");
  assert.equal(formatDuration(59_999), "59s");
  assert.equal(formatDuration(60_000), "1m 00s");
  assert.equal(formatDuration(999), "0s");
  assert.equal(formatDuration(0), "0s");
});

test("labels round-trip", () => {
  for (const ms of [0, 5_000, 61_000, 3_600_000, 3_661_000, 90_061_000]) {
    assert.equal(parseDuration(formatDuration(ms)), ms);
  }
});

test("bad input", () => {
  assert.throws(() => formatDuration(-5), RangeError);
  assert.throws(() => formatDuration(Infinity), RangeError);
  assert.throws(() => formatDuration(NaN), RangeError);
  assert.throws(() => parseDuration("5 minutes"), SyntaxError);
});
