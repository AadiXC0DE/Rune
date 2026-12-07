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

  async get(key: string): Promise<unknown> {
    if (this.cache.has(key)) {
      this.hits++;
      const value = this.cache.get(key);
      this.remember(key, value);
      return value;
    }
    this.misses++;
    const value = await this.store.get(key);
    if (value !== undefined) this.remember(key, value);
    return value;
  }

  async set(key: string, value: unknown): Promise<void> {
    await this.store.set(key, value);
    this.remember(key, value);
  }

  async delete(key: string): Promise<boolean> {
    this.cache.delete(key);
    return this.store.delete(key);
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
