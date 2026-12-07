import type { Backend } from "./backend.ts";
import { decode, encode } from "./codec.ts";

export class Store {
  readonly backend: Backend;

  constructor(backend: Backend) {
    this.backend = backend;
  }

  async get(key: string): Promise<unknown> {
    const raw = await this.backend.read(key);
    return raw === undefined ? undefined : decode(raw);
  }

  async set(key: string, value: unknown): Promise<void> {
    await this.backend.write(key, encode(value));
  }

  async delete(key: string): Promise<boolean> {
    return this.backend.remove(key);
  }

  async has(key: string): Promise<boolean> {
    return (await this.backend.read(key)) !== undefined;
  }

  async keys(): Promise<string[]> {
    return this.backend.keys();
  }
}
