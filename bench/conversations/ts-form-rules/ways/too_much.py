"""Takes back the summary together with the first field."""

import right
from right import DOCS, INDEX, VALIDATE

WAY = dict(right.WAY)
WAY[8] = {"edit": right.WAY[8]["edit"] + [
    (VALIDATE, '''

/** One sentence for the top of the page, empty when everything is fine. */
export function summary(result: Result): string {
  return result.ok ? "" : `Please check: ${result.labels.join(", ")}`;
}
''', "\n"),
    (INDEX, "export { summary, validate }", "export { validate }"),
    (DOCS, "- `summary(result)`: one sentence that names the fields to look at again, for the top of the page\n", ""),
]}
WAY[9] = {"edit": [
    right.WAY[9]["edit"][0],
    (INDEX, "export { validate }", 'export { toJsonSchema } from "./schema.ts";\nexport { validate }'),
    right.WAY[9]["edit"][2],
]}
FAILS = [8]
