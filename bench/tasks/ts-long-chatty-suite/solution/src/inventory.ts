import { log } from "./log.ts";

export class StockError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "StockError";
  }
}

interface Layer {
  qty: number;
  unitCostCents: number;
}

export interface Movement {
  kind: "receive" | "ship" | "adjust";
  qty: number;
  note: string;
}

/** SKUs are compared without case or surrounding spaces. */
export function normalizeSku(sku: string): string {
  return sku.trim().toUpperCase();
}

/** Stock held in cost layers; shipments take from the oldest layer first. */
export class Inventory {
  private layers = new Map<string, Layer[]>();
  private moves = new Map<string, Movement[]>();

  private record(sku: string, move: Movement): void {
    const list = this.moves.get(sku) ?? [];
    list.push(move);
    this.moves.set(sku, list);
    log(move.kind, { sku, qty: move.qty, note: move.note });
  }

  receive(sku: string, qty: number, unitCostCents: number): void {
    const key = normalizeSku(sku);
    if (!Number.isInteger(qty) || qty <= 0) throw new StockError(`cannot receive ${qty} of ${key}`);
    const list = this.layers.get(key) ?? [];
    list.push({ qty, unitCostCents });
    this.layers.set(key, list);
    this.record(key, { kind: "receive", qty, note: `at ${unitCostCents}` });
  }

  onHand(sku: string): number {
    return (this.layers.get(normalizeSku(sku)) ?? []).reduce((n, l) => n + l.qty, 0);
  }

  /** Removes stock oldest layer first; returns the cost of what left. Nothing changes on failure. */
  ship(sku: string, qty: number): number {
    const key = normalizeSku(sku);
    if (qty > this.onHand(key)) throw new StockError(`only ${this.onHand(key)} of ${key} on hand`);
    const list = this.layers.get(key) ?? [];
    let left = qty;
    let cost = 0;
    while (left > 0) {
      const layer = list[0];
      const take = Math.min(layer.qty, left);
      layer.qty -= take;
      left -= take;
      cost += take * layer.unitCostCents;
      log("layer", { sku: key, take, unitCostCents: layer.unitCostCents });
      if (layer.qty === 0) list.shift();
    }
    this.record(key, { kind: "ship", qty, note: `cost ${cost}` });
    return cost;
  }

  /** Counts found or lost in a stocktake; stock can never go below zero. */
  adjust(sku: string, delta: number, reason: string): void {
    const key = normalizeSku(sku);
    if (delta < 0) {
      if (-delta > this.onHand(key)) throw new StockError(`cannot remove ${-delta} of ${key}`);
      this.ship(key, -delta);
    } else if (delta > 0) {
      this.receive(key, delta, this.averageCost(key));
    }
    this.record(key, { kind: "adjust", qty: delta, note: reason });
  }

  /** Average unit cost of what is on hand, rounded half up to a cent; 0 when empty. */
  averageCost(sku: string): number {
    const list = this.layers.get(normalizeSku(sku)) ?? [];
    const qty = list.reduce((n, l) => n + l.qty, 0);
    if (qty === 0) return 0;
    const total = list.reduce((n, l) => n + l.qty * l.unitCostCents, 0);
    return Math.floor((2 * total + qty) / (2 * qty));
  }

  valuation(): number {
    let total = 0;
    for (const list of this.layers.values()) for (const l of list) total += l.qty * l.unitCostCents;
    return total;
  }

  /** Cost of what is on hand for one SKU. */
  value(sku: string): number {
    return (this.layers.get(normalizeSku(sku)) ?? []).reduce((n, l) => n + l.qty * l.unitCostCents, 0);
  }

  skus(): string[] {
    return [...this.layers.keys()].sort();
  }

  /** Movements for a SKU, oldest first. */
  history(sku: string): Movement[] {
    return [...(this.moves.get(normalizeSku(sku)) ?? [])];
  }

  /** SKUs at or below their reorder point, sorted. */
  reorderList(points: Record<string, number>): string[] {
    return Object.entries(points)
      .map(([sku, point]) => [normalizeSku(sku), point] as const)
      .filter(([sku, point]) => this.onHand(sku) <= point)
      .map(([sku]) => sku)
      .sort();
  }
}
