# Network

This page lists every network destination Rune can contact, when it does, what it sends, and the
setting that turns it off. Rune has no telemetry and no analytics. It sends no usage reports, crash
reports, identifiers or pings to its authors or to anyone else, and it has no account and no hosted
service. Everything below happens because you configured it or because a model turn asked for it.

| Destination | When | What is sent | Turn it off |
|---|---|---|---|
| The model provider you configured | Each model request | Prompts, the conversation, the files and command output the model reads, your key | `offline = true` (a loopback endpoint still works) |
| `auth.openai.com`, `api.openai.com` | You continue with ChatGPT: signing in, renewing the sign-in about once an hour while it is used, signing out | What the sign-in needs (see below), a random number that stands for this installation, the sign-in's own tokens | Do not connect `chatgpt`; `rune auth logout chatgpt`; offline |
| `lite.duckduckgo.com` | The model calls `web_search` and there is no search key | The search query | `web_tools = false`, `RUNE_WEB_TOOLS=false`, or offline |
| `api.search.brave.com` or `api.tavily.com` | The model calls `web_search` and you gave a key for that service; `rune connect brave` or `rune connect tavily` | The search query, the domains to keep or leave out, your key | `rune auth logout brave` or `tavily`, unset its variable, or as above |
| The URL the model names | The model calls `web_fetch`, after you approve its domain | A GET request for that URL | `web_tools = false`, `RUNE_WEB_TOOLS=false`, or offline |
| `api.github.com`, `github.com` | Interactive sessions, at most once a day; `rune upgrade`; `rune doctor` | A GET request with Rune's version in the user agent | `auto_upgrade = "off"` or `RUNE_AUTO_UPGRADE=off` for the daily check and `rune doctor`; offline for all of them |
| `models.dev` | No cached catalog, or the cache is a day old | A GET request for the public catalog | `model_catalog = false`, offline, or a provider the catalog does not describe |
| MCP servers you configured | Starting, checking or calling an approved server | Tool calls and their arguments, and the server's credentials | Disable or remove the server; offline skips remote servers |
| GitHub, through its own `gh` tool | You run `rune review --pr <number>` | What `gh pr view` and `gh pr diff` ask for, with the account `gh` is signed in to | Review a branch with `--branch`; refused offline |
| `rune.heyaadi.com`, `github.com` | You run an install script | Requests for the script, the archive and `SHA256SUMS` | Install from a downloaded archive or from source |

Requests use the proxy named by `https_proxy`, `all_proxy` or `http_proxy` (or their upper-case
spellings), except for hosts in `NO_PROXY` and loopback hosts. Requests that Rune makes for its own
purposes (web tools, the update check, the catalog) send the user agent
`Mozilla/5.0 (compatible; rune/<version>; +https://github.com/AadiXC0DE/Rune)`, which names the
program and its version and nothing about you.

## Model providers

Rune talks to the provider you chose in a session, connected with `rune connect` or named in the
configuration. If you connected several, opening the `/model` list asks each of them for its
models, with its own key; everything else goes to the one in use. A fresh install has none and
contacts no provider. The presets point at these
hosts:

| Preset | Host |
|---|---|
| `anthropic` | `api.anthropic.com` |
| `openai` | `api.openai.com` |
| `chatgpt` | `api.openai.com`, and `auth.openai.com` for the sign-in |
| `gemini` | `generativelanguage.googleapis.com` |
| `deepseek` | `api.deepseek.com` |
| `zai` | `api.z.ai` |
| `moonshot` | `api.moonshot.ai` |
| `minimax` | `api.minimax.io` |
| `xai` | `api.x.ai` |
| `groq` | `api.groq.com` |
| `mistral` | `api.mistral.ai` |
| `openrouter` | `openrouter.ai` |
| `vercel` | `ai-gateway.vercel.sh` |
| `opencode`, `opencode-go` | `opencode.ai` |
| `chat_completions` | The `base_url` you set |
| `ollama`, `lmstudio`, `llamacpp`, `vllm`, `sglang`, `jan` | `127.0.0.1` on the server's usual port, for `ollama` the one in `OLLAMA_HOST` |

While you connect `openrouter` or `vercel`, Rune also asks `/api/v1/key` or `/v1/credits` at the same
host, because the list of models there is open to anybody and says nothing about the key.

Where Rune asks for a key it names the page that makes one, and Ctrl-O opens that page in your
browser. Rune itself sends nothing there. The pages are at `platform.claude.com`,
`platform.openai.com`, `aistudio.google.com`, `platform.deepseek.com`, `z.ai`, `platform.kimi.ai`,
`platform.minimax.io`, `console.x.ai`, `console.groq.com`, `console.mistral.ai`, `openrouter.ai`
and `opencode.ai`.

A `base_url` in the configuration replaces the preset's host. Rune also recognizes a few regional
hosts (`open.bigmodel.cn`, `api.moonshot.cn`, `dashscope.aliyuncs.com`,
`dashscope-intl.aliyuncs.com`) to adjust the request format when you set one as `base_url`; it never
contacts them otherwise.

Behind `openrouter` and `vercel` stand many providers. `data_policy = "no-retention"` or
`"no-training"` under `[providers.openrouter]` or `[providers.vercel]` asks the gateway to use only
those that do not keep, or do not train on, what they are sent.

What the provider receives: the system prompt, the conversation, every tool result the model reads
(file contents, command output, fetched pages), images you attach or ask the `vision` tool to read,
and your key in a request header. The active key, and the credential variables withheld from
commands, are replaced with `[redacted credential]` in tool output before it is sent. Keys of a
known shape, private keys and the secret values of your `.env` files are replaced by a mark that
names them (`mask_secrets`, on by default). All of these go to the same configured
endpoint:

- Each turn of a session, `rune ask`, `rune rpc` and `rune acp`.
- Helper requests: subagents, conversation compaction, the reviewing model in `auto` mode
  (`review_model`) and image analysis (`vision_model`).
- `rune models`, `rune connect`, `rune doctor` and the first start, which ask the endpoint for its
  model list.
  No provider is contacted before you pick it. To know which local model servers are running, the
  first start opens a connection to their usual loopback ports and closes it without sending
  anything.
- `rune doctor --provider NAME`, which sends one short tool call.
- Cache warming, off by default. With `cache_warming = true`, an idle Claude session resends its
  last request with a one-token output limit every 270 seconds, at most six times, so the
  provider's prompt cache does not expire.

To stop all provider traffic, set `offline = true`, pass `--offline` or set `RUNE_OFFLINE=true`.
A provider at a loopback address (`127.0.0.1`, `localhost` or `::1`) is still reached offline, so a
local model keeps working.

## Signing in with ChatGPT

Nothing here happens until you choose `chatgpt`. `rune connect chatgpt`, or the same in a session,
then does this:

1. Rune opens a one-time listener on `127.0.0.1`, for at most 10 minutes, and your browser on it. The
   listener sends the browser on to `auth.openai.com` with Rune's name, a random number made once for
   this installation, and one-time values that tie the answer to this sign-in. What you type there
   Rune never sees.
2. The browser comes back to the listener with a one-time code. Rune sends the code to
   `auth.openai.com` and receives the tokens, and reads the public keys there to check them.
3. Rune asks `api.openai.com` for the models of your plan.

Model requests then go to `api.openai.com` with the access token in place of a key. The token lasts an
hour: before a request that needs a new one, Rune sends the refresh token to `auth.openai.com`.
`rune auth logout chatgpt` asks `auth.openai.com` where to end a sign-in and ends it there.

Rune names `chatgpt.com/settings/usage` as the page that shows what is used of your plan. It never
contacts `chatgpt.com`.

## Web search

The web tools are on by default. When the model calls `web_search`, Rune sends one GET request to
`lite.duckduckgo.com` with the query in the URL and reads the results page. It runs without asking.
The search page needs no key and receives no other data from Rune. It refuses requests it takes for
automated ones; Rune does not disguise itself, reports the refusal, and does not offer `web_search`
in sessions started within a day of it.

With a key for Brave Search or Tavily, from `rune connect brave`, `rune connect tavily`,
`BRAVE_API_KEY` or `TAVILY_API_KEY`, the query goes to that service instead and the search page is
not contacted. The key is sent in a request header. Connecting makes one search to check the key.

`rune connect` names `api-dashboard.search.brave.com` and `app.tavily.com` as the pages where you make
a key, and `rune review --pr` names `cli.github.com` as the page to install `gh` from. Rune opens
none of them.

A project file cannot turn the web tools on or off; only your user configuration can.

Turn it off with `web_tools = false` in the user configuration, `RUNE_WEB_TOOLS=false`, or offline
mode, which removes both web tools.

## Web fetch

When the model calls `web_fetch`, Rune sends a GET request to the URL the model chose. Before it
reaches a domain the session has not approved, the terminal asks, because a URL can carry anything
the turn has read. `rune ask` refuses it unless a rule allows it or the reviewing model clears it.
Each redirect is checked before it is followed. Loopback, private and link-local addresses are
refused unless the model asks for `allow_private` and you approve that separately.

Turn it off the same way as search: `web_tools = false`, `RUNE_WEB_TOOLS=false`, or offline mode.

## Update checks

An interactive terminal session checks for a newer release at most once a day. The check is one GET
request to `api.github.com` for the latest release of the repository, made in the background with a
five second limit; the result is kept in `update-check.json` in the state directory. A newer
release is named once. With `auto_upgrade = "install"`, the session downloads it from `github.com`
when it ends (GitHub serves the files from its download hosts under `githubusercontent.com`),
checks it against the release's `SHA256SUMS`, and replaces the binary.

`rune upgrade` and `rune upgrade --check` ask for the latest release when you run them,
whatever `auto_upgrade` says. `rune doctor` asks too, unless `auto_upgrade` is off or it runs
offline. `rune ask`,
`rune rpc`, `rune acp` and the libraries never check.

Turn the daily check and that of `rune doctor` off with `auto_upgrade = "off"` (or `false`) in the user configuration,
`RUNE_AUTO_UPGRADE=off`, or offline mode. Offline, `rune upgrade` refuses to download a
release.

## Model catalog

Rune reads context windows, output limits and prices from the public catalog at `models.dev`. It is
one GET request for `https://models.dev/api.json`, which carries nothing about you or your
configuration. The document is cached as `models-dev.json` in the state directory and used
whatever its age. Rune downloads it:

- when it needs a model's limits or prices and nothing is cached, for example in `rune models`,
  `rune connect`, `rune capabilities` or the model picker;
- in the background at the start of a session or a `rune ask` run, when the cache is more than a day
  old and the provider is one the catalog describes;
- when you run `rune models --refresh`.

A custom `chat_completions` endpoint and the local server presets are not in the catalog, so the
background refresh never runs for them. `model_catalog = false` in the user configuration stops the
background refresh and the download when nothing is cached; only `rune models --refresh` then
fetches the catalog. Offline mode skips every catalog download and uses only the cached copy.

## MCP servers

Rune connects only to the MCP servers declared in your configuration, in a project's `.mcp.json` or
by the editor that runs it, and to a project's servers only after you approve the project. A disabled server is never contacted.

- A local server (stdio) is a program Rune starts on this machine. What it contacts is up to that
  program.
- A remote server (HTTP) receives the requests Rune makes to list and call its tools, with the
  tool arguments the model chose and the credentials you configured for it.

`rune mcp login <server>` signs in to a remote server that uses OAuth. It posts an initialize
request to the server's URL, reads the protected resource metadata (the address the server names,
or `/.well-known/oauth-protected-resource` on its origin), then the authorization server's
`/.well-known/oauth-authorization-server` document. When the server allows dynamic registration,
Rune registers a client at its registration endpoint. Your browser opens the authorization page,
the answer comes back to a one-time listener on `127.0.0.1`, and Rune exchanges the code at the
token endpoint. Later sessions refresh the token at the same endpoint when it expires. Every one of
these addresses comes from the server you configured.

Offline mode skips remote servers, including loopback ones. It does not stop local servers from
starting.

## Install scripts

`curl -fsSL https://rune.heyaadi.com/install.sh | sh` and the PowerShell equivalent fetch the
script from `rune.heyaadi.com`. The script then downloads the release archive and `SHA256SUMS`
from `github.com` (with redirects to GitHub's download hosts), checks the archive, and installs the
binary. The npm launcher and the Node binding download the same archive and `SHA256SUMS` from
`github.com` the first time they run a version, and keep the binary in a cache.
`RUNE_INSTALL_BASE_URL` (and `RUNE_NPM_BASE_URL` for npm and Node) point them at a mirror instead. Nothing
else is contacted, and nothing is sent beyond the requests themselves.

## What offline mode blocks

Set `offline = true` in the user configuration, pass `--offline`, or set `RUNE_OFFLINE=true`.
Offline mode blocks:

- provider requests to any non-loopback endpoint, including helper requests and model listings;
- both web tools and image analysis;
- the update check and `rune upgrade`;
- catalog downloads;
- remote MCP servers;
- network access for sandboxed commands and command tools, overriding `--network`,
  `shell_network = true` and `network_hosts`.

It does not block:

- a provider at a loopback address;
- local MCP servers, which run as you outside the sandbox;
- hooks you configured, which run as you outside the sandbox;
- commands run without a sandbox (`--allow-unsandboxed`, `allow_unsandboxed = true`, and Windows
  unless `sandbox = "windows"` is set).

Offline mode is enforced where Rune makes each request; it is not a filter on the whole process. To
isolate local MCP servers or unsandboxed commands, use an operating system or container network
restriction.

## Commands the model runs

Sandboxed commands have no network access unless you allow it with `--network`,
`RUNE_NETWORK=1`, `shell_network = true` or `/network on`. Permission modes never grant it. When
network access is allowed, or a command runs without a sandbox, it can reach whatever it chooses;
those connections are the command's, not Rune's.

`network_hosts` in the user configuration names the only hosts such commands may reach instead. Rune
then makes the connection for the command: it checks the name, looks it up, checks that it does not
lead to this machine or a private network, and passes the bytes on without opening encrypted
connections. A host you did not list is never looked up. The names of four package managers stand for
their registries, which Rune contacts only when a command asks for them:

| Name | Hosts |
|---|---|
| `npm` | `registry.npmjs.org` |
| `cargo` | `index.crates.io`, `static.crates.io`; on Windows also `ocsp.globalsign.com` and `crl.globalsign.com`, which cargo asks whether the registry's certificate was revoked |
| `pip` | `pypi.org`, `files.pythonhosted.org` |
| `go` | `proxy.golang.org`, `sum.golang.org` |

In a session you are asked about any other host a command failed to reach. Offline mode allows none of
them.
