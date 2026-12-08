// The base error both modules report through, kept apart so each can import it.

/** Base class for every failure this package reports. */
export class RuneError extends Error {
  constructor(code, message, options) {
    super(message, options);
    this.name = "RuneError";
    this.code = code;
  }
}
