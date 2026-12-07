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
  const rows = grid.length;
  const cols = grid[0].length;
  function walk(r, c) {
    if (r >= rows || c >= cols || grid[r][c] === "#") return 0;
    if (r === rows - 1 && c === cols - 1) return 1;
    return (walk(r + 1, c) + walk(r, c + 1)) % MOD;
  }
  return walk(0, 0);
}

module.exports = { countPaths, MOD };
