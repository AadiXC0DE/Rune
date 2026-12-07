const PREFIX = "v1:";

export class CodecError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "CodecError";
  }
}

/** Serialises a value for the backend; undefined cannot be stored. */
export function encode(value: unknown): string {
  if (value === undefined) {
    throw new CodecError("cannot store undefined");
  }
  return PREFIX + JSON.stringify(value);
}

export function decode(text: string): unknown {
  if (!text.startsWith(PREFIX)) {
    throw new CodecError(`unknown format: ${text.slice(0, 8)}`);
  }
  return JSON.parse(text.slice(PREFIX.length));
}
