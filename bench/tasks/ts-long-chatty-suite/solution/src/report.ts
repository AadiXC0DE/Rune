import type { Inventory } from "./inventory.ts";
import { log } from "./log.ts";

export function money(cents: number): string {
  const sign = cents < 0 ? "-" : "";
  const abs = Math.abs(cents);
  return `${sign}${Math.floor(abs / 100)}.${String(abs % 100).padStart(2, "0")}`;
}

/** Gross margin: the share of the price that is profit, one decimal, such as "25.0%". */
export function margin(priceCents: number, costCents: number): string {
  if (priceCents === 0) return "0.0%";
  return `${((100 * (priceCents - costCents)) / priceCents).toFixed(1)}%`;
}

/** CSV of every SKU in order: sku,on_hand,avg_cost,value. */
export function stockReport(inv: Inventory): string {
  const lines = ["sku,on_hand,avg_cost,value"];
  for (const sku of inv.skus()) {
    const qty = inv.onHand(sku);
    const avg = inv.averageCost(sku);
    lines.push(`${sku},${qty},${money(avg)},${money(inv.value(sku))}`);
    log("report", { sku, qty });
  }
  return lines.join("\n");
}
