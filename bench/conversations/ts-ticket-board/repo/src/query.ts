import type { Board } from "./board.ts";
import type { Ticket } from "./types.ts";

type Test = (ticket: Ticket) => boolean;

const FIELDS: Record<string, (ticket: Ticket, value: string) => boolean> = {
  status: (ticket, value) => ticket.status === value,
  author: (ticket, value) => ticket.author.toLowerCase() === value,
  label: (ticket, value) => ticket.labels.some((label) => label.toLowerCase() === value),
};

function parseTerm(term: string): Test {
  const colon = term.indexOf(":");
  const field = colon > 0 ? FIELDS[term.slice(0, colon)] : undefined;
  if (field) {
    const value = term.slice(colon + 1);
    return (ticket) => field(ticket, value);
  }
  return (ticket) => ticket.title.toLowerCase().includes(term);
}

/** The tests a query stands for. A ticket is found when it passes all of them. */
export function parseQuery(text: string): Test[] {
  return text.toLowerCase().split(/\s+/).filter(Boolean).map(parseTerm);
}

/** The tickets that match a query, by id. An empty query finds everything. */
export function findTickets(board: Board, text: string): Ticket[] {
  const tests = parseQuery(text);
  return board.all().filter((ticket) => tests.every((test) => test(ticket)));
}
