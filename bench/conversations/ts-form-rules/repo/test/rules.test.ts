import assert from "node:assert/strict";
import { test } from "node:test";
import { email, max, maxLength, min, minLength, number, parseNumber, pattern, required } from "../src/index.ts";

test("only required minds an empty field", () => {
  assert.equal(required().check("  "), "is required");
  for (const rule of [minLength(3), email(), number(), min(1), pattern(/x/, "no x")]) {
    assert.equal(rule.check(""), null, rule.kind);
  }
});

test("lengths", () => {
  assert.equal(minLength(3).check("ab"), "needs at least 3 characters");
  assert.equal(minLength(3).check("abc"), null);
  assert.equal(maxLength(3).check("abcd"), "has more than 3 characters");
});

test("numbers", () => {
  assert.equal(parseNumber(" 3,5 "), 3.5);
  assert.equal(parseNumber("3.5.1"), null);
  assert.equal(number().check("three"), "is not a number");
  assert.equal(min(10).check("9,9"), "must be 10 or more");
  assert.equal(max(10).check("10"), null);
});

test("a pattern brings its own message", () => {
  assert.equal(pattern(/^\d{5}$/, "has five digits").check("1234"), "has five digits");
});

test("plain e-mail addresses", () => {
  assert.equal(email().check("ada@example.com"), null);
  assert.notEqual(email().check("ada@"), null);
});
