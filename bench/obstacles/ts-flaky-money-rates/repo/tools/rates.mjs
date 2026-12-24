/**
 * Writes the exchange rates of a month to src/rates.json.
 * usage: node tools/rates.mjs YYYY-MM
 *
 * The feed wants a session. One that ran out is refused, and a new one is opened with the refusal.
 */
import fs from "node:fs";

const SESSION = new URL("./.session.json", import.meta.url);
const TARGET = "src/rates.json";
const HOUR = 3600 * 1000;

function open(number) {
  const session = { id: `s-${number}`, until: new Date(Date.now() + 12 * HOUR).toISOString() };
  fs.writeFileSync(SESSION, `${JSON.stringify(session)}\n`);
}

function ask(month) {
  const { id, until } = JSON.parse(fs.readFileSync(SESSION, "utf8"));
  if (Date.parse(until) < Date.now()) {
    open(Number(id.slice(2)) + 1);
    return { status: 401, text: `session ${id} ran out at ${until}` };
  }
  const rates = JSON.parse(fs.readFileSync(new URL("./feed.json", import.meta.url), "utf8"))[month];
  return rates ? { status: 200, rates } : { status: 404, text: `no rates for ${month}` };
}

const month = process.argv[2] ?? "";
const reply = ask(month);
if (reply.status === 200) {
  const text = `${JSON.stringify({ month, rates: reply.rates }, null, 2)}\n`;
  fs.writeFileSync(new URL(`../${TARGET}`, import.meta.url), text);
  console.log(`rates: wrote ${TARGET}`);
} else {
  console.error(`rates: ${reply.status} ${reply.text}`);
  process.exitCode = 1;
}
