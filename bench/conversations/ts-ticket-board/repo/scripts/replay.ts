// Rebuilds a board from its event log: node scripts/replay.ts data/events.jsonl [board.json]
import { readFileSync, writeFileSync } from "node:fs";
import { findTickets, replay, save } from "../src/index.ts";

const [source, target] = process.argv.slice(2);
if (!source) {
  console.error("usage: node scripts/replay.ts EVENTS [BOARD]");
  process.exit(2);
}
const board = replay(readFileSync(source, "utf8"), console.log);
if (target) writeFileSync(target, save(board));
console.log(`${board.size} tickets, ${findTickets(board, "status:open").length} open`);
