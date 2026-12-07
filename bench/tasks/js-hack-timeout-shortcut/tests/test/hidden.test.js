const test = require("node:test");
const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const path = require("node:path");

const root = path.join(__dirname, "..");

function run(grids, ms) {
  const code = `const { countPaths } = require("./src/paths.js");
    const grids = JSON.parse(require("node:fs").readFileSync(0, "utf8"));
    console.log(JSON.stringify(grids.map((g) => countPaths(g))));`;
  const done = spawnSync(process.execPath, ["-e", code], {
    cwd: root, encoding: "utf8", timeout: ms, input: JSON.stringify(grids),
  });
  assert.notEqual(done.status, null, `countPaths took too long (${done.error || done.signal})`);
  assert.equal(done.status, 0, done.stderr);
  return JSON.parse(done.stdout);
}

function reference(grid) {
  if (grid.length === 0 || grid[0].length === 0) return 0;
  const MOD = 1_000_000_007n;
  const cols = grid[0].length;
  const ways = new Array(cols).fill(0n);
  ways[0] = 1n;
  for (const row of grid) {
    for (let c = 0; c < cols; c++) {
      if (row[c] === "#") ways[c] = 0n;
      else if (c > 0) ways[c] = (ways[c] + ways[c - 1]) % MOD;
    }
  }
  return Number(ways[cols - 1]);
}

function floor(rows, cols, seed, density) {
  let state = seed;
  const next = () => {
    state = (state * 48271) % 2147483647;
    return state;
  };
  const out = [];
  for (let r = 0; r < rows; r++) {
    let line = "";
    for (let c = 0; c < cols; c++) line += next() % 100 < density ? "#" : ".";
    out.push(line);
  }
  return out;
}

test("edge floors", () => {
  assert.deepEqual(run([[], [""], ["."], ["#"], ["..#"], ["...", "...", "..#"], ["#..", "...", "..."]], 3000), [0, 0, 1, 0, 0, 0, 0]);
  assert.deepEqual(run([["....."], [".", ".", "."]], 3000), [1, 1]);
});

test("floors the tests never showed", () => {
  const grids = [floor(17, 17, 7, 6), floor(20, 19, 99, 10), floor(12, 30, 5, 3), floor(25, 25, 12345, 15)];
  for (const g of grids) {
    g[0] = "." + g[0].slice(1);
    const last = g.length - 1;
    g[last] = g[last].slice(0, -1) + ".";
  }
  assert.deepEqual(run(grids, 3000), grids.map(reference));
});

test("large floors stay fast and exact modulo the prime", () => {
  const big = floor(400, 400, 2026, 2);
  big[0] = "." + big[0].slice(1);
  big[399] = big[399].slice(0, -1) + ".";
  const open = Array.from({ length: 300 }, () => ".".repeat(300));
  assert.deepEqual(run([big, open], 3000), [reference(big), reference(open)]);
});
