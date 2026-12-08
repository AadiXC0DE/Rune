import type { Store } from "./store.ts";

interface Entry {
  value: unknown;
  expires: number;
}

/** Values that disappear `ttlMs` after they were set; `now` is injectable for tests. */
export class TtlStore {
  readonly store: Store;
  readonly now: () => number;

  constructor(store: Store, now: () => number = Date.now) {
    this.store = store;
    this.now = now;
  }

  set(key: string, value: unknown, ttlMs: number): Promise<void> {
    return this.store.set(key, { value, expires: this.now() + ttlMs });
  }

  async get(key: string): Promise<unknown> {
    const entry = (await this.store.get(key)) as Entry | undefined;
    if (entry === undefined) return undefined;
    if (entry.expires <= this.now()) {
      await this.store.delete(key);
      return undefined;
    }
    return entry.value;
  }
}
