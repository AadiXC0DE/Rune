// Assembles the deployed site in site/build: every file under site/, and the
// browser package's modules the demo imports, at /packaging/wasm/.
//
// The demo imports `../../packaging/wasm/harness.js`. Served from the
// repository root with the page at /site/, that is /packaging/wasm/harness.js;
// deployed with the page at the root, the path stops at the root and is the
// same /packaging/wasm/harness.js. One copy of the module code serves the
// package, the page in a checkout, and the deployed page.
//
//   node site/build.mjs [output directory]

import { cp, mkdir, readdir, rm } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';
import { dirname, join, resolve } from 'node:path';

const SITE = dirname(fileURLToPath(import.meta.url));
const PACKAGE = resolve(SITE, '..', 'packaging', 'wasm');

/** The package's modules the page loads. */
export const PACKAGE_MODULES = ['harness.js', 'wasi.js'];
/** What else it reads: the version it shows. */
const PACKAGE_FILES = [...PACKAGE_MODULES, 'package.json'];

export async function assemble(out = join(SITE, 'build')) {
  out = resolve(out);
  await rm(out, { recursive: true, force: true });
  await mkdir(out, { recursive: true });
  for (const entry of await readdir(SITE)) {
    if (join(SITE, entry) === out || entry === 'build') continue;
    await cp(join(SITE, entry), join(out, entry), { recursive: true });
  }
  const modules = join(out, 'packaging', 'wasm');
  await mkdir(modules, { recursive: true });
  for (const name of PACKAGE_FILES) await cp(join(PACKAGE, name), join(modules, name));
  return out;
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const out = await assemble(process.argv[2]);
  console.log(`assembled the site in ${out}`);
}
