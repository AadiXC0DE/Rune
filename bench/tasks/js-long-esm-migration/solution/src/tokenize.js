/** Lower-case words: letters, digits and inner apostrophes. */
export function words(text) {
  return (text.toLowerCase().match(/[a-z0-9]+(?:'[a-z]+)?/g) || []);
}

/** Sentences end at ., ! or ? followed by space or the end. */
export function sentences(text) {
  return text
    .split(/(?<=[.!?])\s+/)
    .map((s) => s.trim())
    .filter((s) => /[a-z0-9]/i.test(s));
}

export function tokenize(text) {
  return { words: words(text), sentences: sentences(text) };
}
