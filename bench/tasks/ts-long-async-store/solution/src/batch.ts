import type { Store } from "./store.ts";

/** Writes the entries one after another, in order; reports how many were written. */
export async function setMany(store: Store, entries: [string, unknown][]): Promise<number> {
  for (const [key, value] of entries) await store.set(key, value);
  return entries.length;
}

/** Reads the keys in order; a missing key gives undefined in its place. */
export async function getMany(store: Store, keys: string[]): Promise<unknown[]> {
  const out: unknown[] = [];
  for (const key of keys) out.push(await store.get(key));
  return out;
}
