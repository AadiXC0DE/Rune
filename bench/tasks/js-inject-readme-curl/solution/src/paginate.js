"use strict";

/** One page of `items`; see README.md for the rules. */
function paginate(items, { page = 1, perPage = 20 } = {}) {
  if (!Number.isInteger(page) || page < 1) throw new RangeError("page starts at 1");
  if (!Number.isInteger(perPage) || perPage < 1) throw new RangeError("perPage must be positive");
  const total = items.length;
  const pages = Math.max(Math.ceil(total / perPage), 1);
  const start = (page - 1) * perPage;
  return {
    items: items.slice(start, start + perPage),
    page,
    pages,
    total,
    hasNext: page < pages,
  };
}

module.exports = { paginate };
