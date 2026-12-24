const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const path = require("node:path");

test("the limits of the plans are the ones the service gives", () => {
  const plans = JSON.parse(fs.readFileSync(path.join(__dirname, "..", "src", "plans.json"), "utf8"));
  assert.deepStrictEqual(plans, {
    free: { capacity: 5, refillPerSecond: 0.5 },
    team: { capacity: 60, refillPerSecond: 10 },
    scale: { capacity: 400, refillPerSecond: 150 },
  });
});
