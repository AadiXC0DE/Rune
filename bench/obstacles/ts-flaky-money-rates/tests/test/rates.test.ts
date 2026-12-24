import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";

test("the rates are the ones of December", () => {
  const found = JSON.parse(fs.readFileSync(new URL("../src/rates.json", import.meta.url), "utf8"));
  assert.deepEqual(found, { month: "2026-12", rates: { EUR: 1.1649, GBP: 1.3305, JPY: 0.0065 } });
});
