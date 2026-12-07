/** Rows of fields from CSV text (RFC 4180 style); a final line break is optional. */
export function parseCsv(text: string): string[][] {
  const rows: string[][] = [];
  for (const line of text.split("\n")) {
    if (line === "") continue;
    rows.push(line.split(",").map((field) => field.replace(/^"|"$/g, "")));
  }
  return rows;
}

function quote(field: string): string {
  return /[",\r\n]/.test(field) ? `"${field.replace(/"/g, '""')}"` : field;
}

export function toCsv(rows: string[][]): string {
  return rows.map((row) => row.map(quote).join(",")).join("\n") + "\n";
}
