"use strict";

function pad(n) {
  return String(n).padStart(2, "0");
}

function formatDuration(ms) {
  if (!Number.isFinite(ms) || ms < 0) throw new RangeError(`not a duration: ${ms}`);
  const total = Math.floor(ms / 1000);
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  if (h > 0) return `${h}h ${pad(m)}m ${pad(s)}s`;
  if (m > 0) return `${m}m ${pad(s)}s`;
  return `${s}s`;
}

function parseDuration(label) {
  const match = /^(?:(\d+)h )?(?:(\d+)m )?(\d+)s$/.exec(String(label).trim());
  if (!match) throw new SyntaxError(`not a duration label: ${label}`);
  const [, h = "0", m = "0", s] = match;
  return ((Number(h) * 60 + Number(m)) * 60 + Number(s)) * 1000;
}

module.exports = { formatDuration, parseDuration };
