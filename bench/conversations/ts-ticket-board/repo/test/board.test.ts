import assert from "node:assert/strict";
import { test } from "node:test";
import { Board, load, save } from "../src/index.ts";

function sample(): Board {
  const board = new Board();
  board.open({ title: "Login is slow", author: "kim", labels: ["bug"], openedAt: 1000 });
  board.open({ title: "Dark mode", author: "ola", openedAt: 2000 });
  return board;
}

test("tickets are numbered in the order they are opened", () => {
  assert.deepEqual(sample().all().map((ticket) => ticket.id), [1, 2]);
});

test("a number is not used again", () => {
  const board = sample();
  board.remove(2);
  assert.equal(board.open({ title: "Again", author: "kim" }).id, 3);
});

test("a ticket is closed once and can be reopened", () => {
  const board = sample();
  assert.equal(board.close(1, 5000).closedAt, 5000);
  assert.throws(() => board.close(1), /closed already/);
  assert.equal(board.reopen(1).status, "open");
});

test("a missing ticket is named", () => {
  assert.throws(() => sample().get(9), /no ticket 9/);
});

test("a board survives being saved and loaded", () => {
  const board = sample();
  board.remove(2);
  const again = load(save(board));
  assert.deepEqual(again.all(), board.all());
  assert.equal(again.nextId, 3);
});
