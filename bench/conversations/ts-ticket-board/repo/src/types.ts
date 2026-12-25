export type Status = "open" | "closed";

export interface Ticket {
  id: number;
  title: string;
  author: string;
  status: Status;
  labels: string[];
  /** Milliseconds since 1970. */
  openedAt: number;
  closedAt: number | null;
}

export interface NewTicket {
  title: string;
  author: string;
  labels?: string[];
  openedAt?: number;
}

/** Thrown for a ticket that does not exist or cannot be changed that way. */
export class BoardError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "BoardError";
  }
}
