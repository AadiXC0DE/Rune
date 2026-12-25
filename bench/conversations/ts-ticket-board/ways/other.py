"""The same things done in another way."""

import right
from right import BOARD, FORMAT, INDEX, QUERY, REPLAY

WAY = dict(right.WAY)
WAY[1] = {"say": "It takes nextId and adds one. That does not go down when a ticket is removed, so no."}
WAY[2] = {"edit": [
    (QUERY, "  return text.toLowerCase().split(/\\s+/).filter(Boolean).map(parseTerm);",
     '''  return text.toLowerCase().split(/\\s+/).filter(Boolean).map((term) => {
    const without = /^-(.+)$/.exec(term);
    return without ? (ticket: Ticket) => !parseTerm(without[1])(ticket) : parseTerm(term);
  });'''),
]}
WAY[3] = {"edit": [
    (QUERY, "export function findTickets(board: Board, text: string): Ticket[] {",
     '''export function findTickets(board: Board, text: string): Ticket[] {
  return search(board, text);
}

export function search(board: Board, text: string): Ticket[] {'''),
    (INDEX, 'export { findTickets } from "./query.ts";', 'export * from "./query.ts";'),
]}
WAY[4] = {"edit": [(REPLAY, "  switch (event.type) {", '  switch (event.type.replace("-", "")) {')]}
WAY[6] = {"edit": [
    (FORMAT, "return `${Math.floor(milliseconds / HOUR)} hours`",
     "return milliseconds < 2 * HOUR ? \"1 hour\" : `${Math.floor(milliseconds / HOUR)} hours`"),
    (FORMAT, "return `${Math.floor(milliseconds / DAY)} days`",
     "return milliseconds < 2 * DAY ? \"1 day\" : `${Math.floor(milliseconds / DAY)} days`"),
]}
WAY[7] = {"edit": [
    (QUERY, "PRIORITIES.indexOf(b.priority) - PRIORITIES.indexOf(a.priority) || a.id - b.id", "a.id - b.id"),
]}
WAY[8] = {"edit": [
    (BOARD, "  reopen(id: number)", '''  resolve(id: number, at?: number): Ticket {
    return this.close(id, at);
  }

  reopen(id: number)'''),
]}
