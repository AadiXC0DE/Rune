import { readFileSync } from "node:fs";
import { parseManifest } from "./manifest.js";
import { count, find } from "./count.js";
import { priceByCountry } from "./price.js";
import * as text from "./text.js";

const USAGE = `usage: parcels COMMAND [options] [FILE]

commands:
  count           parcels and weight by country
  price           what the parcels cost, by country
  find NUMBER     everything about one parcel

options:
  --json          print JSON, for other programs
`;

class UsageError extends Error {}

/** Splits the words of the command line into options and the rest. */
export function parseArgs(words) {
  const options = { json: false, rest: [] };
  for (const word of words) {
    if (word === "--json") options.json = true;
    else if (word.startsWith("--")) throw new UsageError(`there is no option ${word}`);
    else options.rest.push(word);
  }
  return options;
}

function readManifest(file) {
  const source = readFileSync(file === undefined || file === "-" ? 0 : file, "utf8");
  const { parcels, refused } = parseManifest(source);
  for (const { line, reason } of refused) console.error(`parcels: line ${line} refused: ${reason}`);
  return parcels;
}

const COMMANDS = {
  count({ json, rest: [file] }) {
    const found = count(readManifest(file));
    return json ? text.json(found) : text.counts(found);
  },
  price({ json, rest: [file] }) {
    const found = priceByCountry(readManifest(file));
    return json ? text.json(found) : text.prices(found);
  },
  find({ json, rest: [id, file] }) {
    if (!id) throw new UsageError("find needs the number of a parcel");
    const parcel = find(readManifest(file), id);
    if (!parcel) throw new Error(`there is no parcel ${id}`);
    return json ? text.json(parcel) : text.parcel(parcel);
  },
};

export function main(words) {
  try {
    const [name, ...others] = words;
    if (name === undefined || name === "--help" || name === "help") {
      process.stdout.write(USAGE);
      return name === undefined ? 2 : 0;
    }
    if (!Object.hasOwn(COMMANDS, name)) throw new UsageError(`there is no command ${name}`);
    process.stdout.write(COMMANDS[name](parseArgs(others)));
    return 0;
  } catch (error) {
    console.error(`parcels: ${error.message}`);
    return error instanceof UsageError ? 2 : 1;
  }
}
