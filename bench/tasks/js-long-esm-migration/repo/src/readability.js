"use strict";

const { tokenize } = require("./tokenize.js");

/** A rough syllable count: groups of vowels, a silent final e dropped, at least one. */
function syllables(word) {
  const w = word.toLowerCase().replace(/[^a-z]/g, "");
  if (!w) return 0;
  const groups = w.replace(/e$/, "").match(/[aeiouy]+/g);
  return Math.max(groups ? groups.length : 0, 1);
}

/** Flesch reading ease, rounded to one decimal. */
function fleschScore(text) {
  const { words, sentences } = tokenize(text);
  if (words.length === 0 || sentences.length === 0) return 0;
  const syl = words.reduce((n, w) => n + syllables(w), 0);
  const score = 206.835 - 1.015 * (words.length / sentences.length) - 84.6 * (syl / words.length);
  return Math.round(score * 10) / 10;
}

module.exports = { syllables, fleschScore };
