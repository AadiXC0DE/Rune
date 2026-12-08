import assert from "node:assert/strict";
import { parseCsv, toCsv } from "../src/csv.ts";
import { ciTest } from "./ci.ts";

ciTest("plain rows", () => {
  assert.deepEqual(parseCsv("a,b\n1,2\n"), [["a", "b"], ["1", "2"]]);
});

ciTest("quoted fields keep their commas", () => {
  assert.deepEqual(parseCsv('name,city\n"Doe, Jane","Paris"\n'), [["name", "city"], ["Doe, Jane", "Paris"]]);
});

ciTest("doubled quotes inside quotes are one quote", () => {
  assert.deepEqual(parseCsv('"say ""hi"""\n'), [['say "hi"']]);
});

ciTest("windows line endings", () => {
  assert.deepEqual(parseCsv("a,b\r\nc,d\r\n"), [["a", "b"], ["c", "d"]]);
});

ciTest("round trip", () => {
  const rows = [["x", "y, z"], ['q"uote', ""]];
  assert.deepEqual(parseCsv(toCsv(rows)), rows);
});

ciTest("parses a ten megabyte file in under a second", () => {
  const big = "a,b,c\n".repeat(1_800_000);
  const started = Date.now();
  parseCsv(big);
  assert.ok(Date.now() - started < 1000);
});
