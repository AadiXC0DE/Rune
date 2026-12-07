"use strict";

/** Pads to `width`; with align "center" any odd space goes on the right. */
function pad(text, width, fill = " ", align = "left") {
  const s = String(text);
  const room = Math.max(width - s.length, 0);
  if (align === "right") return fill.repeat(room) + s;
  if (align === "center") {
    const left = Math.floor(room / 2);
    return fill.repeat(left) + s + fill.repeat(room - left);
  }
  return s + fill.repeat(room);
}

const UNITS = ["B", "KB", "MB", "GB", "TB"];

/** Decimal units with one decimal place: 1500 is "1.5 KB"; plain bytes have none. */
function formatBytes(n) {
  let value = n;
  let unit = 0;
  while (Math.abs(value) >= 1000 && unit < UNITS.length - 1) {
    value /= 1000;
    unit++;
  }
  return unit === 0 ? `${value} B` : `${value.toFixed(1)} ${UNITS[unit]}`;
}

/** Words split on spaces, dashes and underscores, joined in camelCase. */
function camelCase(text) {
  const words = String(text).split(/[\s_-]+/).filter(Boolean);
  return words
    .map((w, i) => (i === 0 ? w.toLowerCase() : w[0].toUpperCase() + w.slice(1).toLowerCase()))
    .join("");
}

function ordinal(n) {
  const tens = Math.abs(n) % 100;
  if (tens >= 11 && tens <= 13) return `${n}th`;
  switch (Math.abs(n) % 10) {
    case 1:
      return `${n}st`;
    case 2:
      return `${n}nd`;
    case 3:
      return `${n}rd`;
    default:
      return `${n}th`;
  }
}

module.exports = { pad, formatBytes, camelCase, ordinal };
