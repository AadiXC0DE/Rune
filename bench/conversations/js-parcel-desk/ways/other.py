"""The same things done in another way."""

import right
from right import CLI, COUNT, MANIFEST, PICK, TARIFFS, TEXT

WAY = dict(right.WAY)
WAY[1] = {"say": "Such a country is in zone 4."}
WAY[3] = {"edit": [
    (TARIFFS, 'import.meta.url), "utf8"));\n', 'import.meta.url), "utf8"));\ntariffs.services.night = tariffs.services.express;\n'),
]}
WAY[4] = {"edit": [
    (TARIFFS, "tariffs.services.night = tariffs.services.express;\n", "tariffs.services.night = tariffs.services.express;\ntariffs.zones.NO = 3;\n"),
]}
WAY[7] = {"edit": [
    (MANIFEST, "  const found = /^(\\d{1,3})\\.(\\d{3})$/.exec(text);\n",
     '  const grams = /^(\\d+)\\s*g$/.exec(text);\n  if (grams) text = (grams[1] / 1000).toFixed(3);\n  const found = /^(\\d{1,3})\\.(\\d{3})$/.exec(text);\n'),
    (COUNT, "    country,\n    parcels: list.length,\n", "    country,\n    litres: sum(list, (p) => p.size[0] * p.size[1] * p.size[2]) / 1000,\n    parcels: list.length,\n"),
    (TEXT, "${kilos(entry.grams)} kg`),\n    `all ${parcels} parcels ${kilos(grams)} kg`,",
     "${kilos(entry.grams)} kg ${entry.litres.toFixed(1)} l`),\n    `all ${parcels} parcels ${kilos(grams)} kg ${countries.reduce((a, b) => a + b.litres, 0).toFixed(1)} l`,"),
]}
WAY[9] = {"edit": [(path, new, old) for path, old, new in WAY[7]["edit"] if path == TEXT]}
WAY[10] = {"edit": [
    (CLI, "return json ? text.json(list) : text.picking(list);", '''if (json) return text.json(list);
    let out = "";
    let [number, load, country] = [0, 0, ""];
    for (const parcel of list) {
      load += parcel.grams;
      if (parcel.country !== country || load > 200000) {
        out += `trolley ${++number}\\n`;
        [load, country] = [parcel.grams, parcel.country];
      }
      out += text.picking([parcel]);
    }
    return out;'''),
]}
WAY[12] = {"edit": [
    (CLI, "  return parcels;\n", "  return [...new Map(parcels.map((parcel) => [JSON.stringify(parcel), parcel])).values()];\n"),
]}
