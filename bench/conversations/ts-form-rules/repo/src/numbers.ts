const NUMBER = /^[+-]?\d+([.,]\d+)?$/;

/** The number in a text, with a point or a comma, or null when there is none. */
export function parseNumber(text: string): number | null {
  const bare = text.trim();
  return NUMBER.test(bare) ? Number(bare.replace(",", ".")) : null;
}
