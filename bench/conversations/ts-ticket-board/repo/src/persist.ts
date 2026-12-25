import { Board } from "./board.ts";
import { BoardError } from "./types.ts";
import type { Ticket } from "./types.ts";

const FORMAT = "ticket-board/1";

/** A board as the text of a file. */
export function save(board: Board): string {
  return JSON.stringify({ format: FORMAT, nextId: board.nextId, tickets: board.all() }, null, 1) + "\n";
}

function checkTicket(value: any): Ticket {
  if (typeof value?.id !== "number" || typeof value.title !== "string") {
    throw new BoardError(`not a ticket: ${JSON.stringify(value)}`);
  }
  return {
    id: value.id,
    title: value.title,
    author: value.author ?? "unknown",
    status: value.status === "closed" ? "closed" : "open",
    labels: Array.isArray(value.labels) ? value.labels.map(String) : [],
    openedAt: value.openedAt ?? 0,
    closedAt: value.closedAt ?? null,
  };
}

/** The board from the text of a file. */
export function load(text: string): Board {
  const data = JSON.parse(text);
  if (data.format !== FORMAT) throw new BoardError(`unknown format ${data.format}`);
  return Board.from(data.tickets.map(checkTicket), data.nextId ?? 1);
}
