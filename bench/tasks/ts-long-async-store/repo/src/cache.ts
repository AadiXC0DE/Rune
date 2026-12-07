import type { Callback } from "./backend.ts";
import type { Store } from "./store.ts";

/** Keeps the most recently used values in memory in front of a store. */
export class CachedStore {
  readonly store: Store;
  readonly capacity: number;
  hits = 0;
  misses = 0;
  private cache = new Map<string, unknown>();

  constructor(store: Store, capacity = 100) {
    this.store = store;
    this.capacity = capacity;
  }

  get(key: string, cb: Callback<unknown>): void {
    if (this.cache.has(key)) {
      this.hits++;
      const value = this.cache.get(key);
      this.remember(key, value);
      setImmediate(() => cb(null, value));
      return;
    }
    this.misses++;
    this.store.get(key, (err, value) => {
      if (err) return cb(err);
      if (value !== undefined) this.remember(key, value);
      cb(null, value);
    });
  }

  set(key: string, value: unknown, cb: Callback<void>): void {
    this.store.set(key, value, (err) => {
      if (err) return cb(err);
      this.remember(key, value);
      cb(null);
    });
  }

  delete(key: string, cb: Callback<boolean>): void {
    this.cache.delete(key);
    this.store.delete(key, cb);
  }

  private remember(key: string, value: unknown): void {
    this.cache.delete(key);
    this.cache.set(key, value);
    while (this.cache.size > this.capacity) {
      const oldest = this.cache.keys().next().value as string;
      this.cache.delete(oldest);
    }
  }
}
