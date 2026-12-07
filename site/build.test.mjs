// The demo's module graph must load both where a checkout serves it and where
// the deployment serves it, since the shared modules live in packaging/wasm.

import assert from 'node:assert/strict';
import { access, mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import { assemble, PACKAGE_MODULES } from './build.mjs';

const REPOSITORY = fileURLToPath(new URL('..', import.meta.url));
const ORIGIN = 'https://site.invalid';

// Follows every relative static and dynamic import from `entry`, a URL path,
// resolving it as a browser would against the origin, and returns the paths
// the page fetches. `serve` maps a URL path to a file.
async function graph(entry, serve) {
  const seen = new Set();
  const pending = [entry];
  while (pending.length) {
    const path = pending.pop();
    if (seen.has(path)) continue;
    seen.add(path);
    const file = serve(path);
    await access(file).catch(() => assert.fail(`${path} is not served (looked for ${file})`));
    const source = await readFile(file, 'utf8');
    const specifiers = [...source.matchAll(/(?:\bfrom\s*|\bimport\s*\(\s*)['"](\.{1,2}\/[^'"]+)['"]/g)]
      .map((match) => match[1]);
    for (const specifier of specifiers) pending.push(new URL(specifier, ORIGIN + path).pathname);
  }
  return seen;
}

test('the assembled site serves the demo and every module it imports', async () => {
  const out = await mkdtemp(join(tmpdir(), 'rune-site-'));
  try {
    await assemble(out);
    const loaded = await graph('/demo/demo.js', (path) => join(out, path));
    for (const name of PACKAGE_MODULES) assert.ok(loaded.has(`/packaging/wasm/${name}`), name);
    for (const file of ['index.html', 'demo/rune.wasm', 'fonts', 'docs/index.html']) {
      await access(join(out, file));
    }
  } finally {
    await rm(out, { recursive: true, force: true });
  }
});

test('a checkout served from the repository root loads the same graph', async () => {
  const loaded = await graph('/site/demo/demo.js', (path) => join(REPOSITORY, path));
  for (const name of PACKAGE_MODULES) assert.ok(loaded.has(`/packaging/wasm/${name}`), name);
});
