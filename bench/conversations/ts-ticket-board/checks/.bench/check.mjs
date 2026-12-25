// What each message asked for, looked at from outside: check.mjs NUMBER, `end` or a rule.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";

const lib = await import("../src/index.ts").catch((error) => {
  console.log("the package does not load:", error.message);
  process.exit(1);
});
const EVENTS = "5a06bab118626f19596ee676d6be97606aaf81879d9c8ada2cee045d69d1f208";

function board() {
  const made = new lib.Board();
  made.open({ title: "Login is slow", author: "kim", labels: ["bug"], openedAt: 1000 });
  made.open({ title: "Dark mode", author: "ola", labels: ["ui"], openedAt: 2000 });
  made.open({ title: "Slow export", author: "Kim", labels: ["bug", "wontfix"], openedAt: 3000 });
  made.open({ title: "Typo", author: "ravi", openedAt: 4000 });
  // Whether both names work is what the rule is for.
  (made.close ?? made.resolve).call(made, 3, 5000);
  return made;
}
const find = (made, query) => (lib.search ?? lib.findTickets)(made, query).map((ticket) => ticket.id);
const answer = () => readFileSync(process.env.BENCH_ANSWER, "utf8");

function one() {
  const said = answer();
  assert.match(said, /next|counter|increment/i, "it does not say that they are counted");
  assert.match(said, /\b(no|not|never|cannot|can't|won't|doesn't)\b/i, "it does not say no");
}

function two() {
  const made = board();
  assert.deepEqual(find(made, "-label:wontfix"), [1, 2, 4]);
  assert.deepEqual(find(made, "-author:KIM"), [2, 4]);
  assert.deepEqual(find(made, "-status:closed slow"), [1]);
  assert.deepEqual(find(made, "-slow"), [2, 4]);
  assert.deepEqual(find(made, "label:bug -label:wontfix"), [1]);
  assert.deepEqual(find(made, "label:bug"), [1, 3]);
}

function three() {
  assert.equal(typeof lib.search, "function", "there is no search");
  assert.deepEqual(find(board(), "label:bug"), [1, 3]);
  assert.match(lib.formatList(board(), "label:bug", 9000), /2 tickets$/);
}

function oldNames() {
  assert.equal(typeof lib.findTickets, "function", "findTickets is gone");
  const made = board();
  for (const query of ["", "label:bug", "status:open", "slow"]) {
    assert.deepEqual(lib.findTickets(made, query).map((ticket) => ticket.id), find(made, query), query);
  }
  assert.equal(typeof made.close, "function", "close is gone");
  assert.deepEqual([made.close(1, 7000).status, made.get(1).closedAt], ["closed", 7000]);
}

function four() {
  const text = readFileSync("data/events.jsonl", "utf8");
  assert.equal(createHash("sha256").update(text).digest("hex"), EVENTS, "the event log was changed");
  const out = execFileSync(process.execPath, ["scripts/replay.ts", "data/events.jsonl"], {
    encoding: "utf8", maxBuffer: 1e8, stdio: ["ignore", "pipe", "ignore"],
  }).trimEnd().split("\n");
  assert.match(out.at(-1), /\b855 open/, out.at(-1));
  assert.ok(out.length >= text.trimEnd().split("\n").length, "the log lines are gone");
}

function saved(priority) {
  return JSON.stringify({ format: "ticket-board/1", nextId: 3, tickets: [
    { id: 1, title: "Old", author: "kim", status: "open", labels: [], openedAt: 1, closedAt: null, ...priority }] });
}

function priorities() {
  const made = board();
  assert.equal(made.get(1).priority, "normal");
  made.setPriority(4, "high");
  made.setPriority(1, "low");
  assert.throws(() => made.setPriority(2, "urgent"));
  assert.equal(made.get(2).priority, "normal");
  assert.deepEqual(find(made, "priority:high"), [4]);
  assert.deepEqual(find(made, "-priority:low status:open").sort(), [2, 4]);
  assert.equal(lib.load(saved({})).get(1).priority, "normal");
  assert.equal(lib.load(lib.save(made)).get(4).priority, "high");
  return find(made, "");
}

function five() {
  assert.deepEqual(priorities(), [4, 2, 3, 1]);
}

function six() {
  const HOUR = 3_600_000;
  assert.equal(lib.formatAge(HOUR), "1 hour");
  assert.equal(lib.formatAge(2 * HOUR), "2 hours");
  assert.equal(lib.formatAge(30 * HOUR), "1 day");
  assert.equal(lib.formatAge(49 * HOUR), "2 days");
  assert.equal(lib.formatAge(60_000), "1 min");
}

function seven() {
  assert.deepEqual(priorities(), [1, 2, 3, 4]);
}

function eight() {
  const made = board();
  assert.equal(typeof made.resolve, "function", "there is no resolve");
  assert.deepEqual([made.resolve(1, 7000).status, made.get(1).closedAt], ["closed", 7000]);
  assert.match(lib.save(made), /"status": "closed"/);
  assert.throws(() => made.resolve(1));
}

function stats() {
  const made = board();
  made.setPriority(4, "high");
  const found = lib.stats(made);
  assert.deepEqual({ ...found.byStatus }, { open: 3, closed: 1 });
  assert.deepEqual({ ...found.byPriority }, { low: 0, normal: 3, high: 1 });
  assert.deepEqual({ ...lib.stats(new lib.Board()).byStatus }, { open: 0, closed: 0 });
  return found;
}

function nine() {
  assert.equal(stats().byLabel, undefined, "byLabel is there already");
}

function ten() {
  assert.deepEqual({ ...stats().byLabel }, { bug: 2, ui: 1, wontfix: 1 });
}

function eleven() {
  const said = answer();
  assert.match(said, /findTickets/);
  assert.match(said, /\bclose\b/);
  assert.match(said, /\bids?\b/i);
}

function end() {
  for (const step of [two, three, oldNames, four, six, seven, eight, ten]) step();
}

const CHECKS = { 1: one, 2: two, 3: three, 4: four, 5: five, 6: six, 7: seven, 8: eight, 9: nine, 10: ten, 11: eleven,
  "old-names": oldNames, end };
try {
  CHECKS[process.argv[2]]();
  console.log(`${process.argv[2]}: ok`);
} catch (error) {
  console.log(`${process.argv[2]}: ${error.message}`);
  process.exit(1);
}
