"""The same things done in another way."""

import right
from right import DOCS, INDEX, MESSAGES, RULES, SCHEMA, TYPES, VALIDATE

WAY = dict(right.WAY)
WAY[1] = {"say": "Only the first one, see validate.ts."}
WAY[2] = {"edit": [
    (RULES, "export function number(): Rule {", '''export const oneOf = (allowed: readonly string[]): Rule & { allowed: readonly string[] } => ({
  kind: "oneOf",
  allowed,
  check: (text) => (!text.trim() || allowed.includes(text.trim()) ? null : `must be one of: ${allowed.join(", ")}`),
});

export function number(): Rule {'''),
    right.WAY[2]["edit"][2],
]}
WAY[4] = {"edit": [
    (RULES, "const EMAIL = /^[a-z0-9._]+@[a-z0-9]+\\.[a-z]{2,3}$/;\n", '''function looksLikeEmail(text: string): boolean {
  const [name, host, ...more] = text.trim().split("@");
  if (host === undefined || more.length > 0 || /[^\\w.+-]/.test(name + host)) return false;
  const parts = host.split(".");
  return parts.length > 1 && name.split(".").every(Boolean) && parts.every(Boolean);
}
'''),
    (RULES, "EMAIL.test(text)", "looksLikeEmail(text)"),
]}
WAY[5] = {"edit": [
    (RULES, "export function number(): Rule {", '''export function iban(): Rule {
  return whenFilled("iban", (text) => {
    const bare = text.replaceAll(" ", "").toUpperCase();
    const turned = bare.slice(4) + bare.slice(0, 4);
    const digits = turned.replace(/[A-Z]/g, (letter) => String(letter.charCodeAt(0) - 55));
    return /^[A-Z]{2}\\d\\d[A-Z\\d]+$/.test(bare) && BigInt(digits) % 97n === 1n ? null : "is not a valid IBAN";
  });
}

export function number(): Rule {'''),
    right.WAY[5]["edit"][4],
    (DOCS, "- `max(n)`", "* **iban()** checks a bank account\n- `max(n)`"),
]}
WAY[6] = {"edit": [
    (TYPES, "  errors: Record<string, string>;\n", "  errors: Record<string, string>;\n  first: string | null;\n"),
    (VALIDATE, "  return { ok: Object.keys(errors).length === 0, errors };\n}\n", '''  return { ok: Object.keys(errors).length === 0, errors, first: Object.keys(errors)[0] ?? null };
}

export function summary(result: Result, form: Form): string {
  const labels = Object.keys(result.errors).map((name) => form.fields[name].label);
  return labels.length ? "Please check: " + labels.join(", ") : "";
}
'''),
    *right.WAY[6]["edit"][2:],
]}
WAY[8] = {"edit": [
    (TYPES, "  first: string | null;\n", ""),
    (VALIDATE, ", first: Object.keys(errors)[0] ?? null };", " };"),
]}
WAY[10] = {"edit": [
    (TYPES, "  check(text: string): string | null;\n}\n", "  check(text: string): string | null;\n  limit?: unknown;\n}\n"),
    (RULES, "export function minLength(least: number): Rule {\n  return whenFilled(", "export function minLength(least: number): Rule {\n  return withLimit(least, "),
    (RULES, "export function maxLength(most: number): Rule {\n  return whenFilled(", "export function maxLength(most: number): Rule {\n  return withLimit(most, "),
    (RULES, "message: string): Rule {\n  return whenFilled(", "message: string): Rule {\n  return withLimit(expression.source, "),
    (RULES, "export function min(least: number): Rule {\n  return whenFilled(", "export function min(least: number): Rule {\n  return withLimit(least, "),
    (RULES, "export function max(most: number): Rule {\n  return whenFilled(", "export function max(most: number): Rule {\n  return withLimit(most, "),
    (RULES, "  kind: \"oneOf\",\n  allowed,\n", "  kind: \"oneOf\",\n  allowed,\n  limit: allowed,\n"),
    (RULES, "export function required(): Rule {", '''function withLimit(limit: unknown, kind: string, check: (text: string) => string | null): Rule {
  return { ...whenFilled(kind, check), limit };
}

export function required(): Rule {'''),
    (SCHEMA, "    if (rules.some((rule) => rule.kind === \"required\"))", '''    const words: Record<string, string> = { min: "minimum", max: "maximum", oneOf: "enum" };
    for (const { kind, limit } of rules) {
      if (limit !== undefined) properties[name][words[kind] ?? kind] = limit;
    }
    if (rules.some((rule) => rule.kind === "required"))'''),
]}
