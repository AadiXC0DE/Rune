#!/usr/bin/env node
import { readFileSync } from "node:fs";
import { formatSummary, summarize } from "../src/index.js";

function main(argv) {
  if (argv.length !== 1) {
    console.error("usage: textstats FILE");
    return 2;
  }
  const text = readFileSync(argv[0], "utf8");
  console.log(formatSummary(summarize(text)));
  return 0;
}

process.exitCode = main(process.argv.slice(2));
