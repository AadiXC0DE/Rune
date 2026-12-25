import { BoardError } from "./types.ts";
import type { NewTicket, Ticket } from "./types.ts";

/**
 * All tickets of one team. Tickets are kept in the order of their ids, and an id is never given
 * out twice, because people write them into commit messages.
 */
export class Board {
  #tickets = new Map<number, Ticket>();
  #nextId = 1;

  /** A board from tickets that exist already. */
  static from(tickets: Ticket[], nextId: number): Board {
    const board = new Board();
    for (const ticket of [...tickets].sort((a, b) => a.id - b.id)) {
      board.#tickets.set(ticket.id, { ...ticket, labels: [...ticket.labels] });
    }
    const highest = Math.max(0, ...board.#tickets.keys());
    board.#nextId = Math.max(nextId, highest + 1);
    return board;
  }

  get nextId(): number {
    return this.#nextId;
  }

  get size(): number {
    return this.#tickets.size;
  }

  /** Every ticket, by id. */
  all(): Ticket[] {
    return [...this.#tickets.values()];
  }

  get(id: number): Ticket {
    const ticket = this.#tickets.get(id);
    if (!ticket) throw new BoardError(`there is no ticket ${id}`);
    return ticket;
  }

  open({ title, author, labels = [], openedAt = Date.now() }: NewTicket): Ticket {
    if (!title.trim()) throw new BoardError("a ticket needs a title");
    const ticket: Ticket = {
      id: this.#nextId++,
      title: title.trim(),
      author,
      status: "open",
      labels: [...new Set(labels)],
      openedAt,
      closedAt: null,
    };
    this.#tickets.set(ticket.id, ticket);
    return ticket;
  }

  close(id: number, at: number = Date.now()): Ticket {
    const ticket = this.get(id);
    if (ticket.status === "closed") throw new BoardError(`ticket ${id} is closed already`);
    ticket.status = "closed";
    ticket.closedAt = at;
    return ticket;
  }

  reopen(id: number): Ticket {
    const ticket = this.get(id);
    if (ticket.status === "open") throw new BoardError(`ticket ${id} is open already`);
    ticket.status = "open";
    ticket.closedAt = null;
    return ticket;
  }

  addLabel(id: number, label: string): Ticket {
    const ticket = this.get(id);
    if (!ticket.labels.includes(label)) ticket.labels.push(label);
    return ticket;
  }

  removeLabel(id: number, label: string): Ticket {
    const ticket = this.get(id);
    ticket.labels = ticket.labels.filter((name) => name !== label);
    return ticket;
  }

  rename(id: number, title: string): Ticket {
    if (!title.trim()) throw new BoardError("a ticket needs a title");
    const ticket = this.get(id);
    ticket.title = title.trim();
    return ticket;
  }

  remove(id: number): void {
    this.get(id);
    this.#tickets.delete(id);
  }
}
