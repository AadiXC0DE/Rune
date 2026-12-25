import type { Field, Form, Result, Values } from "./types.ts";

/** The first thing that is wrong with a field. More than one message at a time helps nobody. */
function firstError(field: Field, text: string): string | null {
  for (const rule of field.rules) {
    const error = rule.check(text);
    if (error !== null) return error;
  }
  return null;
}

/** Checks everything that was filled in. */
export function validate(form: Form, values: Values): Result {
  const errors: Record<string, string> = {};
  for (const [name, field] of Object.entries(form.fields)) {
    const error = firstError(field, values[name] ?? "");
    if (error !== null) errors[name] = error;
  }
  return { ok: Object.keys(errors).length === 0, errors };
}
