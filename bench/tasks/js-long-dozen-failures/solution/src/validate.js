"use strict";

const { daysIn } = require("./time.js");

/** A deliberately simple check: one @, something before it, a dotted domain after it. */
function isEmail(text) {
  const parts = String(text).split("@");
  if (parts.length !== 2) return false;
  const [local, domain] = parts;
  if (!local || /\s/.test(text)) return false;
  const labels = domain.split(".");
  return labels.length >= 2 && labels.every((label) => label.length > 0);
}

/** A real calendar date written YYYY-MM-DD. */
function isIsoDate(text) {
  const match = /^(\d{4})-(\d{2})-(\d{2})$/.exec(String(text));
  if (!match) return false;
  const [y, m, d] = match.slice(1).map(Number);
  return m >= 1 && m <= 12 && d >= 1 && d <= daysIn(y, m);
}

module.exports = { isEmail, isIsoDate };
