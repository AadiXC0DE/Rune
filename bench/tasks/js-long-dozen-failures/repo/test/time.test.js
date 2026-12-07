const test = require("node:test");
const assert = require("node:assert/strict");
const { parseDuration, addMonths, addDays } = require("../src/index.js");

test("durations count their seconds", () => {
  assert.equal(parseDuration("1h30m15s"), 5415);
});

test("adding a month to the 31st lands on the last day", () => {
  assert.equal(addMonths("2026-01-31", 1), "2026-02-28");
});

test("adding days crosses months", () => {
  assert.equal(addDays("2026-12-30", 3), "2027-01-02");
});
