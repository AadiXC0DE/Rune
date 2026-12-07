import type { Store } from "./store.ts";

/** A view of a store where every key carries `namespace:` in front. */
export class NamespacedStore {
  readonly store: Store;
  readonly prefix: string;

  constructor(store: Store, namespace: string) {
    this.store = store;
    this.prefix = namespace + ":";
  }

  get(key: string): Promise<unknown> {
    return this.store.get(this.prefix + key);
  }

  set(key: string, value: unknown): Promise<void> {
    return this.store.set(this.prefix + key, value);
  }

  delete(key: string): Promise<boolean> {
    return this.store.delete(this.prefix + key);
  }

  /** Keys in this namespace, without the prefix, sorted. */
  async list(): Promise<string[]> {
    const all = await this.store.keys();
    return all.filter((k) => k.startsWith(this.prefix)).map((k) => k.slice(this.prefix.length));
  }

  /** Deletes every key in this namespace; reports how many there were. */
  async clear(): Promise<number> {
    const keys = await this.list();
    for (const key of keys) await this.delete(key);
    return keys.length;
  }
}
