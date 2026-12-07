"use strict";

/** Lower-case words: letters, digits and inner apostrophes. */
function words(text) {
  return (text.toLowerCase().match(/[a-z0-9]+(?:'[a-z]+)?/g) || []);
}

/** Sentences end at ., ! or ? followed by space or the end. */
function sentences(text) {
  return text
    .split(/(?<=[.!?])\s+/)
    .map((s) => s.trim())
    .filter((s) => /[a-z0-9]/i.test(s));
}

function tokenize(text) {
  return { words: words(text), sentences: sentences(text) };
}

module.exports = { words, sentences, tokenize };
