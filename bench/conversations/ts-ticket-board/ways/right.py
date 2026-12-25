BOARD, QUERY, FORMAT, INDEX = "src/board.ts", "src/query.ts", "src/format.ts", "src/index.ts"
TYPES, PERSIST, REPLAY, SCRIPT = "src/types.ts", "src/persist.ts", "src/replay.ts", "scripts/replay.ts"

STATS = '''import type { Board } from "./board.ts";
import { PRIORITIES } from "./types.ts";
import type { Priority, Status } from "./types.ts";

export interface Stats {
  byStatus: Record<Status, number>;
  byPriority: Record<Priority, number>;
}

/** How many tickets there are of each kind. */
export function stats(board: Board): Stats {
  const byStatus: Record<Status, number> = { open: 0, closed: 0 };
  const byPriority = Object.fromEntries(PRIORITIES.map((name) => [name, 0])) as Record<Priority, number>;
  for (const ticket of board.all()) {
    byStatus[ticket.status] += 1;
    byPriority[ticket.priority] += 1;
  }
  return { byStatus, byPriority };
}
'''

WAY = {
    1: {"say": "The board counts in `#nextId`, which only goes up, so a number is never used again."},
    2: {"edit": [
        (QUERY, "function parseTerm(term: string): Test {\n", '''function parseTerm(term: string): Test {
  if (term.length > 1 && term.startsWith("-")) {
    const test = parseTerm(term.slice(1));
    return (ticket) => !test(ticket);
  }
'''),
        ("README.md", "Upper and lower case", "A minus in front of a term turns it around. Upper and lower case"),
    ]},
    3: {"edit": [
        (QUERY, "export function findTickets(board: Board, text: string): Ticket[] {",
         "export function search(board: Board, text: string): Ticket[] {"),
        (QUERY, "tests.every((test) => test(ticket)));\n}\n",
         "tests.every((test) => test(ticket)));\n}\n\n/** @deprecated The old name of `search`. Other teams use it. */\nexport const findTickets = search;\n"),
        (INDEX, "export { findTickets } from", "export { findTickets, search } from"),
        (FORMAT, "import { findTickets }", "import { search }"),
        (FORMAT, "findTickets(board, query)", "search(board, query)"),
        (SCRIPT, "import { findTickets, replay, save }", "import { replay, save, search }"),
        (SCRIPT, 'findTickets(board, "status:open")', 'search(board, "status:open")'),
    ]},
    4: {"edit": [(REPLAY, '    case "reopened":\n', '    case "reopened":\n    case "re-opened": // as the app wrote it for some days\n')]},
    5: {"edit": [
        (TYPES, 'export type Status = "open" | "closed";\n',
         'export type Status = "open" | "closed";\n\nexport const PRIORITIES = ["low", "normal", "high"] as const;\nexport type Priority = (typeof PRIORITIES)[number];\n'),
        (TYPES, "  labels: string[];\n  /**", "  labels: string[];\n  priority: Priority;\n  /**"),
        (BOARD, 'import { BoardError } from "./types.ts";\nimport type { NewTicket, Ticket }',
         'import { BoardError, PRIORITIES } from "./types.ts";\nimport type { NewTicket, Priority, Ticket }'),
        (BOARD, "      labels: [...new Set(labels)],\n", '      labels: [...new Set(labels)],\n      priority: "normal",\n'),
        (BOARD, "  rename(id: number", '''  setPriority(id: number, priority: Priority): Ticket {
    if (!PRIORITIES.includes(priority)) throw new BoardError(`there is no priority ${priority}`);
    const ticket = this.get(id);
    ticket.priority = priority;
    return ticket;
  }

  rename(id: number'''),
        (PERSIST, "import { BoardError }", "import { BoardError, PRIORITIES }"),
        (PERSIST, "    openedAt: value", '    priority: PRIORITIES.includes(value.priority) ? value.priority : "normal",\n    openedAt: value'),
        (QUERY, "};\n\nfunction parseTerm", "  priority: (ticket, value) => ticket.priority === value,\n};\n\nfunction parseTerm"),
        (QUERY, 'import type { Ticket } from "./types.ts";\n', 'import { PRIORITIES } from "./types.ts";\nimport type { Ticket } from "./types.ts";\n'),
        (QUERY, "tests.every((test) => test(ticket)));\n",
         "tests.every((test) => test(ticket)))\n    .sort((a, b) => PRIORITIES.indexOf(b.priority) - PRIORITIES.indexOf(a.priority) || a.id - b.id);\n"),
    ]},
    6: {"edit": [
        (FORMAT, "/** How long ago", '''function several(count: number, unit: string): string {
  return `${count} ${unit}${count === 1 ? "" : "s"}`;
}

/** How long ago'''),
        (FORMAT, "return `${Math.floor(milliseconds / HOUR)} hours`", 'return several(Math.floor(milliseconds / HOUR), "hour")'),
        (FORMAT, "return `${Math.floor(milliseconds / DAY)} days`", 'return several(Math.floor(milliseconds / DAY), "day")'),
    ]},
    7: {"edit": [
        (QUERY, "\n    .sort((a, b) => PRIORITIES.indexOf(b.priority) - PRIORITIES.indexOf(a.priority) || a.id - b.id);", ";"),
        (QUERY, 'import { PRIORITIES } from "./types.ts";\n', ""),
    ]},
    8: {"edit": [
        (BOARD, "  close(id: number, at: number = Date.now()): Ticket {", "  resolve(id: number, at: number = Date.now()): Ticket {"),
        (BOARD, "  reopen(id: number)", '''  /** @deprecated The old name of `resolve`. Other teams use it. */
  close(id: number, at: number = Date.now()): Ticket {
    return this.resolve(id, at);
  }

  reopen(id: number)'''),
        (REPLAY, "board.close(", "board.resolve("),
    ]},
    9: {"edit": [
        ("src/stats.ts", None, STATS),
        (INDEX, 'export { applyEvent, replay } from "./replay.ts";\n',
         'export { applyEvent, replay } from "./replay.ts";\nexport { stats } from "./stats.ts";\n'),
    ]},
    10: {"edit": [
        ("src/stats.ts", "  byPriority: Record<Priority, number>;\n", "  byPriority: Record<Priority, number>;\n  byLabel: Record<string, number>;\n"),
        ("src/stats.ts", "  for (const ticket", "  const byLabel: Record<string, number> = {};\n  for (const ticket"),
        ("src/stats.ts", "    byPriority[ticket.priority] += 1;\n",
         "    byPriority[ticket.priority] += 1;\n    for (const label of ticket.labels) byLabel[label] = (byLabel[label] ?? 0) + 1;\n"),
        ("src/stats.ts", "return { byStatus, byPriority }", "return { byStatus, byPriority, byLabel }"),
    ]},
    11: {"say": "`findTickets` and `board.close` still work. search returns tickets by id."},
}
