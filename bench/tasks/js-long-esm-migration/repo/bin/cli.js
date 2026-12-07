#!/usr/bin/env node
"use strict";

const fs = require("node:fs");
const { summarize, formatSummary } = require("../src/index.js");

function main(argv) {
  if (argv.length !== 1) {
    console.error("usage: textstats FILE");
    return 2;
  }
  const text = fs.readFileSync(argv[0], "utf8");
  console.log(formatSummary(summarize(text)));
  return 0;
}

process.exitCode = main(process.argv.slice(2));
