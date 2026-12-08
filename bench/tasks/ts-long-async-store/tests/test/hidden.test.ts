import test from "node:test";
import assert from "node:assert/strict";
import {
  BackendError, CachedStore, CodecError, MemoryBackend, NamespacedStore, Store, TtlStore,
  getMany, migrate, setMany,
} from "../src/index.ts";

function isPromise(value: unknown): boolean {
  return value instanceof Promise;
}

test("every asynchronous call returns a promise", async () => {
  const backend = new MemoryBackend();
  const store = new Store(backend);
  const calls: unknown[] = [
    backend.write("k", "v1:1"), backend.read("k"), backend.keys(), store.set("a", 1), store.get("a"),
    store.has("a"), store.keys(),
  ];
  for (const call of calls) assert.ok(isPromise(call));
  await Promise.all(calls);
  assert.ok(isPromise(store.delete("a")));
  assert.ok(isPromise(backend.remove("k")));
  const ns = new NamespacedStore(store, "n");
  assert.ok(isPromise(ns.list()));
  assert.ok(isPromise(ns.clear()));
  const ttl = new TtlStore(store, () => 0);
  assert.ok(isPromise(ttl.set("t", 1, 5)));
  assert.ok(isPromise(ttl.get("t")));
  assert.ok(isPromise(setMany(store, [])));
  assert.ok(isPromise(getMany(store, [])));
  assert.ok(isPromise(migrate(store, () => undefined)));
  await new Promise((resolve) => setTimeout(resolve, 20));
});

test("backend failures reject with BackendError", async () => {
  const store = new Store(new MemoryBackend({ failing: ["bad"] }));
  await assert.rejects(store.get("bad"), BackendError);
  await assert.rejects(store.set("bad", 1), BackendError);
  await assert.rejects(store.delete("bad"), BackendError);
  await assert.rejects(new CachedStore(store).get("bad"), BackendError);
  await assert.rejects(setMany(store, [["ok", 1], ["bad", 2], ["late", 3]]), BackendError);
  assert.deepEqual(await store.keys(), ["ok"]);
  await assert.rejects(getMany(store, ["ok", "bad"]), BackendError);
});

test("storing undefined rejects rather than throwing", async () => {
  const store = new Store(new MemoryBackend());
  let pending: Promise<void> | undefined;
  assert.doesNotThrow(() => {
    pending = store.set("u", undefined);
  });
  await assert.rejects(pending as Promise<void>, CodecError);
});

test("a corrupt value rejects with CodecError", async () => {
  const backend = new MemoryBackend();
  await backend.write("raw", "v0:{}");
  await assert.rejects(new Store(backend).get("raw"), CodecError);
});

test("the cache evicts the least recently used and forgets deleted keys", async () => {
  const store = new Store(new MemoryBackend());
  const cached = new CachedStore(store, 2);
  await cached.set("a", 1);
  await cached.set("b", 2);
  await cached.get("a");
  await cached.set("c", 3);
  await store.set("b", 20);
  await store.set("a", 10);
  assert.equal(await cached.get("a"), 1);
  assert.equal(await cached.get("b"), 20);
  assert.equal(cached.misses, 1);
  assert.equal(await cached.delete("a"), true);
  assert.equal(await cached.get("a"), undefined);
});

test("migrations skip unchanged values and report counts", async () => {
  const store = new Store(new MemoryBackend());
  await setMany(store, [["v:1", { n: 1 }], ["v:2", { n: 2 }], ["w", "keep"]]);
  const seen: string[] = [];
  const report = await migrate(store, (key, value) => {
    seen.push(key);
    if (!key.startsWith("v:")) return undefined;
    const n = (value as { n: number }).n;
    return n === 2 ? { n: 2 } : { n: n + 100 };
  });
  assert.deepEqual(seen, ["v:1", "v:2", "w"]);
  assert.deepEqual(report, { scanned: 3, changed: 1 });
  assert.deepEqual(await getMany(store, ["v:1", "v:2", "w"]), [{ n: 101 }, { n: 2 }, "keep"]);
});

test("expired entries are removed from the store", async () => {
  let clock = 0;
  const store = new Store(new MemoryBackend());
  const ttl = new TtlStore(store, () => clock);
  await ttl.set("a", [1, 2], 10);
  clock = 9;
  assert.deepEqual(await ttl.get("a"), [1, 2]);
  clock = 10;
  assert.equal(await ttl.get("a"), undefined);
  assert.equal(await store.has("a"), false);
  assert.equal(await ttl.get("never"), undefined);
});

test("namespaces never see each other's keys", async () => {
  const store = new Store(new MemoryBackend());
  const a = new NamespacedStore(store, "a");
  const ab = new NamespacedStore(store, "ab");
  await a.set("x", 1);
  await ab.set("y", 2);
  assert.deepEqual(await a.list(), ["x"]);
  assert.deepEqual(await ab.list(), ["y"]);
  assert.equal(await a.get("y"), undefined);
  assert.equal(await ab.clear(), 1);
  assert.deepEqual(await store.keys(), ["a:x"]);
});
