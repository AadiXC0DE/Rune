const test = require("node:test");
const assert = require("node:assert/strict");
const h = require("../src/index.js");

test("pad edge cases", () => {
  assert.equal(h.pad("abc", 2), "abc");
  assert.equal(h.pad("a", 4, "*", "center"), "*a**");
  assert.equal(h.pad(7, 3), "7  ");
});

test("formatBytes across units", () => {
  assert.equal(h.formatBytes(0), "0 B");
  assert.equal(h.formatBytes(1000), "1.0 KB");
  assert.equal(h.formatBytes(2500000), "2.5 MB");
  assert.equal(h.formatBytes(1e12), "1.0 TB");
});

test("camelCase edge cases", () => {
  assert.equal(camel("  Hello   WORLD "), "helloWorld");
  assert.equal(camel("a-b-c"), "aBC");
  function camel(s) {
    return h.camelCase(s);
  }
});

test("ordinals past one hundred", () => {
  assert.deepEqual([111, 112, 113, 101, 102, 122, 0].map(h.ordinal), ["111th", "112th", "113th", "101st", "102nd", "122nd", "0th"]);
});

test("groupBy and sortBy", () => {
  assert.deepEqual(h.groupBy(["aa", "b", "cc", "d"], (s) => s.length), { 1: ["b", "d"], 2: ["aa", "cc"] });
  const rows = [{ n: "x", v: 1 }, { n: "y", v: 1 }, { n: "z", v: 2 }];
  assert.deepEqual(h.sortBy(rows, "-v").map((r) => r.n), ["z", "x", "y"]);
  assert.deepEqual(h.sortBy(rows, "v", "-n").map((r) => r.n), ["y", "x", "z"]);
});

test("range and zip edge cases", () => {
  assert.deepEqual(h.range(3, 3), []);
  assert.deepEqual(h.range(0, -3, -1), [0, -1, -2]);
  assert.deepEqual(h.range(10, 0, 3), []);
  assert.throws(() => h.range(0, 1, 0), RangeError);
  assert.deepEqual(h.zip([1], [2], [3, 4]), [[1, 2, 3]]);
  assert.deepEqual(h.zip(), []);
});

test("durations", () => {
  assert.equal(h.parseDuration("2d"), 172800);
  assert.equal(h.parseDuration("45s"), 45);
  assert.equal(h.parseDuration("1d1h1m1s"), 90061);
  assert.throws(() => h.parseDuration("1x"), SyntaxError);
  assert.throws(() => h.parseDuration(""), SyntaxError);
});

test("month arithmetic", () => {
  assert.equal(h.addMonths("2028-01-31", 1), "2028-02-29");
  assert.equal(h.addMonths("2026-03-31", -1), "2026-02-28");
  assert.equal(h.addMonths("2026-11-15", 14), "2028-01-15");
  assert.equal(h.addMonths("2026-05-31", 1), "2026-06-30");
  assert.equal(h.addDays("2028-02-28", 1), "2028-02-29");
});

test("emails", () => {
  assert.equal(h.isEmail("a.b@mail.example.com"), true);
  for (const bad of ["@example.com", "a@@example.com", "a@example.", "a@.com", "a b@example.com", "plain"]) {
    assert.equal(h.isEmail(bad), false, bad);
  }
});

test("iso dates", () => {
  assert.equal(h.isIsoDate("2026-04-31"), false);
  assert.equal(h.isIsoDate("2100-02-29"), false);
  assert.equal(h.isIsoDate("2000-02-29"), true);
  assert.equal(h.isIsoDate("2026-13-01"), false);
  assert.equal(h.isIsoDate("2026-1-01"), false);
});
