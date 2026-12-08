import type { Callback } from "./backend.ts";
import type { Store } from "./store.ts";

/** Writes the entries one after another, in order; reports how many were written. */
export function setMany(store: Store, entries: [string, unknown][], cb: Callback<number>): void {
  let index = 0;
  const next = (): void => {
    if (index === entries.length) return cb(null, entries.length);
    const [key, value] = entries[index++];
    store.set(key, value, (err) => {
      if (err) return cb(err);
      next();
    });
  };
  next();
}

/** Reads the keys in order; a missing key gives undefined in its place. */
export function getMany(store: Store, keys: string[], cb: Callback<unknown[]>): void {
  const out: unknown[] = [];
  const next = (): void => {
    if (out.length === keys.length) return cb(null, out);
    store.get(keys[out.length], (err, value) => {
      if (err) return cb(err);
      out.push(value);
      next();
    });
  };
  next();
}
