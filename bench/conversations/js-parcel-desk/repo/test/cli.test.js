import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const BIN = fileURLToPath(new URL("../bin/parcels.js", import.meta.url));
const MANIFEST = `P-00000001|SE|02.450|40x30x20|std|2026-04-06|00
P-00000002|DE|01.000|10x10x10|express|2026-04-06|00
P-00000003|SE|10.000|50x50x50|std|2026-04-06|00
`;
const parcels = (...words) => spawnSync(process.execPath, [BIN, ...words], { input: MANIFEST, encoding: "utf8" });

test("count adds up by country", () => {
  assert.equal(parcels("count").stdout, "DE 1 parcels 1.000 kg\nSE 2 parcels 12.450 kg\nall 3 parcels 13.450 kg\n");
});

test("one parcel can be looked up", () => {
  assert.match(parcels("find", "P-00000002").stdout, /country {2}DE\nweight {3}1\.000 kg/);
  const missing = parcels("find", "P-ffffffff");
  assert.equal(missing.status, 1);
  assert.match(missing.stderr, /no parcel P-ffffffff/);
});

test("what makes no sense ends with 2", () => {
  assert.equal(parcels("weigh").status, 2);
  assert.equal(parcels("count", "--loud").status, 2);
});
