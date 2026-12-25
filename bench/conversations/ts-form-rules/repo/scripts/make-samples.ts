// Writes data/samples.jsonl. It is run once and then deleted.
import { mkdirSync, writeFileSync } from "node:fs";

let state = 777;
function draw(below: number): number {
  state = (state * 1103515245 + 12345) % 2147483648;
  return Math.floor((state / 2147483648) * below);
}
const pick = <T>(list: T[]): T => list[draw(list.length)];

const FIRST = ["anna", "ben", "chris", "dora", "emil", "fatma", "georg", "hanna", "igor", "jana", "karl", "lena"];
const LAST = ["ahrens", "berg", "costa", "dietz", "ebner", "fuchs", "graf", "huber", "ilic", "jansen", "kaya"];
const HOST = ["example", "post", "firma", "schule", "verein", "mailbox", "uni"];
const END = ["com", "de", "org", "net", "eu"];

const GOOD: ((a: string, b: string, host: string, end: string) => string)[] = [
  (a, b, host, end) => `${a}.${b}@${host}.${end}`,
  (a, b, host, end) => `${a}_${b}${draw(90)}@${host}.${end}`,
  (a, b, host, end) => `${a}+${b}@${host}.${end}`,
  (a, b, host, end) => `${a}-${b}@${host}.${end}`,
  (a, b, host, end) => `${a}@mail.${host}.${end}`,
  (a, b, host, end) => `${a}.${b}@${host}-${b}.${end}`,
  (a, b, host) => `${a}@${host}.${pick(["info", "cafe", "museum", "online"])}`,
  (a, b, host, end) => `${a[0].toUpperCase()}${a.slice(1)}.${b[0].toUpperCase()}${b.slice(1)}@${host}.${end}`,
  (a, b, host, end) => `${a}@${host}.${end} `,
];
const BAD: typeof GOOD = [
  (a, b, host, end) => `${a}.${b}${host}.${end}`,
  (a, b, host) => `${a}@${host}`,
  (a, b, host, end) => `${a} ${b}@${host}.${end}`,
  (a, b, host, end) => `${a}@@${host}.${end}`,
  (a, b, host, end) => `${a}..${b}@${host}.${end}`,
  (a, b, host, end) => `.${a}@${host}.${end}`,
  (a, b, host, end) => `@${host}.${end}`,
  (a, b, host, end) => `${a}@${host}..${end}`,
];
const lines: string[] = [];
for (let i = 0; i < 2400; i++) {
  const valid = draw(3) > 0;
  lines.push(JSON.stringify({ text: pick(valid ? GOOD : BAD)(pick(FIRST), pick(LAST), pick(HOST), pick(END)), valid }));
}
mkdirSync("data", { recursive: true });
writeFileSync("data/samples.jsonl", lines.join("\n") + "\n");
