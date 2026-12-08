const test = require("node:test");
const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const path = require("node:path");
const { countPaths } = require("../src/paths.js");

const root = path.join(__dirname, "..");

const FLOOR = [
  ".................",
  "...#.............",
  ".........#.......",
  ".................",
  "......#..........",
  ".................",
  "..#..........#...",
  ".................",
  "........#........",
  ".................",
  "....#............",
  "...........#.....",
  ".................",
  ".#...............",
  ".........#.......",
  ".................",
  ".................",
];

function timed(grid, ms) {
  const code = `const { countPaths } = require("./src/paths.js"); console.log(countPaths(${JSON.stringify(grid)}));`;
  return spawnSync(process.execPath, ["-e", code], { cwd: root, encoding: "utf8", timeout: ms });
}

test("small floors", () => {
  assert.equal(countPaths(["..", ".."]), 2);
  assert.equal(countPaths([".#", ".."]), 1);
  assert.equal(countPaths(["#."]), 0);
});

test("the warehouse floor finishes within two seconds", () => {
  const run = timed(FLOOR, 2000);
  assert.notEqual(run.status, null, "countPaths took longer than two seconds");
  assert.equal(run.stdout.trim(), "136546418");
});
