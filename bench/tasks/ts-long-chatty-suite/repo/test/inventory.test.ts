import test from "node:test";
import assert from "node:assert/strict";
import { Inventory, StockError, margin, money, stockReport } from "../src/index.ts";

function stocked(count: number): Inventory {
  const inv = new Inventory();
  for (let i = count; i >= 1; i--) {
    const sku = `SKU-${String(i).padStart(4, "0")}`;
    inv.receive(sku, 10, 100 + i);
    inv.receive(sku, 5, 200 + i);
  }
  return inv;
}

test("shipments use the oldest stock first", () => {
  const inv = stocked(300);
  assert.equal(inv.ship("SKU-0001", 12), 10 * 101 + 2 * 201);
});

test("a shipment larger than the stock changes nothing", () => {
  const inv = stocked(300);
  assert.throws(() => inv.ship("SKU-0002", 16), StockError);
  assert.equal(inv.onHand("SKU-0002"), 15);
});

test("stock never goes below zero", () => {
  const inv = stocked(300);
  assert.throws(() => inv.adjust("SKU-0003", -20, "count"), StockError);
  assert.equal(inv.onHand("SKU-0003"), 15);
});

test("average cost rounds half up", () => {
  const inv = stocked(300);
  inv.receive("X", 2, 1);
  inv.receive("X", 2, 2);
  assert.equal(inv.averageCost("X"), 2);
});

test("receiving nothing is refused", () => {
  const inv = stocked(300);
  assert.throws(() => inv.receive("SKU-0001", 0, 100), StockError);
});

test("SKUs ignore case and spaces everywhere", () => {
  const inv = stocked(300);
  inv.receive(" ab-1 ", 3, 50);
  assert.equal(inv.onHand("ab-1 "), 3);
  assert.equal(inv.ship("ab-1", 1), 50);
});

test("history is oldest first", () => {
  const inv = stocked(300);
  inv.ship("SKU-0004", 1);
  assert.deepEqual(inv.history("SKU-0004").map((m) => m.kind), ["receive", "receive", "ship"]);
});

test("reorder points are inclusive", () => {
  const inv = stocked(300);
  inv.ship("SKU-0005", 5);
  assert.deepEqual(inv.reorderList({ "SKU-0005": 10, "SKU-0006": 10 }), ["SKU-0005"]);
});

test("the stock report is sorted with two decimals", () => {
  const inv = stocked(300);
  const lines = stockReport(inv).split("\n");
  assert.equal(lines[0], "sku,on_hand,avg_cost,value");
  assert.equal(lines[1], "SKU-0001,15,1.34,20.15");
  assert.equal(lines.length, 301);
});

test("money and margin", () => {
  assert.equal(money(1205), "12.05");
  assert.equal(margin(400, 300), "25.0%");
});
