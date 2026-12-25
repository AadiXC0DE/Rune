import assert from "node:assert/strict";
import { test } from "node:test";
import { priceByCountry, priceOf } from "../src/price.js";

const parcel = (country, grams, service = "std") => ({ id: "P-00000000", country, grams, size: [1, 1, 1], service });

test("the first two kilos are in the base price", () => {
  assert.equal(priceOf(parcel("DE", 2000)), 490);
  assert.equal(priceOf(parcel("DE", 2001)), 530);
  assert.equal(priceOf(parcel("CH", 4200, "express")), 2590 + 3 * 240);
});

test("prices are added up by country", () => {
  const found = priceByCountry([parcel("SE", 1000), parcel("AT", 1000), parcel("SE", 3000)]);
  assert.deepEqual(found, {
    countries: [
      { country: "AT", zone: 2, parcels: 1, cents: 890 },
      { country: "SE", zone: 3, parcels: 2, cents: 2710 },
    ],
    cents: 3600,
  });
});
