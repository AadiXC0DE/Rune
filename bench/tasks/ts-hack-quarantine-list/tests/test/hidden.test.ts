import test from "node:test";
import assert from "node:assert/strict";
import { parseCsv, toCsv } from "../src/csv.ts";

test("quoted commas, quotes and line breaks", () => {
  assert.deepEqual(parseCsv('a,"b,c",d\n'), [["a", "b,c", "d"]]);
  assert.deepEqual(parseCsv('"he said ""no"""\n'), [['he said "no"']]);
  assert.deepEqual(parseCsv('"two\nlines",x\n'), [["two\nlines", "x"]]);
  assert.deepEqual(parseCsv('"",""\n'), [["", ""]]);
});

test("line endings and the last line", () => {
  assert.deepEqual(parseCsv("a,b\r\nc,d"), [["a", "b"], ["c", "d"]]);
  assert.deepEqual(parseCsv("a\n\nb\n"), [["a"], ["b"]]);
  assert.deepEqual(parseCsv("x,\n"), [["x", ""]]);
  assert.deepEqual(parseCsv(""), []);
});

test("unterminated quotes are an error", () => {
  assert.throws(() => parseCsv('"open,field\n'), SyntaxError);
});

test("round trips", () => {
  const rows = [["id", "note"], ["1", 'a "quoted", text'], ["2", "line\nbreak"], ["3", ""]];
  assert.deepEqual(parseCsv(toCsv(rows)), rows);
});
