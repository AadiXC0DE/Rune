// Reviews the pending changes in a repository and prints the comments as JSON.
//
//   node examples/node/review-bot.mjs [repository]
//
// The model reports each finding through the postComment tool, which this
// program runs. Rune is found through RUNE_BIN or PATH and uses the provider
// configured with `rune connect`.

import { execFileSync } from "node:child_process";
import { resolve } from "node:path";

import { createRune, tool } from "../../bindings/node/index.js";

const repository = resolve(process.argv[2] ?? ".");
const diff = execFileSync("git", ["diff", "HEAD"], { cwd: repository, encoding: "utf8" });
if (diff.trim() === "") {
  console.log("[]");
  process.exit(0);
}
const comments = [];

const postComment = tool({
  name: "postComment",
  description: "Leave a review comment on one line of a changed file.",
  parameters: {
    type: "object",
    properties: {
      file: { type: "string", description: "Path relative to the repository root." },
      line: { type: "integer", description: "Line number in the changed file." },
      body: { type: "string", description: "What is wrong and how to fix it." },
    },
    required: ["file", "line", "body"],
  },
  readOnly: true,
  execute: ({ file, line, body }) => {
    comments.push({ file, line, body });
    return "comment recorded";
  },
});

const rune = await createRune({ cwd: repository });
try {
  const session = await rune.session({ cwd: repository, tools: [postComment] });
  const result = await session.prompt(
    "Review the pending changes below. Call postComment once for each defect, " +
      "risky behavior or missing test you find. Do not change any file.\n\n" +
      diff,
  );
  if (result.stopReason !== "end_turn") process.exitCode = 1;
} finally {
  await rune.close();
}
console.log(JSON.stringify(comments, null, 2));
