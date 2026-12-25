RULES, MESSAGES, INDEX, DOCS = "src/rules.ts", "src/messages.ts", "src/index.ts", "docs/API.md"
TYPES, VALIDATE, SCHEMA = "src/types.ts", "src/validate.ts", "src/schema.ts"
EXPORTS = "export { email, max, maxLength, min, minLength, number, pattern, required } from"

WAY = {
    1: {"say": "One: `firstError` in src/validate.ts stops at the first rule that is broken."},
    2: {"edit": [
        (RULES, "export function number(): Rule {", '''export function oneOf(allowed: string[]): Rule {
  return whenFilled("oneOf", (text) => (allowed.includes(text) ? null : messages.oneOf(allowed)));
}

export function number(): Rule {'''),
        (MESSAGES, "  number: ()", '  oneOf: (allowed: string[]) => `must be one of: ${allowed.join(", ")}`,\n  number: ()'),
        (INDEX, EXPORTS, "export { email, max, maxLength, min, minLength, number, oneOf, pattern, required } from"),
    ]},
    3: {"edit": [
        (DOCS, "- `min(n)`", "- `oneOf(values)`: only one of these values is allowed. Message: `must be one of: ` and the values\n- `min(n)`"),
        (RULES, "(text.length < least", "(text.trim().length < least"),
        (RULES, "(text.length > most", "(text.trim().length > most"),
    ]},
    4: {"edit": [
        (RULES, "const EMAIL = /^[a-z0-9._]+@[a-z0-9]+\\.[a-z]{2,3}$/;\n",
         "// Words with single dots between them, before the @ and after it.\nconst EMAIL = /^[a-z0-9_+-]+(\\.[a-z0-9_+-]+)*@([a-z0-9-]+\\.)+[a-z]{2,}$/i;\n"),
        (RULES, "EMAIL.test(text)", "EMAIL.test(text.trim())"),
    ]},
    5: {"edit": [
        ("src/iban.ts", None, '''/** Whether the check digits of an account number are right. Spaces and small letters are fine. */
export function isIban(text: string): boolean {
  const bare = text.replace(/\\s/g, "").toUpperCase();
  if (!/^[A-Z]{2}\\d{2}[A-Z0-9]{4,30}$/.test(bare)) return false;
  // The first four go to the end, A becomes 10 and Z 35, and the rest of a division by 97 is 1.
  let rest = 0;
  for (const sign of bare.slice(4) + bare.slice(0, 4)) {
    for (const digit of String(parseInt(sign, 36))) rest = (rest * 10 + Number(digit)) % 97;
  }
  return rest === 1;
}
'''),
        (RULES, 'import { messages }', 'import { isIban } from "./iban.ts";\nimport { messages }'),
        (RULES, "export function number(): Rule {", '''export function iban(): Rule {
  return whenFilled("iban", (text) => (isIban(text) ? null : messages.iban()));
}

export function number(): Rule {'''),
        (MESSAGES, "  number: ()", '  iban: () => "is not a valid IBAN",\n  number: ()'),
        (INDEX, "export { email, max,", "export { email, iban, max,"),
        (DOCS, "- `oneOf(values)`", "- `iban()`: has to be a bank account with the right check digits. Message: `is not a valid IBAN`\n- `oneOf(values)`"),
    ]},
    6: {"edit": [
        (TYPES, "  errors: Record<string, string>;\n", "  errors: Record<string, string>;\n  /** The labels of the fields with an error, in the order of the form. */\n  labels: string[];\n  /** The name of the first field with an error. */\n  first: string | null;\n"),
        (VALIDATE, "  return { ok: Object.keys(errors).length === 0, errors };\n}\n", '''  const names = Object.keys(form.fields).filter((name) => name in errors);
  return {
    ok: names.length === 0,
    errors,
    labels: names.map((name) => form.fields[name].label),
    first: names[0] ?? null,
  };
}

/** One sentence for the top of the page, empty when everything is fine. */
export function summary(result: Result): string {
  return result.ok ? "" : `Please check: ${result.labels.join(", ")}`;
}
'''),
        (INDEX, "export { validate } from", "export { summary, validate } from"),
        (DOCS, "- `parseNumber(text)`", "- `summary(result)`: one sentence that names the fields to look at again, for the top of the page\n- `parseNumber(text)`"),
    ]},
    7: {"edit": [
        (MESSAGES, "adress", "address"),
        (DOCS, "adress`", "address`"),
        ("README.md", "adress", "address"),
    ]},
    8: {"edit": [
        (TYPES, "  /** The name of the first field with an error. */\n  first: string | null;\n", ""),
        (VALIDATE, "    first: names[0] ?? null,\n", ""),
    ]},
    9: {"edit": [
        (SCHEMA, None, '''import type { Form } from "./types.ts";

/** The same form as a JSON Schema, for programs that are not written in TypeScript. */
export function toJsonSchema(form: Form): Record<string, unknown> {
  const properties: Record<string, Record<string, unknown>> = {};
  const required: string[] = [];
  for (const [name, { label, rules }] of Object.entries(form.fields)) {
    const isNumber = rules.some((rule) => rule.kind === "number");
    properties[name] = { type: isNumber ? "number" : "string", title: label };
    if (rules.some((rule) => rule.kind === "required")) required.push(name);
  }
  return { type: "object", properties, required };
}
'''),
        (INDEX, 'export { summary', 'export { toJsonSchema } from "./schema.ts";\nexport { summary'),
        (DOCS, "- `parseNumber(text)`", "- `toJsonSchema(form)`: the same form as a JSON Schema, for the backend\n- `parseNumber(text)`"),
    ]},
    10: {"edit": [
        (TYPES, "  check(text: string): string | null;\n}\n", "  check(text: string): string | null;\n  /** What a JSON Schema says for this rule. */\n  schema?: Record<string, unknown>;\n}\n"),
        (RULES, "function whenFilled(kind: string, check: (text: string) => string | null): Rule {\n  return { kind, check:",
         "function whenFilled(kind: string, check: (text: string) => string | null, schema = {}): Rule {\n  return { kind, schema, check:"),
        (RULES, "messages.minLength(least) : null));", "messages.minLength(least) : null), { minLength: least });"),
        (RULES, "messages.maxLength(most) : null));", "messages.maxLength(most) : null), { maxLength: most });"),
        (RULES, "(expression.test(text) ? null : message));", "(expression.test(text) ? null : message), { pattern: expression.source });"),
        (RULES, "messages.oneOf(allowed)));", "messages.oneOf(allowed)), { enum: [...allowed] });"),
        (RULES, "messages.min(least) : null;\n  });", "messages.min(least) : null;\n  }, { minimum: least });"),
        (RULES, "messages.max(most) : null;\n  });", "messages.max(most) : null;\n  }, { maximum: most });"),
        (SCHEMA, "title: label };", "title: label, ...Object.assign({}, ...rules.map((rule) => rule.schema)) };"),
    ]},
    11: {"say": "oneOf, iban, summary and toJsonSchema."},
}
