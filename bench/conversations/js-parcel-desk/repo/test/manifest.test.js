import assert from "node:assert/strict";
import { test } from "node:test";
import { parseManifest, parseWeight } from "../src/manifest.js";

const LINE = "P-7f3a91c2|SE|02.450|40x30x20|std|2026-04-06|9f8e7d6c5b4a32";

test("a line becomes a parcel", () => {
  const { parcels, refused } = parseManifest(`# monday\n\n${LINE}\n`);
  assert.deepEqual(refused, []);
  assert.deepEqual(parcels, [{
    id: "P-7f3a91c2", country: "SE", grams: 2450, size: [40, 30, 20], service: "std", day: "2026-04-06",
  }]);
});

test("a line that cannot be read is refused with its number", () => {
  const text = [LINE, LINE.replace("std", "bike"), LINE.replace("02.450", "2,4"), "hello"].join("\n");
  const { parcels, refused } = parseManifest(text);
  assert.equal(parcels.length, 1);
  assert.deepEqual(refused.map((entry) => entry.line), [2, 3, 4]);
  assert.equal(refused[0].reason, "there is no service bike");
});

test("a weight is kept in grams", () => {
  assert.equal(parseWeight("30.005"), 30005);
  assert.throws(() => parseWeight("30.5"));
});
