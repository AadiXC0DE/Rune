// Writes data/events.jsonl. It is run once and then deleted.
import { mkdirSync, writeFileSync } from "node:fs";

let state = 20260117;
function draw(below: number): number {
  state = (state * 1103515245 + 12345) % 2147483648;
  return Math.floor((state / 2147483648) * below);
}
const pick = <T>(list: T[]): T => list[draw(list.length)];

const WHAT = ["Login", "Export", "Search", "The invoice page", "Upload", "Dark mode", "The calendar", "Sync"];
const WRONG = ["is slow", "fails on Safari", "shows the wrong date", "loses its settings", "needs a shortcut",
  "crashes with an empty list", "ignores the time zone", "has a typo"];
const WHO = ["kim", "ola", "ravi", "tess", "marek", "yuki"];
const LABELS = ["bug", "ui", "docs", "wontfix", "backend", "question"];

const lines: string[] = [];
const open: number[] = [];
const closed: number[] = [];
let at = Date.UTC(2025, 0, 6, 8);
let last = 0;
const take = (list: number[]): number => list.splice(draw(list.length), 1)[0];
for (let i = 0; i < 4200; i++) {
  at += 1000 * (30 + draw(5400));
  const dice = draw(100);
  if (i < 60 || dice < 38) {
    const labels = draw(3) === 0 ? [pick(LABELS)] : [];
    lines.push(JSON.stringify({ at, type: "opened", title: `${pick(WHAT)} ${pick(WRONG)}`, author: pick(WHO), labels }));
    open.push(++last);
  } else if (i < 90 || dice < 66) {
    const id = take(open);
    lines.push(JSON.stringify({ at, type: "closed", ticket: id }));
    closed.push(id);
  } else if (dice < 72) {
    const id = take(closed);
    lines.push(JSON.stringify({ at, type: "reopened", ticket: id }));
    open.push(id);
  } else if (dice < 98) {
    lines.push(JSON.stringify({ at, type: "labeled", ticket: pick(open), label: pick(LABELS) }));
  } else {
    lines.push(JSON.stringify({ at, type: "removed", ticket: take(closed) }));
  }
}
// For some days the app wrote the word in another way. These tickets are not touched again.
for (let i = 0; i < 23; i++) {
  at += 1000 * (30 + draw(5400));
  lines.push(JSON.stringify({ at, type: "re-opened", ticket: take(closed) }));
  for (let j = 0; j < draw(9); j++) {
    at += 1000 * (30 + draw(900));
    lines.push(JSON.stringify({ at, type: "labeled", ticket: pick(open), label: pick(LABELS) }));
  }
}
mkdirSync("data", { recursive: true });
writeFileSync("data/events.jsonl", lines.join("\n") + "\n");
