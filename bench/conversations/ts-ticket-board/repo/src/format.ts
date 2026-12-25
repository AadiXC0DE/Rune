import type { Board } from "./board.ts";
import { findTickets } from "./query.ts";
import type { Ticket } from "./types.ts";

const MINUTE = 60_000;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;

/** How long ago something was, in the largest unit that fits. */
export function formatAge(milliseconds: number): string {
  if (milliseconds < MINUTE) return "just now";
  if (milliseconds < HOUR) return `${Math.floor(milliseconds / MINUTE)} min`;
  if (milliseconds < DAY) return `${Math.floor(milliseconds / HOUR)} hours`;
  return `${Math.floor(milliseconds / DAY)} days`;
}

export function formatLine(ticket: Ticket, now: number = Date.now()): string {
  const mark = ticket.status === "open" ? " " : "x";
  const labels = ticket.labels.length > 0 ? ` (${ticket.labels.join(", ")})` : "";
  return `[${mark}] #${ticket.id} ${ticket.title}${labels}, ${ticket.author}, ${formatAge(now - ticket.openedAt)}`;
}

/** The tickets that match a query, one a line, and how many there are. */
export function formatList(board: Board, query: string, now: number = Date.now()): string {
  const found = findTickets(board, query);
  const lines = found.map((ticket) => formatLine(ticket, now));
  lines.push(found.length === 1 ? "1 ticket" : `${found.length} tickets`);
  return lines.join("\n");
}
