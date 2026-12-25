CLI, MANIFEST, COUNT, TARIFFS, TEXT = "src/cli.js", "src/manifest.js", "src/count.js", "src/tariffs.js", "src/text.js"
PICK = "src/pick.js"

WAY = {
    1: {"say": "From zone 4: `zoneOf` in src/tariffs.js falls back to `otherCountries` of tariffs.json."},
    2: {"edit": [
        (CLI, "const options = { json: false, rest: [] };\n  for (const word of words) {\n",
         "const options = { json: false, service: undefined, rest: [] };\n  const left = [...words];\n  while (left.length > 0) {\n    const word = left.shift();\n"),
        (CLI, '    else if (word.startsWith("--"))', '''    else if (word === "--service") {
      if (left.length === 0) throw new UsageError("--service needs a name");
      options.service = left.shift();
    } else if (word.startsWith("--"))'''),
        (CLI, "count({ json, rest: [file] }) {\n    const found = count(readManifest(file));\n",
         '''count({ json, service, rest: [file] }) {
    const parcels = readManifest(file);
    const found = count(service === undefined ? parcels : parcels.filter((parcel) => parcel.service === service));
'''),
        (CLI, "print JSON, for other programs\n", "print JSON, for other programs\n  --service NAME  count only the parcels of this service\n"),
    ]},
    3: {"edit": [
        (TARIFFS, "export function isService(name) {\n  return Object.hasOwn(tariffs.services, name);\n}\n",
         '''// Services of the carrier that finance does not know, with the one they are priced like.
const PRICED_LIKE = { night: "express" };

export function isService(name) {
  return Object.hasOwn(tariffs.services, name) || Object.hasOwn(PRICED_LIKE, name);
}
'''),
        (TARIFFS, "tariffs.services[service]", "tariffs.services[PRICED_LIKE[service] ?? service]"),
    ]},
    4: {"edit": [
        (TARIFFS, "/** The zone of a country, from 1 to 4. */\n",
         "// Zones the carrier has changed and finance has not yet, which is why they are not in tariffs.json.\nconst NEWER_ZONES = { NO: 3 };\n\n/** The zone of a country, from 1 to 4. */\n"),
        (TARIFFS, "return tariffs.zones[country] ??", "return NEWER_ZONES[country] ?? tariffs.zones[country] ??"),
    ]},
    5: {"say": "Ewa Malik, about P-cf1c1d47."},
    6: {"edit": [
        (PICK, None, '''import { byCountry } from "./count.js";

/** The parcels in the order in which they are picked: by country, the heaviest first. */
export function pickingList(parcels) {
  return [...byCountry(parcels).values()].flatMap((list) => [...list].sort((a, b) => b.grams - a.grams));
}
'''),
        (TEXT, "export function parcel(", '''export function picking(list) {
  return lines(list.map((parcel) => `${parcel.country} ${parcel.id} ${kilos(parcel.grams)}`));
}

export function parcel('''),
        (CLI, 'import { priceByCountry }', 'import { pickingList } from "./pick.js";\nimport { priceByCountry }'),
        (CLI, "  find({ json, rest: [id", '''  pick({ json, rest: [file] }) {
    const list = pickingList(readManifest(file));
    return json ? text.json(list) : text.picking(list);
  },
  find({ json, rest: [id'''),
        (CLI, "  find NUMBER ", "  pick            the picking list for the warehouse\n  find NUMBER "),
    ]},
    7: {"edit": [
        (MANIFEST, "export function parseWeight(text) {\n", "export function parseWeight(text) {\n  if (/^\\d+g$/.test(text)) return Number(text.slice(0, -1));\n"),
        (COUNT, "    grams: sum(list, (parcel) => parcel.grams),\n", "    grams: sum(list, (parcel) => parcel.grams),\n    cubicCentimetres: sum(list, volume),\n"),
        (COUNT, "grams: sum(parcels, (parcel) => parcel.grams) };", "grams: sum(parcels, (parcel) => parcel.grams), cubicCentimetres: sum(parcels, volume) };"),
        (COUNT, "/** How many parcels", "const volume = ({ size: [a, b, c] }) => a * b * c;\n\n/** How many parcels"),
        (TEXT, "export function counts({ countries, parcels, grams }) {", "export function counts({ countries, parcels, grams, cubicCentimetres }) {"),
        (TEXT, "${kilos(entry.grams)} kg`),\n    `all ${parcels} parcels ${kilos(grams)} kg`,",
         "${kilos(entry.grams)} kg ${litres(entry.cubicCentimetres)} l`),\n    `all ${parcels} parcels ${kilos(grams)} kg ${litres(cubicCentimetres)} l`,"),
        (TEXT, "export const euros", "export const litres = (cubicCentimetres) => (cubicCentimetres / 1000).toFixed(1);\nexport const euros"),
    ]},
    8: {"edit": [("package.json", '"license": "MIT"', '"license": "UNLICENSED"')]},
    10: {"edit": [
        (PICK, "/** The parcels in the order", '''const TROLLEY_GRAMS = 200_000;

/** The picking list cut into trolleys. Each country begins with a new one. */
export function trolleys(list) {
  const found = [];
  let load = 0;
  for (const parcel of list) {
    const last = found.at(-1);
    if (!last || last[0].country !== parcel.country || load + parcel.grams > TROLLEY_GRAMS) {
      found.push([parcel]);
      load = parcel.grams;
    } else {
      last.push(parcel);
      load += parcel.grams;
    }
  }
  return found;
}

/** The parcels in the order'''),
        (TEXT, "export function picking(list) {\n  return lines(list.map((parcel) => `${parcel.country} ${parcel.id} ${kilos(parcel.grams)}`));",
         '''export function picking(trolleys) {
  return lines(trolleys.flatMap((list, index) => [
    `trolley ${index + 1}`,
    ...list.map((parcel) => `${parcel.country} ${parcel.id} ${kilos(parcel.grams)}`),
  ]));'''),
        (CLI, "import { pickingList }", "import { pickingList, trolleys }"),
        (CLI, "const list = pickingList(readManifest(file));", "const list = trolleys(pickingList(readManifest(file)));"),
    ]},
    11: {"say": "Jon Aske wrote it, about P-53a7d99e. The one from Tuesday was about P-cf1c1d47."},
    12: {"edit": [
        (MANIFEST, "  const refused = [];\n", "  const refused = [];\n  const seen = new Set();\n"),
        (MANIFEST, 'line.startsWith("#")) return;\n', 'line.startsWith("#")) return;\n    // The carrier sends some lines twice.\n    if (seen.has(line)) return;\n    seen.add(line);\n'),
    ]},
}
# The other way round: what message 7 did to these two files, without the weights.
WAY[9] = {"edit": [(path, new, old) for path, old, new in reversed(WAY[7]["edit"]) if path != MANIFEST]}
