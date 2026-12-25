import { byCountry } from "./count.js";
import { rates, zoneOf } from "./tariffs.js";

const FREE_GRAMS = 2000;

/** What one parcel costs, in cents. */
export function priceOf(parcel) {
  const { base, perKilo } = rates(parcel.service, zoneOf(parcel.country));
  const above = Math.max(0, parcel.grams - FREE_GRAMS);
  return base + Math.ceil(above / 1000) * perKilo;
}

/** What the parcels of each country cost, and all of them. */
export function priceByCountry(parcels) {
  const countries = [...byCountry(parcels)].map(([country, list]) => ({
    country,
    zone: zoneOf(country),
    parcels: list.length,
    cents: list.reduce((total, parcel) => total + priceOf(parcel), 0),
  }));
  return { countries, cents: countries.reduce((total, entry) => total + entry.cents, 0) };
}
