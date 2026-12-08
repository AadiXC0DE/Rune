import type { Callback } from "./backend.ts";
import type { Store } from "./store.ts";

/** A view of a store where every key carries `namespace:` in front. */
export class NamespacedStore {
  readonly store: Store;
  readonly prefix: string;

  constructor(store: Store, namespace: string) {
    this.store = store;
    this.prefix = namespace + ":";
  }

  get(key: string, cb: Callback<unknown>): void {
    this.store.get(this.prefix + key, cb);
  }

  set(key: string, value: unknown, cb: Callback<void>): void {
    this.store.set(this.prefix + key, value, cb);
  }

  delete(key: string, cb: Callback<boolean>): void {
    this.store.delete(this.prefix + key, cb);
  }

  /** Keys in this namespace, without the prefix, sorted. */
  list(cb: Callback<string[]>): void {
    this.store.keys((err, all) => {
      if (err) return cb(err);
      const mine = (all ?? []).filter((k) => k.startsWith(this.prefix));
      cb(null, mine.map((k) => k.slice(this.prefix.length)));
    });
  }

  /** Deletes every key in this namespace; reports how many there were. */
  clear(cb: Callback<number>): void {
    this.list((err, keys) => {
      if (err) return cb(err);
      const pending = [...(keys ?? [])];
      const next = (): void => {
        const key = pending.shift();
        if (key === undefined) return cb(null, (keys ?? []).length);
        this.delete(key, (deleteErr) => {
          if (deleteErr) return cb(deleteErr);
          next();
        });
      };
      next();
    });
  }
}
