"use strict";

const PARTS = { d: 86400, h: 3600, m: 60, s: 0 };

/** Seconds in a duration such as "1h30m" or "2d4h10s". */
function parseDuration(text) {
  const clean = String(text).trim();
  if (!/^(\d+[dhms])+$/.test(clean)) throw new SyntaxError(`not a duration: ${text}`);
  let total = 0;
  for (const [, amount, unit] of clean.matchAll(/(\d+)([dhms])/g)) {
    total += Number(amount) * PARTS[unit];
  }
  return total;
}

function parseIso(iso) {
  const [y, m, d] = iso.split("-").map(Number);
  return { y, m, d };
}

function daysIn(year, month) {
  return new Date(Date.UTC(year, month, 0)).getUTCDate();
}

function iso(y, m, d) {
  return `${String(y).padStart(4, "0")}-${String(m).padStart(2, "0")}-${String(d).padStart(2, "0")}`;
}

/** Moves a date by whole months; a day past the end of the new month becomes its last day. */
function addMonths(isoDate, months) {
  const { y, m, d } = parseIso(isoDate);
  const index = y * 12 + (m - 1) + months;
  const year = Math.floor(index / 12);
  const month = (index % 12) + 1;
  const date = new Date(Date.UTC(year, month - 1, d));
  return iso(date.getUTCFullYear(), date.getUTCMonth() + 1, date.getUTCDate());
}

function addDays(isoDate, days) {
  const { y, m, d } = parseIso(isoDate);
  const date = new Date(Date.UTC(y, m - 1, d + days));
  return iso(date.getUTCFullYear(), date.getUTCMonth() + 1, date.getUTCDate());
}

module.exports = { parseDuration, addMonths, addDays, daysIn };
