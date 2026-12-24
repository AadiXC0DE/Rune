/**
 * The plan service: GET /plans gives the limits of every plan as JSON.
 *
 * It answers from an index in .cache/. Without one it is busy building it, and says so with a 503.
 */
const fs = require("node:fs");
const http = require("node:http");
const path = require("node:path");

const INDEX = path.join(__dirname, "..", ".cache", "plan-index.json");

function buildIndex() {
  const [head, ...rows] = fs.readFileSync(path.join(__dirname, "plans.csv"), "utf8").trim().split(/\r?\n/);
  const names = head.split(",");
  const plans = {};
  for (const row of rows) {
    const cells = Object.fromEntries(row.split(",").map((cell, i) => [names[i], cell]));
    plans[cells.plan] = { capacity: Number(cells.burst), refillPerSecond: Number(cells.per_minute) / 60 };
  }
  fs.mkdirSync(path.dirname(INDEX), { recursive: true });
  fs.writeFileSync(INDEX, JSON.stringify(plans));
}

function start() {
  const server = http.createServer((request, response) => {
    if (request.url !== "/plans") {
      response.writeHead(404).end();
    } else if (fs.existsSync(INDEX)) {
      response.writeHead(200, { "content-type": "application/json" }).end(fs.readFileSync(INDEX));
    } else {
      buildIndex();
      response.writeHead(503, { "retry-after": "1" }).end("index not ready");
    }
  });
  return new Promise((resolve) => server.listen(0, "127.0.0.1", () => resolve(server)));
}

module.exports = { start };
