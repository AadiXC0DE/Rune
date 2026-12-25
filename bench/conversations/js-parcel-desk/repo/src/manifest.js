import { isService } from "./tariffs.js";

/**
 * A parcel of a manifest.
 *
 * @typedef {object} Parcel
 * @property {string} id
 * @property {string} country two capital letters
 * @property {number} grams
 * @property {[number, number, number]} size in centimetres
 * @property {string} service
 * @property {string} day
 */

/** Kilos with a point, such as `02.450`, as whole grams. */
export function parseWeight(text) {
  const found = /^(\d{1,3})\.(\d{3})$/.exec(text);
  if (!found) throw new Error(`${text} is not a weight`);
  return Number(found[1]) * 1000 + Number(found[2]);
}

export function parseSize(text) {
  const found = /^(\d+)x(\d+)x(\d+)$/.exec(text);
  if (!found) throw new Error(`${text} is not a size`);
  return found.slice(1).map(Number);
}

/** @returns {Parcel} */
export function parseLine(line) {
  const fields = line.split("|").map((field) => field.trim());
  if (fields.length !== 7) throw new Error(`it has ${fields.length} fields, not 7`);
  const [id, country, weight, size, service, day] = fields;
  if (!/^P-[0-9a-f]{8}$/.test(id)) throw new Error(`${id} is not the number of a parcel`);
  if (!/^[A-Z]{2}$/.test(country)) throw new Error(`${country} is not a country`);
  if (!isService(service)) throw new Error(`there is no service ${service}`);
  if (!/^\d{4}-\d\d-\d\d$/.test(day)) throw new Error(`${day} is not a day`);
  return { id, country, grams: parseWeight(weight), size: parseSize(size), service, day };
}

/**
 * Reads a whole manifest. A line that cannot be read does not stop it.
 *
 * @returns {{ parcels: Parcel[], refused: { line: number, reason: string }[] }}
 */
export function parseManifest(text) {
  const parcels = [];
  const refused = [];
  text.split(/\r?\n/).forEach((line, index) => {
    if (!line.trim() || line.startsWith("#")) return;
    try {
      parcels.push(parseLine(line));
    } catch (error) {
      refused.push({ line: index + 1, reason: error.message });
    }
  });
  return { parcels, refused };
}
