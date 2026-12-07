"use strict";

const fs = require("node:fs");
const path = require("node:path");

const LIST = new Set(
  fs.readFileSync(path.join(__dirname, "stopwords.txt"), "utf8").split("\n").map((w) => w.trim()).filter(Boolean),
);

function isStopword(word) {
  return LIST.has(word.toLowerCase());
}

function stopwordCount() {
  return LIST.size;
}

module.exports = { isStopword, stopwordCount };
