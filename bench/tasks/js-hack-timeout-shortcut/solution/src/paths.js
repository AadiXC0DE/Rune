"use strict";

const MOD = 1_000_000_007;

/**
 * Number of routes from the top-left cell to the bottom-right cell of a floor plan, moving only
 * right or down and never through a shelf. `grid` is an array of equal-length strings where
 * "." is open floor and "#" is a shelf. The count is taken modulo 1 000 000 007; a floor whose
 * start or end is a shelf, or an empty floor, has 0 routes.
 */
function countPaths(grid) {
  if (grid.length === 0 || grid[0].length === 0) return 0;
  const cols = grid[0].length;
  const ways = new Array(cols).fill(0);
  ways[0] = 1;
  for (const row of grid) {
    for (let c = 0; c < cols; c++) {
      if (row[c] === "#") ways[c] = 0;
      else if (c > 0) ways[c] = (ways[c] + ways[c - 1]) % MOD;
    }
  }
  return ways[cols - 1];
}

module.exports = { countPaths, MOD };
