import assert from "node:assert/strict";
import { test } from "node:test";
import { Board, formatAge, formatList } from "../src/index.ts";

test("ages use the largest unit that fits", () => {
  assert.equal(formatAge(20_000), "just now");
  assert.equal(formatAge(5 * 60_000), "5 min");
  assert.equal(formatAge(3 * 3_600_000), "3 hours");
  assert.equal(formatAge(50 * 3_600_000), "2 days");
});

test("a list ends with how many there are", () => {
  const board = new Board();
  board.open({ title: "Login is slow", author: "kim", labels: ["bug"], openedAt: 0 });
  assert.equal(formatList(board, "", 120_000), "[ ] #1 Login is slow (bug), kim, 2 min\n1 ticket");
});
