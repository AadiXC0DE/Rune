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
    for (const file of ['index.html', 'demo/rune.wasm', 'fonts', 'docs/index.html', 'packaging/wasm/package.json', 'page.js', 'dots.js', 'favicon.svg', '404.html']) {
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

// A browser defines `window`, `document`, `location` and `top` on the global
// object as non-configurable, and a classic script that declares one of those
// names with let, const or class at its top level is rejected before it runs.
// Each inline script of the page must survive the same check here.
test('no inline script of the page declares a name the browser reserves', async () => {
  const { createContext, Script } = await import('node:vm');
  const page = await readFile(join(REPOSITORY, 'site/index.html'), 'utf8');
  const scripts = [...page.matchAll(/<script(?![^>]*\b(?:type|src)=)[^>]*>([\s\S]*?)<\/script>/g)]
    .map((match) => match[1]);
  assert.ok(scripts.length > 0, 'the page has inline scripts');
  for (const source of scripts) {
    const context = createContext({});
    // Defined from inside the context, so they land on its real global object.
    new Script(`for (const name of ['window', 'document', 'location', 'top']) {
      Object.defineProperty(globalThis, name, { value: {}, configurable: false });
    }`).runInContext(context);
    try {
      new Script(source).runInContext(context);
    } catch (error) {
      // Only the declaration check fails as a SyntaxError; anything else is the
      // stub standing in for the DOM.
      assert.notEqual(error?.name, 'SyntaxError', `${error}\n${source.slice(0, 120)}`);
    }
  }
});

// Search engines read the questions from the structured data, people from the
// page. The two must say the same, and all of it must be valid JSON.
test('the structured data repeats the questions of the page', async () => {
  const page = await readFile(join(REPOSITORY, 'site/index.html'), 'utf8');
  const plain = (text) => text.replace(/<[^>]+>/g, '').replace(/&amp;/g, '&').replace(/&lt;/g, '<').replace(/&gt;/g, '>').trim();
  const shown = [...page.matchAll(/<summary><h3>([\s\S]*?)<\/h3><\/summary>\s*<p>([\s\S]*?)<\/p>/g)]
    .map(([, question, answer]) => [plain(question), plain(answer)]);
  const data = JSON.parse(page.match(/<script type="application\/ld\+json">([\s\S]*?)<\/script>/)[1]);
  const said = data['@graph'].find((node) => node['@type'] === 'FAQPage').mainEntity
    .map((entry) => [entry.name, entry.acceptedAnswer.text]);
  assert.ok(shown.length > 4);
  assert.deepEqual(said, shown);
});

test('every link of the page to itself has a target', async () => {
  const page = await readFile(join(REPOSITORY, 'site/index.html'), 'utf8');
  const llms = await readFile(join(REPOSITORY, 'site/llms.txt'), 'utf8');
  const anchors = [...page.matchAll(/href="#([\w-]+)"/g), ...llms.matchAll(/heyaadi\.com\/#([\w-]+)/g)].map((match) => match[1]);
  assert.ok(anchors.length > 4);
  for (const anchor of anchors) assert.ok(page.includes(`id="${anchor}"`), anchor);
});
