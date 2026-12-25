# ticket-board

The board behind our ticket app, as a small library without dependencies. Node runs the
TypeScript as it is, there is no build.

```ts
import { Board, findTickets } from "ticket-board";

const board = new Board();
board.open({ title: "Login is slow", author: "kim", labels: ["bug"] });
findTickets(board, "status:open label:bug login");
```

| File | What is in it |
|---|---|
| `src/board.ts` | The board: open, close, reopen, label and remove tickets |
| `src/query.ts` | The query language of the search field |
| `src/format.ts` | Tickets as lines of text |
| `src/persist.ts` | A board as JSON, and back |
| `src/replay.ts` | A board from the log of events |

## Queries

A query is a list of terms with spaces between them, and a ticket has to match all of them.
`status:`, `author:` and `label:` look at that field, any other word is looked for in the title.
Upper and lower case are the same.

## Tests

```sh
node --test
```
