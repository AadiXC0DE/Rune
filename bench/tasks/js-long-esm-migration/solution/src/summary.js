import { tokenize } from "./tokenize.js";
import { topWords } from "./frequency.js";
import { commonNgrams } from "./ngrams.js";
import { fleschScore } from "./readability.js";

export function summarize(text) {
  const { words, sentences } = tokenize(text);
  return {
    words: words.length,
    sentences: sentences.length,
    top: topWords(text, 3).map((t) => t.word),
    phrases: commonNgrams(text),
    flesch: fleschScore(text),
  };
}

export function formatSummary(s) {
  return [
    `words: ${s.words}`,
    `sentences: ${s.sentences}`,
    `top words: ${s.top.join(", ") || "-"}`,
    `phrases: ${s.phrases.join(", ") || "-"}`,
    `reading ease: ${s.flesch}`,
  ].join("\n");
}
