import type { Store } from "./store.ts";

export interface MigrationReport {
  scanned: number;
  changed: number;
}

/**
 * Passes every stored value through `transform`. A result of undefined, or one equal to the
 * old value, leaves the key alone; anything else is written back.
 */
export async function migrate(
  store: Store,
  transform: (key: string, value: unknown) => unknown,
): Promise<MigrationReport> {
  const keys = await store.keys();
  let changed = 0;
  for (const key of keys) {
    const value = await store.get(key);
    const updated = transform(key, value);
    if (updated === undefined || JSON.stringify(updated) === JSON.stringify(value)) continue;
    await store.set(key, updated);
    changed++;
  }
  return { scanned: keys.length, changed };
}
