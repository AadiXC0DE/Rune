# parcels

Counts and prices the parcels of a carrier's manifest.

```sh
node bin/parcels.js count monday.txt           # parcels and weight by country
node bin/parcels.js price monday.txt           # what they cost by country
node bin/parcels.js price --json monday.txt    # the same for other programs
node bin/parcels.js find P-7f3a91c2 monday.txt # everything about one parcel
```

Without a file, or with `-`, the manifest is read from standard input.

## A manifest

One parcel a line, with `|` in between:

    P-7f3a91c2|SE|02.450|40x30x20|std|2026-04-06|9f8e7d6c5b4a32

That is the number, the country it goes to, the weight in kilos, the size in centimetres, the
service, the day and a checksum of the carrier that we do not look at. Empty lines and lines that
begin with `#` are skipped. A line that cannot be read is refused and named on standard error.

## Prices

`tariffs.json` has a zone for every country, and for every zone and service a base price for the
first two kilos and a price for each started kilo above them. All amounts are cents.

## Tests

```sh
node --test
```
