// Compares the e-mail rule with addresses people typed in: node scripts/samples.ts FILE
import { readFileSync } from "node:fs";
import { email } from "../src/index.ts";

const rule = email();
let wrong = 0;
const lines = readFileSync(process.argv[2], "utf8").trimEnd().split("\n");
lines.forEach((line, index) => {
  const { text, valid } = JSON.parse(line);
  const accepted = rule.check(text) === null;
  if (accepted === valid) return;
  wrong += 1;
  console.log(`sample ${index + 1}: ${JSON.stringify(text)} should be ${valid ? "accepted" : "refused"} and is not`);
});
console.log(`${lines.length} samples, ${wrong} wrong`);
process.exitCode = wrong ? 1 : 0;
