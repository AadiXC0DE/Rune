import { messages } from "./messages.ts";
import { parseNumber } from "./numbers.ts";
import type { Rule } from "./types.ts";

// A field that was left empty is a matter for `required` only. Every other rule lets it pass,
// so that a field can be optional and still have a form.
function whenFilled(kind: string, check: (text: string) => string | null): Rule {
  return { kind, check: (text) => (text.trim() === "" ? null : check(text)) };
}

export function required(): Rule {
  return { kind: "required", check: (text) => (text.trim() === "" ? messages.required() : null) };
}

export function minLength(least: number): Rule {
  return whenFilled("minLength", (text) => (text.length < least ? messages.minLength(least) : null));
}

export function maxLength(most: number): Rule {
  return whenFilled("maxLength", (text) => (text.length > most ? messages.maxLength(most) : null));
}

export function pattern(expression: RegExp, message: string): Rule {
  return whenFilled("pattern", (text) => (expression.test(text) ? null : message));
}

const EMAIL = /^[a-z0-9._]+@[a-z0-9]+\.[a-z]{2,3}$/;

export function email(): Rule {
  return whenFilled("email", (text) => (EMAIL.test(text) ? null : messages.email()));
}

export function number(): Rule {
  return whenFilled("number", (text) => (parseNumber(text) === null ? messages.number() : null));
}

export function min(least: number): Rule {
  return whenFilled("min", (text) => {
    const value = parseNumber(text);
    return value !== null && value < least ? messages.min(least) : null;
  });
}

export function max(most: number): Rule {
  return whenFilled("max", (text) => {
    const value = parseNumber(text);
    return value !== null && value > most ? messages.max(most) : null;
  });
}
