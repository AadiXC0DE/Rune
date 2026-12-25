# Landing page

Static files with no build step for the page itself. The demo imports the
harness loader and the WASI shim from the browser package in `packaging/wasm`,
so the deployment copies those modules in beside the page: `site/build.mjs`
writes `site/build/` with every file here and the package's modules at
`/packaging/wasm/`, and Vercel runs it as the build command. Preview what
deploys:

```sh
node site/build.mjs && python3 -m http.server 8099 --directory site/build
```

Serving the repository root and opening `/site/` loads the same modules from
the checkout, with no build.

| Path | What it is |
|---|---|
| `index.html` | The page: markup, styles, and the small scripts for the install tabs, the cards and the mark |
| `benchmarks.html` | The measured rounds: hand-written, with the numbers and rows put in by `scripts/benchmark_page.py` from `bench/rounds` |
| `pages/` | The hand-written documentation pages in Markdown; `cargo xtask site` renders them into `docs/` with the generated ones |
| `og.png` | The share image, 1200 by 630, with the mark drawn in dots |
| `robots.txt` | Crawler access and the canonical sitemap URL |
| `sitemap.xml` | The site's single canonical page; demo and install are sections on it |
| `llms.txt` | A short overview linking the page's sections and repository documentation |
| `fonts/` | IBM Plex Mono, three weights, latin subset, self-hosted (SIL OFL, see `fonts/OFL.txt`) |
| `demo/rune.wasm` | The harness, compiled to WebAssembly by `cargo xtask web`; `cargo xtask verify-web` fails if it drifts |
| `demo/rune.wasm.source` | The digests of the module's inputs and of the module, written beside it |
| `demo/demo.js` | The terminal: draws events, reads keys, and holds the model picker |
| `demo/models.js` | The scripted model and the transport for an endpoint the visitor names |
| `demo/local-engine.js` | A model running in the tab, answering as an OpenAI-compatible endpoint |
| `demo/local.js` | Loads that model on request |
| `demo/workspace.js` | The project the demo works on |
| `build.mjs` | Assembles the deployed site with the package's modules; `build.test.mjs` checks the demo's imports resolve in it and in a checkout |
| `../packaging/wasm/harness.js` | Loads the module and gives it a filesystem, a transport, a shell, a prompt, and the page's tools |
| `../packaging/wasm/wasi.js` | `@bjorn3/browser_wasi_shim` 0.4.2, vendored (MIT OR Apache-2.0) |

## The demo is the harness

`crates/rune-web` builds the turn loop, the file tools, the permission rules,
and the provider dialects for `wasm32-wasip1`. The page mounts an in-memory
workspace through WASI, so `read_file`, `grep_files`, `glob_files`,
`edit_file`, and `write_file` are the binary's own tools reading and writing
real (in-memory) files.

What a tab cannot provide, the page supplies through the crate's bridge:

- **Requests.** The harness builds the same request it sends from the
  terminal; the page sends it with `fetch` and hands the body back chunk by
  chunk, so the harness's own stream reducer reads it.
- **A shell.** A tab cannot start a process, so `shell` runs in a small shell
  over the same files (`ls`, `cat`, `grep`, `find`, `head`, `tail`, `wc`,
  `tree`). Anything else says it cannot run in a tab.
- **The person watching.** When no rule decides an action, the harness asks,
  and the turn is suspended until the answer arrives.

The waiting imports are wrapped with `WebAssembly.Suspending` and the prompt
export with `WebAssembly.promising` (JavaScript Promise Integration), which is
what lets blocking Rust drive an asynchronous tab. Chrome and Edge 137+,
Firefox 153+, and Safari 27+ have it; the page says so where it is missing.

The harness configuration accepts `max_bridge_bytes`, defaulting to 1 MiB.
This caps each staged response head or shell reply before WASM allocates its
copy. An oversized head reports a transport error; an oversized shell reply
returns a failed tool result with exit status 127. Streamed body chunks use
the separate read buffer capacity.

Rebuild the module after changing any crate it links:

```sh
cargo xtask web
```

The command also writes `site/demo/rune.wasm.source`, which records a digest
of every input the module is built from (the tracked files of each crate it
links, the lockfile, the workspace manifest and the toolchain pin) and a digest
of the module itself. The compiler does not emit identical module bytes on
every host, so CI checks the record rather than comparing bytes: it fails when
the source digest no longer matches the tree or the committed module is not
the one recorded, so a linked source change cannot land without the rebuilt
module. Check it by hand, without writing the file:

```sh
cargo xtask verify-web
```

## Models

- **Scripted** (the default): fixed replies for one task, so the page plays
  with no download and no key. Every tool call it makes is carried out by the
  real tools and passes the real rules; a request off the script gets a reply
  saying so.
- **In this browser**: Qwen3.5 0.8B through Transformers.js, on WebGPU where
  the browser has it and on the CPU otherwise. The runtime and about 470 MB of
  weights are fetched only when the visitor presses load, and the browser keeps
  them. The adapter renders the request in the model's own chat template,
  reads its tool calls back in the format it was trained to write, and keeps
  one call per step, which a model this small needs.
- **Your endpoint**: OpenRouter, Anthropic, OpenAI, or a server on the
  visitor's machine. The key stays in the tab's memory and is sent only to the
  URL shown. An endpoint that does not answer a browser's CORS preflight
  cannot be reached from a page; the terminal says so.

## What loads when

Page load fetches the document and the fonts. The harness is fetched when the
demo section comes near the viewport, and plays when it is mostly in view.
The page reports transfer sizes from the browser's Resource Timing data when
available, in KiB. Nothing else is fetched unless the visitor picks a model
that needs it.

## Editing

Colours are custom properties at the top of the stylesheet, with a light set
under `prefers-color-scheme`. The terminal stays dark in both. One accent,
square corners throughout, and motion that stops under
`prefers-reduced-motion`: the mark is drawn once and left still, and sections
appear without rising.

The mark is the rune thurisaz, a stave and a thorn that also reads as a run
arrow, followed by a cursor. One path draws it everywhere, on a 32 unit grid:
`M7 4V28M7 9.5L18.5 16L7 22.5M20.5 26.5H26.5`, stroked 3 units wide in
`#ffb454`. The favicon, the header, the dot field in the hero and `og.png` all
use it; change them together. The hero draws it as 37 by 37 dots, and the
cursor blinks once the mark is drawn.

Every number on the page is one the build checks or that can be reproduced:
the binary and startup figures come from the budget audit, and the prompt
gauge is `rune prompt --show` in a fresh git repository.

Run the demo's permission/composer UI regressions from the repository root:

```sh
node --experimental-vm-modules --test site/demo/demo.test.mjs
node --test site/build.test.mjs
```
