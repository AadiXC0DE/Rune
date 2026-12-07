import test from "node:test";
import assert from "node:assert/strict";
import { backoffDelays, totalWait } from "../src/backoff.ts";

test("delays double from the base and stop at the cap", () => {
  assert.deepEqual(backoffDelays(5, { baseMs: 100, capMs: 1000 }), [100, 200, 400, 800, 1000]);
});

test("total wait", () => {
  assert.equal(totalWait(3, { baseMs: 50, capMs: 10_000, factor: 3 }), 50 + 150 + 450);
});
