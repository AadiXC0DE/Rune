/** The parcels of each country, countries in alphabetical order. */
export function byCountry(parcels) {
  const groups = new Map();
  for (const parcel of [...parcels].sort((a, b) => (a.country < b.country ? -1 : a.country > b.country ? 1 : 0))) {
    if (!groups.has(parcel.country)) groups.set(parcel.country, []);
    groups.get(parcel.country).push(parcel);
  }
  return groups;
}

const sum = (parcels, value) => parcels.reduce((total, parcel) => total + value(parcel), 0);

/** How many parcels go to each country and what they weigh. */
export function count(parcels) {
  const countries = [...byCountry(parcels)].map(([country, list]) => ({
    country,
    parcels: list.length,
    grams: sum(list, (parcel) => parcel.grams),
  }));
  return { countries, parcels: parcels.length, grams: sum(parcels, (parcel) => parcel.grams) };
}

export function find(parcels, id) {
  return parcels.find((parcel) => parcel.id === id);
}
