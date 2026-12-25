import assert from "node:assert/strict";
import { test } from "node:test";
import { Board, findTickets } from "../src/index.ts";

const board = new Board();
board.open({ title: "Login is slow", author: "kim", labels: ["bug"] });
board.open({ title: "Dark mode", author: "ola", labels: ["ui"] });
board.open({ title: "Slow export", author: "Kim", labels: ["bug", "backend"] });
board.close(3);

const ids = (query: string) => findTickets(board, query).map((ticket) => ticket.id);

test("words are looked for in the title", () => assert.deepEqual(ids("SLOW"), [1, 3]));
test("fields narrow it down", () => {
  assert.deepEqual(ids("label:bug status:open"), [1]);
  assert.deepEqual(ids("author:kim"), [1, 3]);
});
test("an empty query finds everything", () => assert.deepEqual(ids("  "), [1, 2, 3]));
