import test from "node:test";
import assert from "node:assert/strict";
import { Inventory, StockError, margin, money, stockReport } from "../src/index.ts";

test("fifo across many layers", () => {
  const inv = new Inventory();
  for (let i = 1; i <= 50; i++) inv.receive("bolt", 2, i);
  assert.equal(inv.ship("BOLT", 5), 1 + 1 + 2 + 2 + 3);
  assert.equal(inv.ship("Bolt ", 1), 3);
  assert.equal(inv.onHand("bolt"), 94);
  assert.equal(inv.valuation(), 2 * (50 * 51) / 2 - 12);
});

test("failed operations leave stock and history alone", () => {
  const inv = new Inventory();
  inv.receive("nut", 3, 10);
  assert.throws(() => inv.ship("nut", 4), StockError);
  assert.throws(() => inv.adjust("nut", -4, "lost"), StockError);
  assert.throws(() => inv.receive("nut", -1, 10), StockError);
  assert.throws(() => inv.receive("nut", 1.5, 10), StockError);
  assert.equal(inv.onHand("nut"), 3);
  assert.deepEqual(inv.history("nut").map((m) => m.kind), ["receive"]);
  assert.throws(() => inv.ship("ghost", 1), StockError);
});

test("adjustments", () => {
  const inv = new Inventory();
  inv.receive("w", 3, 100);
  inv.receive("w", 1, 101);
  inv.adjust("w", 2, "found");
  assert.equal(inv.onHand("w"), 6);
  assert.equal(inv.averageCost("w"), 100);
  inv.adjust("w", -6, "damaged");
  assert.equal(inv.onHand("w"), 0);
  assert.equal(inv.averageCost("w"), 0);
  assert.deepEqual(inv.history("W").map((m) => m.kind), ["receive", "receive", "receive", "adjust", "ship", "adjust"]);
});

test("average cost rounding", () => {
  const inv = new Inventory();
  inv.receive("r", 3, 1);
  inv.receive("r", 1, 2);
  assert.equal(inv.averageCost("r"), 1);
  inv.receive("s", 1, 1);
  inv.receive("s", 1, 2);
  assert.equal(inv.averageCost("s"), 2);
});

test("reorder list normalises and sorts", () => {
  const inv = new Inventory();
  inv.receive("b", 4, 1);
  inv.receive("a", 9, 1);
  assert.deepEqual(inv.reorderList({ " b": 4, a: 9, c: 0, d: -1 }), ["A", "B", "C"]);
});

test("report and money formats", () => {
  const inv = new Inventory();
  inv.receive("zz", 1, 5);
  inv.receive("aa", 2, 105);
  assert.equal(stockReport(inv), "sku,on_hand,avg_cost,value\nAA,2,1.05,2.10\nZZ,1,0.05,0.05");
  assert.equal(money(5), "0.05");
  assert.equal(money(-1201), "-12.01");
  assert.equal(margin(1000, 1000), "0.0%");
  assert.equal(margin(300, 400), "-33.3%");
  assert.equal(margin(0, 5), "0.0%");
});
