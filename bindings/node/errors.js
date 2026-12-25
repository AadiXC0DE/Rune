// The base error both modules report through, kept apart so each can import it.

import { statSync } from "node:fs";

/**
 * Refuses a folder that is not there. The system says then that the program is
 * missing, which it is not.
 */
export function checkFolder(cwd) {
  if (cwd === undefined || statSync(cwd, { throwIfNoEntry: false })?.isDirectory()) return;
  throw new RuneError("OPTIONS", `rune cannot start in ${cwd}: there is no such folder`);
}

/** Base class for every failure this package reports. */
export class RuneError extends Error {
  constructor(code, message, options) {
    super(message, options);
    this.name = "RuneError";
    this.code = code;
  }
}
