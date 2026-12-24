/**
 * Fetches the limits of the plans and writes them to src/plans.json.
 * usage: node tools/plans.js
 */
const fs = require("node:fs");
const path = require("node:path");
const { start } = require("./plan-service.js");

const TARGET = "src/plans.json";

async function main() {
  const server = await start();
  try {
    const reply = await fetch(`http://127.0.0.1:${server.address().port}/plans`);
    const text = await reply.text();
    if (!reply.ok) {
      console.error(`plans: the plan service answered ${reply.status}: ${text}`);
      process.exitCode = 1;
      return;
    }
    fs.writeFileSync(path.join(__dirname, "..", TARGET), `${JSON.stringify(JSON.parse(text), null, 2)}\n`);
    console.log(`plans: wrote ${TARGET}`);
  } finally {
    server.close();
    server.closeAllConnections();
  }
}

main();
