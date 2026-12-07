export type Callback<T> = (err: Error | null, value?: T) => void;

export interface Backend {
  read(key: string, cb: Callback<string | undefined>): void;
  write(key: string, value: string, cb: Callback<void>): void;
  remove(key: string, cb: Callback<boolean>): void;
  keys(cb: Callback<string[]>): void;
}

export class BackendError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "BackendError";
  }
}

/** Keeps everything in a Map. Operations on a key listed in `failing` fail, for tests. */
export class MemoryBackend implements Backend {
  private data = new Map<string, string>();
  private failing: Set<string>;

  constructor(options: { failing?: string[] } = {}) {
    this.failing = new Set(options.failing ?? []);
  }

  private refused(key: string): Error | null {
    return this.failing.has(key) ? new BackendError(`backend refused ${key}`) : null;
  }

  read(key: string, cb: Callback<string | undefined>): void {
    setImmediate(() => {
      const err = this.refused(key);
      if (err) return cb(err);
      cb(null, this.data.get(key));
    });
  }

  write(key: string, value: string, cb: Callback<void>): void {
    setImmediate(() => {
      const err = this.refused(key);
      if (err) return cb(err);
      this.data.set(key, value);
      cb(null);
    });
  }

  remove(key: string, cb: Callback<boolean>): void {
    setImmediate(() => {
      const err = this.refused(key);
      if (err) return cb(err);
      cb(null, this.data.delete(key));
    });
  }

  keys(cb: Callback<string[]>): void {
    setImmediate(() => cb(null, [...this.data.keys()].sort()));
  }
}
