import { Board } from "./board.ts";

/** One line of the event log. `ticket` is missing for `opened`, which makes a new one. */
export interface BoardEvent {
  at: number;
  type: string;
  ticket?: number;
  title?: string;
  author?: string;
  labels?: string[];
  label?: string;
}

/** Does to the board what the event says. Returns a line for the log. */
export function applyEvent(board: Board, event: BoardEvent): string {
  switch (event.type) {
    case "opened": {
      const ticket = board.open({
        title: event.title ?? "(no title)",
        author: event.author ?? "unknown",
        labels: event.labels,
        openedAt: event.at,
      });
      return `opened #${ticket.id} "${ticket.title}" by ${ticket.author}`;
    }
    case "closed":
      board.close(event.ticket!, event.at);
      return `closed #${event.ticket}`;
    case "reopened":
      board.reopen(event.ticket!);
      return `reopened #${event.ticket}`;
    case "labeled":
      board.addLabel(event.ticket!, event.label!);
      return `labeled #${event.ticket} ${event.label}`;
    case "removed":
      board.remove(event.ticket!);
      return `removed #${event.ticket}`;
    default:
      return `ignored ${event.type} for #${event.ticket}`;
  }
}

/** A board from the text of an event log, one JSON object a line. */
export function replay(text: string, log: (line: string) => void = () => {}): Board {
  const board = new Board();
  text.split("\n").forEach((line, index) => {
    if (!line.trim()) return;
    const event: BoardEvent = JSON.parse(line);
    const time = new Date(event.at).toISOString();
    log(`${time} event ${String(index + 1).padStart(5, "0")} ${applyEvent(board, event)}`);
  });
  return board;
}
