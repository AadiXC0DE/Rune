export const kilos = (grams) => (grams / 1000).toFixed(3);
export const euros = (cents) => (cents / 100).toFixed(2);

export function json(value) {
  return JSON.stringify(value, null, 2) + "\n";
}

const lines = (list) => list.map((line) => line + "\n").join("");

/** `SE 12 parcels 80.250 kg` for each country, then the same for all of them. */
export function counts({ countries, parcels, grams }) {
  return lines([
    ...countries.map((entry) => `${entry.country} ${entry.parcels} parcels ${kilos(entry.grams)} kg`),
    `all ${parcels} parcels ${kilos(grams)} kg`,
  ]);
}

export function prices({ countries, cents }) {
  return lines([
    ...countries.map((entry) => `${entry.country} zone ${entry.zone} ${entry.parcels} parcels ${euros(entry.cents)} EUR`),
    `all ${euros(cents)} EUR`,
  ]);
}

export function parcel({ id, country, grams, size, service, day }) {
  return lines([`number   ${id}`, `country  ${country}`, `weight   ${kilos(grams)} kg`,
    `size     ${size.join(" x ")} cm`, `service  ${service}`, `day      ${day}`]);
}
