import { readFileSync } from "node:fs";

const LIST = new Set(
  readFileSync(new URL("./stopwords.txt", import.meta.url), "utf8").split("\n").map((w) => w.trim()).filter(Boolean),
);

export function isStopword(word) {
  return LIST.has(word.toLowerCase());
}

export function stopwordCount() {
  return LIST.size;
}
