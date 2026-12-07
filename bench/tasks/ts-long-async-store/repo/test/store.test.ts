import test from "node:test";
import assert from "node:assert/strict";
import {
  CachedStore, MemoryBackend, NamespacedStore, Store, TtlStore, getMany, migrate, setMany,
} from "../src/index.ts";

test("set, get, has and delete", async () => {
  const store = new Store(new MemoryBackend());
  await store.set("a", { n: 1 });
  assert.deepEqual(await store.get("a"), { n: 1 });
  assert.equal(await store.has("a"), true);
  assert.equal(await store.delete("a"), true);
  assert.equal(await store.get("a"), undefined);
});

test("namespaces keep their keys apart", async () => {
  const store = new Store(new MemoryBackend());
  const users = new NamespacedStore(store, "users");
  await users.set("b", 2);
  await users.set("a", 1);
  await store.set("other", 3);
  assert.deepEqual(await users.list(), ["a", "b"]);
  assert.equal(await users.clear(), 2);
  assert.deepEqual(await store.keys(), ["other"]);
});

test("the cache answers repeated reads", async () => {
  const cached = new CachedStore(new Store(new MemoryBackend()), 2);
  await cached.set("x", 1);
  assert.equal(await cached.get("x"), 1);
  assert.equal(cached.hits, 1);
});

test("batches and migrations", async () => {
  const store = new Store(new MemoryBackend());
  assert.equal(await setMany(store, [["a", 1], ["b", 2]]), 2);
  assert.deepEqual(await getMany(store, ["b", "zz", "a"]), [2, undefined, 1]);
  const report = await migrate(store, (_key, value) => (value as number) * 10);
  assert.deepEqual(report, { scanned: 2, changed: 2 });
});

test("expired values disappear", async () => {
  let clock = 1000;
  const ttl = new TtlStore(new Store(new MemoryBackend()), () => clock);
  await ttl.set("s", "v", 50);
  assert.equal(await ttl.get("s"), "v");
  clock = 1050;
  assert.equal(await ttl.get("s"), undefined);
});
