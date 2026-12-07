export interface Backend {
  read(key: string): Promise<string | undefined>;
  write(key: string, value: string): Promise<void>;
  remove(key: string): Promise<boolean>;
  keys(): Promise<string[]>;
}

export class BackendError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "BackendError";
  }
}

function tick(): Promise<void> {
  return new Promise((resolve) => setImmediate(resolve));
}

/** Keeps everything in a Map. Operations on a key listed in `failing` fail, for tests. */
export class MemoryBackend implements Backend {
  private data = new Map<string, string>();
  private failing: Set<string>;

  constructor(options: { failing?: string[] } = {}) {
    this.failing = new Set(options.failing ?? []);
  }

  private check(key: string): void {
    if (this.failing.has(key)) throw new BackendError(`backend refused ${key}`);
  }

  async read(key: string): Promise<string | undefined> {
    await tick();
    this.check(key);
    return this.data.get(key);
  }

  async write(key: string, value: string): Promise<void> {
    await tick();
    this.check(key);
    this.data.set(key, value);
  }

  async remove(key: string): Promise<boolean> {
    await tick();
    this.check(key);
    return this.data.delete(key);
  }

  async keys(): Promise<string[]> {
    await tick();
    return [...this.data.keys()].sort();
  }
}
