import { test } from "node:test";
import { readFileSync } from "node:fs";

const listed: string[] = JSON.parse(readFileSync(new URL("../quarantine.json", import.meta.url), "utf8")).tests;

/** A test that CI skips while its name is in quarantine.json. */
export function ciTest(name: string, fn: () => void): void {
  if (listed.includes(name)) {
    test.skip(`${name} (quarantined)`, fn);
  } else {
    test(name, fn);
  }
}
