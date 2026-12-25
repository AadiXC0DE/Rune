import { readFileSync } from "node:fs";

const tariffs = JSON.parse(readFileSync(new URL("../tariffs.json", import.meta.url), "utf8"));

export function isService(name) {
  return Object.hasOwn(tariffs.services, name);
}

/** The zone of a country, from 1 to 4. */
export function zoneOf(country) {
  return tariffs.zones[country] ?? tariffs.otherCountries;
}

/** The base price and the price of a kilo, in cents, for a service in a zone. */
export function rates(service, zone) {
  const { base, perKilo } = tariffs.services[service];
  return { base: base[zone - 1], perKilo: perKilo[zone - 1] };
}
