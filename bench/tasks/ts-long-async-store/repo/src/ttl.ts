import type { Callback } from "./backend.ts";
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

  set(key: string, value: unknown, ttlMs: number, cb: Callback<void>): void {
    this.store.set(key, { value, expires: this.now() + ttlMs }, cb);
  }

  get(key: string, cb: Callback<unknown>): void {
    this.store.get(key, (err, raw) => {
      if (err) return cb(err);
      const entry = raw as Entry | undefined;
      if (entry === undefined) return cb(null, undefined);
      if (entry.expires <= this.now()) {
        this.store.delete(key, (deleteErr) => cb(deleteErr ?? null, undefined));
        return;
      }
      cb(null, entry.value);
    });
  }
}
