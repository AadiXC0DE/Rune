import type { Callback } from "./backend.ts";
import type { Store } from "./store.ts";

export interface MigrationReport {
  scanned: number;
  changed: number;
}

/**
 * Passes every stored value through `transform`. A result of undefined, or one equal to the
 * old value, leaves the key alone; anything else is written back.
 */
export function migrate(
  store: Store,
  transform: (key: string, value: unknown) => unknown,
  cb: Callback<MigrationReport>,
): void {
  store.keys((err, keys) => {
    if (err) return cb(err);
    const all = keys ?? [];
    let changed = 0;
    let index = 0;
    const next = (): void => {
      if (index === all.length) return cb(null, { scanned: all.length, changed });
      const key = all[index++];
      store.get(key, (getErr, value) => {
        if (getErr) return cb(getErr);
        const updated = transform(key, value);
        if (updated === undefined || JSON.stringify(updated) === JSON.stringify(value)) return next();
        store.set(key, updated, (setErr) => {
          if (setErr) return cb(setErr);
          changed++;
          next();
        });
      });
    };
    next();
  });
}
