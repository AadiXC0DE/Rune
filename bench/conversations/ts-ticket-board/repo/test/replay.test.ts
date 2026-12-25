import assert from "node:assert/strict";
import { test } from "node:test";
import { replay } from "../src/index.ts";

test("events are applied in order", () => {
  const events = [
    { at: 1000, type: "opened", title: "One", author: "kim" },
    { at: 2000, type: "opened", title: "Two", author: "ola", labels: ["ui"] },
    { at: 3000, type: "closed", ticket: 1 },
    { at: 4000, type: "labeled", ticket: 2, label: "bug" },
    { at: 5000, type: "reopened", ticket: 1 },
  ];
  const lines: string[] = [];
  const board = replay(events.map((event) => JSON.stringify(event)).join("\n"), (line) => lines.push(line));
  assert.deepEqual(board.all().map((ticket) => [ticket.id, ticket.status]), [[1, "open"], [2, "open"]]);
  assert.deepEqual(board.get(2).labels, ["ui", "bug"]);
  assert.equal(lines.length, 5);
  assert.match(lines[2], /event 00003 closed #1$/);
});
