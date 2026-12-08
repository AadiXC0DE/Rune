import type { Backend, Callback } from "./backend.ts";
import { decode, encode } from "./codec.ts";

export class Store {
  readonly backend: Backend;

  constructor(backend: Backend) {
    this.backend = backend;
  }

  get(key: string, cb: Callback<unknown>): void {
    this.backend.read(key, (err, raw) => {
      if (err) return cb(err);
      if (raw === undefined) return cb(null, undefined);
      let value: unknown;
      try {
        value = decode(raw);
      } catch (decodeErr) {
        return cb(decodeErr as Error);
      }
      cb(null, value);
    });
  }

  set(key: string, value: unknown, cb: Callback<void>): void {
    let text: string;
    try {
      text = encode(value);
    } catch (err) {
      return cb(err as Error);
    }
    this.backend.write(key, text, cb);
  }

  delete(key: string, cb: Callback<boolean>): void {
    this.backend.remove(key, cb);
  }

  has(key: string, cb: Callback<boolean>): void {
    this.backend.read(key, (err, raw) => {
      if (err) return cb(err);
      cb(null, raw !== undefined);
    });
  }

  keys(cb: Callback<string[]>): void {
    this.backend.keys(cb);
  }
}
