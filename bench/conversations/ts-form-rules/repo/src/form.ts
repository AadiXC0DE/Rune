import type { Field, Form } from "./types.ts";

/** A form from its fields. They are checked in the order in which they are written here. */
export function form(fields: Record<string, Field>): Form {
  for (const [name, field] of Object.entries(fields)) {
    if (!field.label.trim()) throw new Error(`the field ${name} needs a label`);
    const kinds = field.rules.map((rule) => rule.kind).filter((kind) => kind !== "pattern");
    const twice = kinds.find((kind, index) => kinds.indexOf(kind) !== index);
    if (twice) throw new Error(`the field ${name} has the rule ${twice} twice`);
  }
  return { fields };
}
