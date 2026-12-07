import test from "node:test";
import assert from "node:assert/strict";
import { backoffDelays, totalWait } from "../src/backoff.ts";

test("no retries, one retry", () => {
  assert.deepEqual(backoffDelays(0, { baseMs: 100, capMs: 1000 }), []);
  assert.deepEqual(backoffDelays(1, { baseMs: 100, capMs: 1000 }), [100]);
});

test("the cap applies from the first delay", () => {
  assert.deepEqual(backoffDelays(3, { baseMs: 5000, capMs: 1000 }), [1000, 1000, 1000]);
  assert.deepEqual(backoffDelays(4, { baseMs: 10, capMs: 35, factor: 2 }), [10, 20, 35, 35]);
});

test("factor one is a constant delay", () => {
  assert.deepEqual(backoffDelays(3, { baseMs: 7, capMs: 100, factor: 1 }), [7, 7, 7]);
  assert.equal(totalWait(10, { baseMs: 1000, capMs: 30_000 }), 1000 + 2000 + 4000 + 8000 + 16000 + 30000 * 5);
});
