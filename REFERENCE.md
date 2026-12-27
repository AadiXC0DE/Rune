# Rune reference

The complete description of Rune's commands, configuration and behaviour. The
[README](README.md) is the short introduction; [COMMANDS.md](COMMANDS.md) lists
every command and flag.

The published x86_64 Linux binary (`x86_64-unknown-linux-musl`), static and
stripped, measured 7.64 MiB. Every published binary is held to an 8 MiB ceiling.
The build also enforces startup work budgets based on baseline-subtracted
minimum-of-31 measurements, and a 6 KiB ceiling on the assembled per-turn prompt.

Rune is model and provider agnostic. No hosted service, no background daemon, no
telemetry, and no account. You connect the endpoint you want to use and it works
with that.

Contents:

- [What Rune is for](#what-rune-is-for) and [installing it](#install)
- [Connecting a provider](#connecting-a-provider): [ChatGPT](#continue-with-chatgpt),
  [work and private accounts](#several-accounts-at-one-provider), [models](#models), [local servers](#the-window-a-local-server-loaded),
  [a server on your network](#a-server-elsewhere-on-your-network),
  [the providers](#providers)
- [Using it](#use): [writing a prompt](#writing-a-prompt),
  [session commands](#session-commands), [keys](#keys),
  [saved sessions](#saved-sessions),
  [going on after an interruption](#going-on-after-an-interruption),
  [undoing](#undoing), [cost and limits](#cost-and-limits),
  [long conversations](#long-conversations) (`/compact`),
  [objectives](#objectives-plans-and-approvals) (`/goal`),
  [custom commands](#custom-commands)
- Telling it about your project: [instruction files](#instruction-files-and-the-repository-map)
  (`AGENTS.md`), for all your projects too
- [Colours, ASCII and screen readers](#screen-readers-ascii-and-colours)
- Scripts and CI: [`rune ask`](#one-answer-rune-ask), [headless runs](#headless-runs),
  [reviews](#reviews), [in a container](#running-in-a-container)
- What may happen without you: [permissions](#permissions),
  [safety review](#safety-review), [project trust](#project-trust),
  [private files](#private-files), [secrets](#secrets)
- [The sandbox](#the-sandbox): [Linux](#linux-sandbox), [Windows](#windows-sandbox),
  [hosts commands may reach](#hosts-commands-may-reach)
- [Configuration](#configuration): [more settings](#more-settings),
  [variables](#environment-variables), [agent profiles](#agent-profiles),
  [models for smaller work](#sampling-images-and-helper-models), such as reviews, summaries
  and subagents (the screen and the text also call these children)
- Extending it: [MCP servers](#mcp-servers) and
  [their declarations](#mcp-server-declarations), [skills](#skills), [hooks](#hooks),
  [command tools](#command-tools), [embedding](#embedding),
  [T3 Code, Paseo and Zed](#t3-code-paseo-and-zed)
- [What leaves this machine](#what-leaves-this-machine) and
  [offline mode](#offline-enforcement-boundary)
- For people who work on Rune: [unsafe code](#unsafe-code-boundaries),
  [package versions](#package-versions), [contributing](#contributing)

## What Rune is for

Each use below links to an example in [`examples/`](examples/). Every example
runs in the test suite against a scripted endpoint, so they stay correct.

**Fixing failing tests in CI.** A workflow runs the tests and, when they fail,
runs `rune ask --json --max-cost 0.50 --timeout 900` with the instruction to make
them pass without editing them, then uploads the JSON result and the
`rune session export` record. See
[`examples/ci/fix-failing-tests.yml`](examples/ci/fix-failing-tests.yml).

**Reviewing changes before a commit.** A git `pre-commit` hook runs
`rune review` on the pending changes with a spending limit and prints the
review. It is advisory: the review is prose with no machine-readable severity,
so the hook never blocks a commit. See [`examples/hooks/pre-commit`](examples/hooks/pre-commit).

**Reviewing pull requests and attempting issues on GitHub.** A composite action
reviews a pull request with inline comments by severity, or turns an issue into a
pull request, under a spending limit. See [`packaging/github-action/`](packaging/github-action/).

**Batch changes across repositories.** A shell loop runs one bounded
`rune ask --json` in each repository and saves each result, exiting 1 if
any run did not end with `end_turn`. See [`examples/batch/each-repo.sh`](examples/batch/each-repo.sh).

**A chat or ticket bot with Python or Node tools.** A Python function or a
JavaScript object becomes a tool the model calls, running in your process. See
[`examples/python/ticket_bot.py`](examples/python/ticket_bot.py) (a ticket
lookup backed by a dict), [`examples/python/fix_tests.py`](examples/python/fix_tests.py)
(a session that streams its answer) and
[`examples/node/review-bot.mjs`](examples/node/review-bot.mjs) (review comments
collected through a tool and printed as JSON).

**Embedding in a desktop or web app.** `rune rpc` holds sessions over JSON-RPC
on standard input and output, with streamed events, steering, approvals and
tools your program runs; the Python and Node examples above drive it through
`bindings/python` and `bindings/node`. A Rust program can embed the agent in
process instead: [`crates/rune-sdk/examples/host_tool.rs`](crates/rune-sdk/examples/host_tool.rs)
builds an `Agent` with one `HostTool` (`cargo run -p rune-sdk --example host_tool`).

**Editor integration through ACP.** `rune acp` serves the Agent Client
Protocol, so an editor or terminal that runs ACP agents can use Rune. See
[`examples/acp/`](examples/acp/) for a Zed `settings.json` entry and a generic
client entry.

**Offline use with a local model server.** `--offline` refuses provider
requests except to a server on this machine, so a local chat completions server
keeps working (see [Offline enforcement boundary](#offline-enforcement-boundary)).
The Rust example defaults to `http://127.0.0.1:11434/v1` and needs no key there.

## Install

On Linux and macOS, one line installs the latest release after checking it
against the release's `SHA256SUMS` (into `~/.local/bin`; `--dir` or
`RUNE_INSTALL_DIR` choose another directory, and it never uses `sudo`):

```sh
curl -fsSL https://rune.heyaadi.com/install.sh | sh
```

On Windows, in PowerShell (into `%LOCALAPPDATA%\Programs\rune`):

```powershell
irm https://rune.heyaadi.com/install.ps1 | iex
```

The Windows script adds that folder to your `PATH`; `RUNE_NO_MODIFY_PATH=1` prints the
command instead. To install another release than the latest, set `RUNE_VERSION` for it, or
pass `--version` to the shell script. There is no build for Windows on ARM yet; Windows 11
there gets the x64 one, which it runs in emulation.

Other programs are called `rune` too. When the folder already holds one, both scripts stop
before they replace it and say how to go on: another folder with `--dir` or
`RUNE_INSTALL_DIR`, or `--force` (`RUNE_INSTALL_FORCE=1` in PowerShell). One in another
folder of your `PATH` is left alone and named.

Homebrew:

```sh
brew install aadixc0de/tap/rune
```

Each release publishes these archives, each with a `.sha256` sidecar, and one
`SHA256SUMS` listing them all:

| Target | Archive |
|---|---|
| macOS on Apple silicon | `rune-<version>-aarch64-apple-darwin.tar.gz` |
| macOS on Intel | `rune-<version>-x86_64-apple-darwin.tar.gz` |
| Linux on x86_64 | `rune-<version>-x86_64-unknown-linux-musl.tar.gz` |
| Linux on aarch64 | `rune-<version>-aarch64-unknown-linux-musl.tar.gz` |
| Windows on x86_64 | `rune-<version>-x86_64-pc-windows-msvc.zip` |

With `SHA256SUMS` in the same folder as the archives you downloaded:

```sh
shasum -a 256 -c SHA256SUMS --ignore-missing    # macOS
sha256sum -c SHA256SUMS --ignore-missing        # Linux
```

On Windows, compare `(Get-FileHash -Algorithm SHA256 <archive>).Hash` with the
archive's line in `SHA256SUMS`.

`gh attestation verify <archive> --repo AadiXC0DE/Rune` shows which workflow run
built an archive.

From a release archive on Linux or macOS: download the `.tar.gz` for your
target and its `.sha256` sidecar from the same release. Set `archive` to its
absolute path and `prefix` to a writable installation directory, for example:

```sh
archive="$PWD/rune-<version>-<target>.tar.gz"
prefix="$HOME/.local"
```

The Linux binaries are
static and run on any distribution, including Alpine. They carry their own
certificate roots, so a minimal image needs no CA package; a private certificate
authority is not used for Rune's own provider requests.

Verify the checksum before extracting, then install the executable:

<!-- archive-install -->
```sh
(
    set -eu
    if command -v sha256sum >/dev/null 2>&1; then
        (cd "$(dirname "$archive")" && sha256sum -c "$(basename "$archive").sha256")
    else
        (cd "$(dirname "$archive")" && shasum -a 256 -c "$(basename "$archive").sha256")
    fi
    extracted=$(mktemp -d)
    trap 'rm -rf "$extracted"' EXIT
    tar -xzf "$archive" -C "$extracted"
    mkdir -p "$prefix/bin"
    install -m 755 "$extracted/rune" "$prefix/bin/rune"
    "$prefix/bin/rune" --version
)
```

Add `$prefix/bin` to your `PATH` to run `rune` by name. `rune version` prints the version.
`rune uninstall` removes the installed binary, and local state only with `--yes`. To uninstall this
binary while preserving configuration, credentials, and sessions:

<!-- archive-uninstall -->
```sh
"$prefix/bin/rune" uninstall --target "$prefix/bin/rune" --keep-state
```

Windows releases contain a single `rune.exe` in a `.zip` archive. Download the
ZIP and its `.sha256` sidecar for your target. In PowerShell, verify and extract
the release, then run its version command:

```powershell
$archive = (Resolve-Path '.\rune-<version>-<target>.zip').Path
$checksum = (Get-Content "$archive.sha256" -Raw).Trim().Split(' ')[0]
if ((Get-FileHash $archive -Algorithm SHA256).Hash -ne $checksum) { throw 'Checksum mismatch' }
$extracted = Join-Path $env:TEMP ([guid]::NewGuid().ToString())
Expand-Archive -LiteralPath $archive -DestinationPath $extracted
& "$extracted\rune.exe" --version
```

To upgrade an existing Windows installation from that archive, run the extracted
executable with an explicit target:

```powershell
$target = Join-Path $env:LOCALAPPDATA 'Programs\rune\rune.exe'
New-Item -ItemType Directory -Force (Split-Path $target) | Out-Null
& "$extracted\rune.exe" upgrade --from $archive --checksum $checksum --target $target
& $target --version
Remove-Item -Recurse -Force $extracted
```

Windows does not let the file of a running program be replaced or deleted, only renamed.
So when Rune runs, its old program is moved aside as `rune.exe.replaced-1`, the new one takes
its place, and the next start of Rune deletes the old one, or a later one while it still
runs. If the new one cannot be put in place the old one comes back. `rune uninstall` moves the
program aside the same way when it removes the one it was started from, and names the file
that is left for you to delete. `rune upgrade` verifies the archive checksum, decodes its one
regular executable member, and stages it beside the target before replacement.
Rune's ZIP decoder accepts the single-member Deflate format emitted by release
staging, without ZIP64, extra fields, comments, encryption, or data descriptors.

To upgrade, `rune upgrade` downloads the latest release for this platform,
checks it against the release's `SHA256SUMS` (and, on macOS, its signature when
it is signed) and replaces the running binary; `rune upgrade --check` only says
whether a newer release exists. A copy installed by Homebrew, Scoop or npm is
left to that tool. Interactive sessions look for a newer release once a day and
say so once; `auto_upgrade = "off"` turns that off, and `auto_upgrade =
"install"` installs it when the session ends.

From source:

```sh
git clone https://github.com/AadiXC0DE/Rune
cd Rune
cargo build --release
./target/release/rune doctor
```

Or with Cargo, from the repository (the crates.io name `rune` belongs to another
project):

```sh
cargo install --git https://github.com/AadiXC0DE/Rune --locked rune
```

Shell completion, generated from the command table:

```sh
rune completion bash > ~/.local/share/bash-completion/completions/rune
rune completion zsh > "${fpath[1]}/_rune"
rune completion fish > ~/.config/fish/completions/rune.fish
rune completion powershell >> $PROFILE   # in PowerShell
```

## Connecting a provider

Run `rune` in a terminal. A fresh install has no provider, so the session opens
without one and shows a list of providers under the prompt:

- Providers whose API key is exported (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY` and so
  on) and local model servers running at their usual address come first, and Enter
  alone takes the first. To build the list Rune looks for the variables and opens a
  loopback connection to each local port; nothing is sent, and no provider is
  contacted before you pick it.
- Then come seven common providers, `more` for the rest, and `nothing yet` for two ways to
  a model without a bill. Choosing a provider asks for its key under the prompt, without
  showing it, and lists its models to check the key. The page where a key is made stands
  beside the question, and Ctrl-O opens it, except over SSH.
- If nothing answers, Rune says why and keeps what you typed: Enter tries again, and Ctrl-S
  saves the connection without checking it. The mark in the list stays on what you tried.
- For a server of your own you give its address. `https://` and `/v1` may be left out. A
  number of your own network, such as `192.168.1.20:8000`, is reached without encryption
  after you said yes to that. `0.0.0.0`, which servers print when they start, is this machine.
- What you type meanwhile goes into the draft. A message you send before there is a
  provider is kept there and is sent once you are connected. Commands such as `/help`
  and `/theme` work without a provider.
- An API key typed or pasted there is not a message: it is taken out of the draft, and
  is not shown, saved or sent. If only one provider issues keys of that kind, the list
  offers it with the key, and Enter connects it; otherwise you choose whose it is, and that
  provider alone gets it. A key without a shape of its own, one word of 24 letters and digits
  or more, is recognized when you press Enter. Escape forgets the key.
- The same holds in a session that has a provider, also while a turn runs, for every key
  whose shape is known. Enter then uses it for the provider in use, in place of the key that
  is there, or connects the provider it belongs to. While a turn runs the question waits for
  its end. Where a saved key would be deleted for it, `y` and Enter does, and nothing else.
- An Enter is an answer only after a moment without one, so the one pressed by habit after
  pasting sends the key nowhere. A key that many services could have issued is offered with
  the host it would go to.
- The name of a provider, typed and entered, marks its row.
- Escape puts the list away and leaves the prompt. `/connect`, or sending a message,
  brings it back.

The same happens when the configured provider's key cannot be found, with the reason
above the list. With `--accessible` the choice is a numbered question that starts by
itself; an empty answer or `/cancel` leaves it, and any other command is run. A run
without a terminal is asked nothing: it says what is missing and exits 1.

`/connect` alone shows first what is connected: which one is in use, where it is and where
its key comes from. Enter on one of them lets the session go on with it, gives it another
key, or removes it after a question that wants `y` and Enter. Removing deletes its key and
its address from this computer; saved sessions stay, and a key in a variable stays there. A
session whose provider is removed goes on with the one used before it, or waits for another.
The numbered questions list what is connected as well; `rune auth logout NAME` in a shell
removes a key.

A question with yes and no takes no answer in the first moment, nor while you type: what you
write then goes into the draft, and a letter with another one right after it is a word.

`/connect NAME` connects a provider from inside a session, or replaces its key. A session
that has a provider stays on it when another one is added: Enter goes on with the new one,
here and in new sessions, and Escape leaves it for later, when `/model` goes there. The
conversation, approvals, undo, running commands and MCP servers stay either way, and no
restart is needed.

A server of your own gets a name, which is proposed from its address: `corp` for
`llm.corp.example`. It stands in `/model` and in the settings, and each server keeps its
address, its key and its model. The names of providers and of search services are taken, and
so is `default`. The same address again replaces its key. In a shell,
`rune connect NAME --url ADDRESS` gives the name. Such a server may need no key: leave the
question empty, and with `--json` the server is asked without one.

```sh
rune connect                # the same choice, without starting a session
rune doctor                 # check what your machine supports
rune doctor --provider NAME # send one short tool call and report what works
```

`rune connect` is for scripts, and for connecting before a session. With no argument
it lists the common providers (`more` shows the rest) and takes a number or a name,
then asks for any required credential. Name one to skip the list:

```sh
rune connect anthropic
rune connect gemini         # native Google Gemini API
rune connect opencode-go    # a subscription over the OpenAI-compatible route
rune connect chat_completions
rune connect openai --model <id>   # start on this model
rune connect chatgpt        # sign in with a ChatGPT plan, without a key
```

A connection always ends with a model, and says which. It is the first of these
that applies:

1. the model named with `--model`, or the one already saved for that provider at that
   address;
2. the preset's default model, when the account lists it;
3. the first listed model that can call tools.

The endpoint gets about five seconds to list its models. If it answers without a
list, for example because the key may not read it, the connection starts on the
preset's default and says so. A server with no preset default, such as
`chat_completions` or a local one, starts on its only model or asks which one.

A key may be pasted with what it was copied with: quotes, `export NAME=`, `NAME=` or
`Bearer`. Rune takes the key out and says so. A key that can only be another provider's is not
sent; in a session Enter connects that provider with it. At an address of your own, any key is
sent as it is.

When a provider refuses the key in the middle of a session, Enter on the empty prompt asks
for another one, and the message that failed is sent again once it is accepted.

A run without a provider says which exported key it could use, and `rune auth` lists them.
`--provider NAME` or `RUNE_PROVIDER` names it for one run, and so does a model written with
its provider, as in `--model anthropic::claude-haiku-5-5`.

A key the provider refuses is not a connection. In a terminal Rune asks for another
one; elsewhere `rune connect` says what to do and exits 1. Nothing is saved until a key
was accepted. A key that is known and may not list the models is not a refusal.

If nothing answers at the address, `rune connect` says so, saves nothing and
exits 1. `rune --offline connect NAME` saves the connection without checking it. A
name that is not a preset is refused with the closest ones suggested; use
`chat_completions` for any other OpenAI-compatible service. With `--json` the
report also carries `checked` (whether the endpoint answered) and, when there is
something to say about the choice, `note`.

An exported key is read from its variable each time and is never written to a file. In a
shell where the variable is not set Rune says which one is missing. It is used before a stored
one, until it is refused and you give another in its place, in `rune connect` or with
`/connect NAME`. The stored key is then used for
that provider while the variable is still set, in every session and run, and
`rune auth` says so. `rune auth logout NAME` removes it and goes back to the variable. Stored
keys are in `credentials.json` in the state folder, which only you can read on Linux and
macOS. On Windows the file has the rights of that folder, which is in your user profile.
`--key-env VARIABLE` names the variable to read the key from, and keeps its name as
`api_key_env`. Where `chat_completions` has such a variable, `OPENAI_API_KEY` is not used
when it is missing.

A key goes to the provider it was given for. `OPENAI_API_KEY` is exported for many programs,
and any other key can be too, so Rune asks before it sends an exported key to an address you
give that is not the vendor's:

```sh
rune connect chat_completions --url https://gateway.example/v1
rune connect chat_completions --url https://gateway.example/v1 --key-env OPENAI_API_KEY
```

The first asks, and remembers a yes for that host. After a no it asks for the service's
own key and never uses the variable there. The second is the answer for a script, which
is refused otherwise. An address in the configuration, in `RUNE_BASE_URL`, or one you
connected before is used with the exported key as it is, without a question. A server that
you connect at another address needs its key again, or its variable named with `--key-env`:
the one it had belongs to the old address. `claude` and `gpt` with `--url` are names of
servers of your own; without it they mean `anthropic` and `openai`.

### Continue with ChatGPT

With a ChatGPT Plus or Pro plan you can use Rune without an API key. Choose `chatgpt`
in the list, or run `rune connect chatgpt` or `/connect chatgpt`:

1. Your browser opens on ChatGPT. Rune also prints an address on this machine that
   leads there, for when no browser opens.
2. Sign in there and allow Rune to use your plan. The first time ChatGPT registers
   Rune for you, under a name you can change.
3. The browser says that you are signed in. The session, or the command, goes on by
   itself. Escape, or Ctrl+C for the command, stops waiting; after 10 minutes it stops
   by itself.

Over SSH the browser is on another machine and has to reach Rune's port. Rune prints
the command that forwards it, such as `ssh -N -L 54321:127.0.0.1:54321 you@server`: run
that on your own computer, leave it running and open the address there.

- Requests count toward your plan and are not billed to an API account. ChatGPT's
  settings, under [Usage](https://chatgpt.com/settings/usage), show what is used and
  limit how much of the plan Rune may use.
- They have no price. The status row, `/cost` and `rune usage` say that the plan covers
  them, `rune ask --json` counts them in `plan_requests`, and prices you declare do not
  apply. `--max-cost` is refused, and `session_spend_cents` and `/budget` do not hold
  these requests back; Rune says so.
- When the plan's limit is reached, Rune offers the models of your other connected
  providers, as with any limit. It does not say when the limit resets, because it is not
  told.
- `openai` with an API key is another provider, and both can be connected. `/model`
  lists the models of both. The hidden reasoning of one is not sent to the other,
  also after the session was closed and opened again.
- Requests go to OpenAI's own address, whatever `base_url` says. Fast mode is refused.
- You stay signed in for as long as you use Rune at least once in 30 days. `rune auth`
  shows the account. `rune auth logout chatgpt` ends the sign-in at OpenAI and removes it
  here. It says so when OpenAI could not be told; Rune can then be disconnected in
  ChatGPT's settings.
- Signing in as somebody else is refused, so that a wrong click in the browser changes
  nothing. `rune connect chatgpt --new-account` replaces the account, and
  `rune connect chatgpt --as work` keeps [another one](#several-accounts-at-one-provider)
  beside it.
- `rune connect chatgpt --json`, `rune ask`, `rune doctor` and editors use the stored
  sign-in and never open a browser. An editor's login command does.

### Several accounts at one provider

A second key at the same provider, such as the one from work, gets a name of its own:

```sh
rune connect anthropic                  # your own key
rune connect anthropic --as work        # the one from work
rune connect chatgpt --as work          # a second ChatGPT plan, signed in to in the browser
rune ask --provider anthropic@work "Hi" # one run on it
```

The account is called `anthropic@work` from then on, wherever a provider is named:
`--provider`, `RUNE_PROVIDER`, `/connect`, `/model anthropic@work::<model>`, `child_model`,
an editor's model list, `rune auth logout anthropic@work`, `rune doctor --provider`, the
Node binding's `provider` and the `args` of the Python one. The C API and the Rust SDK
are given a key by the program that uses them, so there two accounts are two agents.
A name has up to 32 letters, digits, `-`, `_` and `.`. Providers with an API key and
`chatgpt` can have accounts; for another server give the server a name instead.

- It has its own key, address and last model. Everything else is that of the provider: the
  protocol, prices, default and helper models, context windows and prompt caching.
  `[providers.anthropic]` holds for all accounts there; `[providers."anthropic@work"]` comes
  first for that one. Two things are never shared: an address allowed over plain HTTP, and
  headers that say who is asking, such as `OpenAI-Organization`.
- An exported key, such as `ANTHROPIC_API_KEY`, is that of the account without a name.
  `rune connect anthropic --as work --key-env WORK_KEY` reads the other one from a variable.
- `/model` lists the accounts beside each other, and the status row shows `@work` after the
  model. Rune never changes the account by itself, not at a limit either: there the other
  one is in the list like any provider. A model that only the other account lists is not a
  reason to go there.
- A saved session goes on with the account it was with, wherever new ones start. With
  `RUNE_BASE_URL` or `RUNE_API_KEY_ENV` set it would go elsewhere: `rune ask --resume` then
  stops and names `--provider`, and a session at the keyboard says it. When the account
  is not connected any more, `rune ask --resume` stops before anything is sent and names
  `--provider`; a session at the keyboard or in an editor says it and goes on with the one
  in use. Reasoning that OpenAI or Google encrypted for one account is not sent with the
  key of another.
- `/cost` names the account beside the model, and `rune usage` has the requests, tokens and
  cost of each under `By account`, in JSON `by_account`.

A project can say which one it is worked on with, in its `.rune.toml`:

```toml
account = "anthropic@work"
```

It is a wish and no more: the name of a connection, never a key or an address. In a
terminal Rune asks you once for each project and account, and remembers a no as well as a
yes. Elsewhere it goes on with your usual provider and says so in one line, until you
agreed with `rune projects approve`; `rune projects reset` forgets the answer. Where you
have no connection of that name, it is one line too. `--provider` comes before the
project's wish. A model you choose in such a session is saved for that account, and new
sessions in other folders start where they did.

### Models

`rune connect` and `rune workspace add` change only the lines of `config.toml` that
hold the values they set: comments, order and spacing stay. Connecting a different
provider removes `api_key_env`, which names the previous provider's key.

Every provider you connect stays available. `/model` in a session lists the models of
all of them:

- The model in use comes first, then the ones used last, then each provider's list,
  with the context window and the price per million input and output tokens. What is
  not known is called unknown. Where a gateway lists its prices they are the ones shown. Type to narrow the list, by provider name too; an id
  that is not listed is used as typed, on the provider in use, after you press Enter
  once more. The nearest listed name stands above it.
- A model that calls no tools can talk, but not read or change files. It stands after the
  others with `no tools` in place of a price, and Rune asks before it is used.
- Left and right change the reasoning effort within what the highlighted model takes.
- The list opens on what each provider listed before and is updated as they answer.
  One that is slow or does not answer is named under the list, and its earlier models
  stay in it. Opening the list asks every connected provider for its models, with its
  own key.
- When a conversation has started, the list says that another model has to read all of
  it again, and how large it is. A model of another provider continues the same
  conversation there. Reasoning the earlier model wrote is not sent to it. When the
  conversation is longer than the new model can read, the earlier model summarizes it
  first, with your next message, and that request is counted at its own price.
- `review_model`, `compaction_model`, `vision_model` and a `child_model` that names no
  provider are used where the provider is
  known to serve them. After a move, one it did not list is set aside and named. So is
  one left over from an earlier provider when a session, an editor or `rune ask` starts.
- Enter applies the choice at once and saves it, per provider, for new sessions. Tab
  applies it to this session alone. An id that nobody lists is saved once it has answered.
- The last row adds a provider.

`/model ID` does the same without the list, for this session, and moves to another connected
provider when only that one is known to serve the id. `/model provider::model` says which
one, and new sessions start there too. A part of a name, as in `/model opus`, is the one
model of the provider in use that has it. Where several have it, or none, the list opens; a
session without a terminal keeps its model when several are meant, and takes an id nobody
lists as it is, with the nearest name beside it. The
addresses, last models and last listings are kept in `connections.json` in the state
directory, without keys.

`rune auth` shows the provider in use, its address and where its key comes from, and under
it every other connection. `rune auth logout` removes the stored key of the provider in
use, and `rune auth logout openai` that of another one, or of a search service.

`rune models` lists the models the endpoint serves. It asks the endpoint rather than a
table compiled into the binary, so a model released after this build still appears.
`--explain` shows how requests to a model are shaped and why, `--refresh` downloads the
published catalog of prices and context windows now, and `--offline` reports the
configured model without contacting anything.

Run `rune capabilities` before the first turn to inspect accepted Rune effort
selections, image content, tool streaming, fast mode, routing, and the context
window's source. Add `--json` for a machine-readable report. Configured context
windows take precedence; otherwise the check uses endpoint discovery and the
published catalog, falling back to the compiled default. `--offline` uses only
configuration and the existing catalog cache. The check creates no conversation
and sends no completion request.

The report is about the selected model: the effort levels are the ones its family
and version take, and `images` is false for a model Rune takes images out for. Whether a
model takes images is what the published list says of it, else what its vendor's
documentation says of Claude, GPT, Gemini and DeepSeek models. A
model Rune knows nothing about gets everything the dialect can say, and its server
may still refuse some of it. Gemini reports complete tool calls in
stream frames; the other dialects support incremental tool arguments. Use
`--require-images` or `--require-tool-streaming` to require image content or
incremental tool arguments. An unsupported requirement or selected control,
such as `rune capabilities --provider gemini --model gemini-3.8-flash --fast`, exits 1
and reports the rejection. Actual requests reject unsupported effort, fast mode, image
content, and routing selections before sending them.

For Ollama, `rune connect ollama` selects the local endpoint
`http://127.0.0.1:11434/v1` and saves anonymous loopback mode without a key.
The server has to be running, so that its models can be listed; add `--offline`
to save the connection before starting it. When `OLLAMA_HOST` is set to a port or an address
of this machine, that is where Rune looks; another machine is connected with `--url`.

The list of providers begins with the servers that are running here: Ollama, LM Studio,
llama.cpp, vLLM (port 8000), SGLang (30000) and Jan (1337). Something that listens there and
does not list models is left out.

To import another local endpoint, put `provider = "ollama"` and its `/v1`
`base_url` in the user config before connecting. Select a model with
`rune --model qwen3:latest` or set `models.ollama` in the config.

`rune models` discovers Ollama models through `/api/tags`, `/api/show` and
`/api/ps`, without a remote catalog request. Terminal and JSON listings include
the endpoint and each model's `context_source`: the window a running model was
loaded with, else an explicit `parameters.num_ctx`, else the architecture's
`model_info` context length, which is what the model could take and not what
Ollama will give it. An absent or invalid window stays unknown and names the
compiled fallback.

### The window a local server loaded

A server of your own usually loads a model with a smaller window than the model
was trained for. Ollama picks 4,096 tokens on a card with under 24 GiB, and it drops
the start of a longer prompt without saying so. Before the first request to a
model, `rune ask`, the session, editors and subagents therefore ask the server
what it loaded and keep every request inside that:

| Server | Asked at | When a prompt is too long |
| --- | --- | --- |
| Ollama | `/api/ps`, after loading the model with an empty `/api/chat` | cut silently |
| LM Studio | `/api/v1/models`, after a one-token request if the model is not loaded | may be cut silently |
| llama.cpp | `/props`, the size of one slot | refused |
| vLLM, SGLang and any other endpoint without a published catalog | `/v1/models` | refused |
| Text Generation Inference | `/info` | refused |

A server on this machine connected as `chat_completions` is recognised by its
answers. The questions are answered from memory in milliseconds and given up after
two seconds; loading the model takes as long as the first request would have. The
answer is kept for five minutes, about as long as these servers keep an idle model,
and for a day for a server on another machine.

For Ollama and LM Studio the smaller of this window and a configured
`context_window` counts. For the others a configured one is taken as it is. When the
window is under 32,000 tokens, or smaller than configured, one line says so. A
request that cannot fit is not sent: the run stops with `too_large` and says how to
get a longer window. For Ollama that is the context length slider in its app, or
`OLLAMA_CONTEXT_LENGTH=64000 ollama serve`; its OpenAI-compatible API has no field
for it. One model alone can be given a longer window with a Modelfile holding
`PARAMETER num_ctx 64000`. Ollama recommends at least 64,000 tokens for coding tools.
Where the list of `/model` or the card of a new connection says `too small for Rune`, Rune
offers to make such a copy: it is called `qwen3:8b-64k`, uses the same files on disk and
needs more memory while it runs. `ollama rm qwen3:8b-64k` removes it.

A model whose server does not separate its thinking sends it in the answer between
`<think>` tags. Rune shows it as thinking and leaves it out of the answer, when the
answer opens with the tag. Set `thinking_tags = false` under
`[providers.<name>.compat]` to keep such text as it comes.

A server whose tool-call parser does not match the model returns a call as text: a
`<tool_call>` object or a `<function=...>` block. Rune runs such a call when the answer
ends with it. It stays text, and nothing runs, when it is in a code block or a quotation,
when anything follows it, or when the model was given the same call to read, in a file or
in your message. When a colon or other text on its line introduces it, or when the server
has parsed a call of this model before, Rune asks the model once whether it meant the call.
The services in the provider table parse calls themselves, so from them such text is always
part of the answer.

### A server elsewhere on your network

`rune connect ollama --url http://192.168.1.20:11434/v1` connects a server on another
machine. Plain HTTP is refused there by default, because your key, your code and the
answers can then be read and changed by anyone on that network. Rune warns and asks
before it accepts such an address; `--plain-http` accepts it without the question,
and `--json` needs that flag. The answer is kept as `plain_http` under
`[providers.<name>]` in the user config and holds for that one address, for that one
connection. A project file cannot give it.

Only a written address on a private network can be accepted: 10.0.0.0/8,
172.16.0.0/12, 192.168.0.0/16 or fc00::/7. A name such as `homeserver.local` cannot,
since it may point somewhere else tomorrow, nor can a public, link-local or carrier
address (100.64.0.0/10). These requests skip any proxy and follow no redirect. Where
you can, prefer HTTPS or a tunnel to this machine, such as
`ssh -L 11434:127.0.0.1:11434 homeserver`, which needs no exception.

### A server of your own

`your own server`, the first row behind `more`, and `rune connect chat_completions` connect
any OpenAI-compatible service by its address. Where an address without a path gives no list
of models, Rune asks at `/v1` too and keeps the one that answers. For a server that needs no
key, press Enter alone where the key is asked for.

### A local server without a key

For a local server that needs no credential, explicitly set `anonymous = true`
in the user config alongside its provider and loopback endpoint:

```toml
provider = "chat_completions"
base_url = "http://127.0.0.1:11434/v1"
anonymous = true
[models]
chat_completions = "qwen3:latest"
```

Then `rune connect chat_completions --json`, `rune models`, and `rune ask` skip
credential lookup and storage and send no authentication header. Anonymous mode
accepts only `127.0.0.1`, `localhost`, or `::1`; project config cannot enable it.
The Rust SDK exposes `Agent::new_anonymous` with an empty `api_key` for the same
explicit loopback mode. `Agent::new` continues to require a credential.

## MCP servers

`rune mcp add` declares a server of your own, for every workspace, in the user
configuration; `rune mcp remove <name>` takes it out again, with the login stored for
it. Only the lines of that server change, so comments and layout stay:

```sh
rune mcp add files -- npx -y @modelcontextprotocol/server-filesystem .
rune mcp add github --env GITHUB_TOKEN -- github-mcp-server stdio
rune mcp add docs https://mcp.example.com/v1 --header 'X-Team: ${TEAM}'
```

Put `--` before a command that has flags of its own. `--env NAME` refers to your
variable of that name, and `--env NAME=VALUE` stores the value in the file; a header
value may use `${VAR}` too, in single quotes so that your shell leaves it alone. A server
that wants a token takes `--header 'Authorization: Bearer ${TOKEN}'`; the token itself
written there is refused, since the file is copied and shared. [MCP server declarations](#mcp-server-declarations) lists what else the
file can say about a server. A name that is taken is refused. Neither command writes a
project's `.mcp.json`, and the servers it declares still start only after
`rune projects approve`.

A session connects the servers there were when it started. `/mcp` lists one that was added
since, and where the model finds tools by search `/mcp reconnect <name>` connects it; else it
takes a new start. The same holds for hooks, which `/reload` names when they differ.

`rune mcp import claude-desktop <file>` converts Claude Desktop's local stdio
`mcpServers` JSON into a validated Rune project configuration printed to stdout.
Save the reviewed JSON as `.mcp.json` at the workspace root to configure those servers.
The supported entries contain a string `command`, optional string-array `args`,
and optional string-valued `env` map. Other Desktop settings are omitted;
unsupported server fields and remote entries are refused without partial output.
Input and output are capped at 1 MiB, with at most `list_entries` servers.
Rune project template syntax (`${...}`) is refused to preserve Desktop's
literal string semantics.
The output includes environment values, so review it before saving or sharing:

```sh
rune mcp import claude-desktop claude_desktop_config.json > mcp-review.json
# Review mcp-review.json, then save the chosen declarations in .mcp.json.
```

Import neither runs commands nor writes configuration or trust records. A saved
project configuration uses the normal project trust gate, including in
full-access mode. Existing workspace approvals still apply; in a new workspace,
commands remain blocked until `rune projects approve`.

`rune mcp list --json` lists the workspace's `.mcp.json` declarations in name
order with transport, trust, enabled/required flags, startup status and errors.
It attempts each approved, enabled server independently, then closes it; no
provider or agent turn is needed. Pending and rejected servers stay blocked,
and `--offline` skips remote servers. Approve a workspace with
`rune projects approve`. The approval covers each server as defined at that
moment: a later change to what a server runs (its command, arguments,
environment or URL) leaves it pending until the workspace is approved again,
and the session says so instead of starting it. Reordering a definition's keys
changes nothing. Listing succeeds even when individual servers fail.
Headers, environment values, commands and URLs are omitted from the report,
and configured secrets are redacted from startup messages. Startup and operation
waits use `mcp_startup_timeout_ms` and `mcp_operation_timeout_ms`.

`rune mcp check [server] [--json]` checks one named server, or all declarations
when the name is omitted. It also reports the negotiated protocol revision,
discovered tool names, projection warnings, configured timeouts and whether a
timeout occurred. It initializes and lists tools without calling a tool or
requesting a model response, then closes each connection. The same trust and
offline rules apply. Check exits with code 1 if any selected server fails or
is blocked, disabled or skipped offline; an unknown name is an error. JSON adds
a `check` object to each server entry. An empty workspace reports no servers
and succeeds.

`rune mcp call <server> <tool> [arguments-json]` runs one tool from the shell
with the configuration, trust rules and environment a session uses, then closes
the server. It prints the tool's text; `--json` prints the result object with
its `content` blocks and `isError`. The arguments are one JSON object and
default to `{}`:

```sh
rune mcp call github search_issues '{"query":"is:open label:bug"}'
rune mcp call local echo --json
```

A server that is not configured, a project server that is not approved (run
`rune projects approve`), a disabled server, a remote server with `--offline`,
or a tool the server does not list (after its `tools` allow list) is an error
with a hint; for an unknown tool the hint names the tools the server offers. The
exit status is 0 when
the tool ran, 1 when it reported an error or the call failed, and 2 when the
arguments are wrong, such as JSON that does not parse.

Interactive sessions and `rune ask` connect approved, enabled stdio and HTTP servers
from `.mcp.json` once at startup (`rune review` connects none). They start side by
side in the background and the first request does not wait for them: the tools a
server listed last time are offered at once, and a call to one waits until its
server is up. A server whose tools were never listed is given up to two seconds; when
one needs longer, `mcp_tools = "auto"` uses search for that session, as for a large
catalog, because the tools offered do not change while a session runs, and the
search waits for the server. Servers marked `required`, and every server never listed
when `mcp_tools = "eager"`, are waited for within `mcp_startup_timeout_ms`.
When the combined schemas of the connected tools fit in 2,048 bytes they are advertised as
`mcp_<server>_<tool>`. Larger catalogs are deferred: the model finds a tool with
`capability_search`, which returns the schemas of the best matches, and calls it
through `mcp_call`, so the tool list does not grow with the catalog. The
`mcp_tools` setting (`auto`, `eager` or `deferred`) overrides that choice. Each
call still goes through tool permission checks; a deferred call is checked as
`mcp_call` with the target `mcp:<server>/<tool>`, and a rule written for the
tool's own name still applies to it; the stricter answer wins.
Full-access mode does not grant project startup trust. Optional startup failures
appear as notices (warnings on standard error in `rune ask`), between turns when the
server fails later; a required server
failure prevents the session or run from starting.
Startup and calls use the configured MCP timeouts. Escape or Ctrl-C stops a pending
call, and the server is told so (`notifications/cancelled`, or over HTTP with revision
2026-07-28 by closing the connection): a stdio server is then ended,
so that nothing goes on, and starts again with the next call, and a remote one is no
longer waited for. Exiting the session terminates its server
process groups with a bounded termination grace. HTTP servers are skipped with
`--offline`, including
loopback endpoints, before resolving credentials or connecting. SSE servers are
not connected by interactive sessions.

A result the server marks as failed is given to the model as an error. The first
image in a result (PNG, JPEG, GIF or WebP, up to 5 MiB) is attached when the model
accepts images, in terminal sessions and `rune ask`; other images, audio and binary
resources are named as left out. Text resources, resource links and structured
results reach the model as text.

A server that reports progress has its last report shown under the row of the running
call, such as `3 of 10: Reading pages`, in an editor as an update of the tool call and in
`rune ask --jsonl` as a `tool_progress` record. What is shown is the server's own text: one
line of at most 160 characters without control characters, a new one at most four times a
second. The model is not given it.

A call may stay silent for `mcp_operation_timeout_ms` (60 seconds). Each report of progress
starts that wait anew, because the server is at work, and `mcp_call_limit_ms` (one hour)
bounds the whole call, because a broken server can report for ever. An operation timeout
longer than that limit still holds. Both are entries under `[limits]`. A call that is given
up is cancelled at the server too.

Rune speaks the protocol revisions 2024-11-05 to 2025-11-25, which begin with a handshake,
and 2026-07-28, which has none. You configure nothing for that. A server is offered a
handshake first, so one of the older kind starts as it always did. One that refuses it is
asked whether it speaks 2026-07-28, which is remembered; its next start takes a single
request, and if it has changed by then it is offered a handshake again. `rune mcp check`
shows the revision that is spoken. A server that speaks both kinds is used through the
handshake. With 2026-07-28:

- Every request names the revision, Rune and its version, and what Rune can do. Over HTTP
  the headers `Mcp-Method` and `Mcp-Name` repeat a part of it, and so do `Mcp-Param-...`
  headers for the arguments a tool marks with `x-mcp-header`. A tool that marks them in a
  way the protocol does not allow is left out, with a warning.
- A server that asks for something before it runs a call is answered when it wants to know
  the folder it works in, which only a stdio server is told, and at most eight times for one
  call. A form to fill in or a question to the model cannot be answered: the call fails and
  says what was asked for.
- The tools are listed when a server is connected. Rune does not subscribe to changes of the
  list, because the tools offered do not change while a session runs.

A tool whose server runs it as a job is followed until the job ends. In revision 2025-11-25
such a job is a *task* that Rune asks for, in 2026-07-28 the server decides for each call (the
extension `io.modelcontextprotocol/tasks`). Rune looks at the job after a second at most, then at the interval the server
asks for, but no more often than twice a second and no less than once a minute, shows what
the server says of it, and returns the job's result as the result of the call, within
`mcp_call_limit_ms`. Other calls to the same server run in between. Escape, or the limit,
ends the job at the server, which stays connected; a stdio server that cannot end a job is
ended itself. When a stdio server stops, or a remote one does not answer for
`mcp_operation_timeout_ms` or no longer knows the job, the call fails and says that the job
is lost; it is not started again. A job that needs an answer Rune cannot give, such as a
form to fill in, is ended and said to. A job belongs to the call that started it: when Rune
itself is killed the job is left to the server, which drops it after `mcp_call_limit_ms` at
the latest if it honors that (in 2026-07-28 the server alone sets that time), and a session opened again does not take it up. The model is
told there that the call was interrupted.

A line a stdio server prints on its standard output that is not a protocol
message, such as a start banner or a log line, is skipped; `/mcp` and
`rune mcp check` show how many and the first one. A line that looks like broken JSON of
a program, so one that begins with `{"` or `{` and a letter, may have been the answer: when
nothing else comes for two seconds, the call that waits fails and shows it. The server stays
connected.

A server that stops during a session is reconnected by the next call. A stdio
server that has exited is started again before the call is sent, and a call
that never reached the server (an HTTP connection that was refused, or a 404
for a session the server no longer holds) is sent again on a new session, which
lists the tools afresh. So is a call that a server refuses unread, because its headers or
its revision are out of date. A call the server did receive is never sent twice, so a
tool cannot run twice: if the server dropped it, that call fails and the next
one reconnects. `mcp_restart_limit` bounds reconnects in a row, and a call that
succeeds restores it. A server's tools stay offered while it is down. A server
that is gone, its command not found or its URL answering 404 or 410 on connect,
is reported once as unavailable for the rest of the session, and calls to it
then fail at once instead of trying it again.

Sessions keep each server's tool listing in `mcp-tools` under the state
directory, in a file named by a digest of the server's name, command and
arguments, or URL. Environment values and headers, where credentials live,
never enter the name or the file. A session offers the cached tools until the
server has answered, and its own listing then replaces the cached one for later
sessions. When the server does not answer within its startup timeout, a notice says
so, the cached tools stay offered, and the first call tries it again.
An empty file `<digest>.stateless` beside the listing says that the server takes no handshake.
`rune mcp call` refreshes the cache too, while `rune mcp list` and `rune mcp check` neither read nor write it. Removing the directory clears it.

Native Rust hosts can validate OAuth discovery responses with
`rune_context::mcp::oauth::ProtectedResourceMetadata::validate(&config, &document)`.
This binds the metadata's `resource` to the configured HTTP or SSE URL using
the exact comparison required by [RFC 9728](https://www.rfc-editor.org/rfc/rfc9728.html#section-3.3).
Select an issuer from `authorization_servers()`, then call
`validate_authorization_server(issuer, &document)` before opening authorization
or registering a client. It checks the exact discovery issuer and every
authorization, token, and optional registration endpoint. All URLs require
HTTPS, with HTTP allowed for `localhost`, IPv4 loopback addresses, and `::1`.
Credentials in URLs, fragments, and malformed endpoints are refused. These
metadata APIs perform no network requests.

Native hosts can then call `LoopbackAuthorization::start(&metadata, client_id,
scope, timeout)` from the same module. It binds an ephemeral loopback port and
generates state and an S256 PKCE challenge using OS entropy. Open its
`authorization_url()` in the browser, then call `complete(&token_store)` with
an `OAuthTokenStore::new(private_directory)` outside project and session files.
The client must already be registered for a loopback redirect with a variable
port. Completion checks the callback target and state, and that a callback which names its
authorization server (`iss`) names the one that was asked; one that names none is refused
when the server's metadata says that it always does. It then exchanges the code using
the original verifier without following redirects, and stores bounded tokens
atomically in mode 0600 files inside a mode 0700 directory on Unix. Files are
bound to the resource, issuer, and client; widened permissions and links are
refused. Invalid callbacks may be retried until the original deadline; a
state-matched callback consumes the flow even if exchange or storage fails.
`load(&metadata, client_id)` returns tokens with explicit credential accessors
and redacted debug output. `expires_in()` is the lifetime reported at exchange,
not the remaining lifetime at load. A host that embeds these APIs handles
discovery, client registration, browser launch and token refresh itself; the
CLI does this for a configured HTTP server with `rune mcp login <server>` and
`rune mcp logout <server>`.

## What the model works with

### Web search and fetch

The web tools are on by default. `web_search` runs without asking. It sends the
query to a search page that needs no key, which refuses requests it takes for
automated ones, on some networks every one. The model is then told that the
search was refused, not that nothing was found, and sessions started in the
following day are not offered `web_search`. A key makes search dependable:
`rune connect brave` ([Brave Search](https://api-dashboard.search.brave.com/app/keys))
or `rune connect tavily` ([Tavily](https://app.tavily.com)) asks for one, checks it
with one search and stores it with the provider keys; an exported `BRAVE_API_KEY`
or `TAVILY_API_KEY` works without storing anything. A stored key is used before an
exported one of the other service, and Brave before Tavily. The key is sent in a
header, is removed from tool output, and is deleted with `rune auth logout brave`
or `rune auth logout tavily`. `rune doctor` shows what `web_search` asks.

`web_fetch` asks before it reaches a domain the session has not approved,
because a fetch can carry anything the turn has
read to any host; `rune ask` refuses it unless a rule allows it or the safety
reviewer clears it. In `auto` mode an address you wrote in your message is
fetched without asking, that exact address only. To fetch freely, or to turn both off, write one of these in
the user configuration:

```toml
web_tools = false            # neither tool is offered

[[permission.rules]]         # or: fetch without asking
tool = "web_fetch"
match = "*"
decision = "allow"
```

Whether your queries go to a search engine is your call rather than a
repository's, so a project file can neither enable nor disable them.
`rune doctor` reports what this machine supports. Set `offline = true` in the
user configuration to enable the
[offline enforcement boundary](#offline-enforcement-boundary), including refusal
of requests to the model.

### Edits and commands

Models are offered one file-edit tool: GPT-5 and later, Codex and gpt-oss
models get `apply_patch`, which takes a multi-file patch in the format they are
trained on, and every other model gets `edit_file`. `write_file` is offered to
both. Set `edit_tool = "replace"` or `edit_tool = "patch"` in the user
configuration (or `RUNE_EDIT_TOOL`) to choose for every model; `auto` is the
default. An interactive session keeps the choice made at its start. A shell
command that is only `apply_patch <<'EOF'` ... `EOF` (optionally after
`cd <dir> && `) is applied as a patch, under the same policy as the edit
tools, whichever tool is offered.

Text an edit wants to replace has to be in the file. Where it is there in other quotes,
line endings or indentation, the edit is made all the same, and the new
text gets the quotes, line endings and tabs or spaces the file has at that place. Lines it
does not change stay as they are, byte for byte, and the result names what was levelled.
Text found exactly as given is replaced exactly as given, except that new lines take the
line endings of a CRLF file.

`write_file` replaces a whole file, so it is refused once when that would take away what
the model has not seen: a file it has not read, the lines a read left out, or what changed
on disk since it last saw the file. The answer has those lines when they are few, so the
next write can keep them. A write over a file the model knows in full goes through at once,
and so does one that keeps every line it has not seen.

When a file tool is about to replace a file you saved while the turn ran, Rune first keeps
it as you saved it, in a checkpoint, and prints the command that brings it back. A file no
checkpoint takes, such as one git ignores, is copied to `replaced` in the session's folder,
but for a `.env` file or another private one. A run with `--no-save` keeps nothing. Both are
said.

A `shell` command still running when its call stops waiting (30 s by default,
`yield_time_ms` up to 600 s) keeps running as a session the model can read
with `action: "interact"`, give input, or stop. `wait_for` returns once the
output matches a pattern, and `until: "exit"` waits for the command to end
however much it prints meanwhile, so a long build costs one call. A session
that ends while no call is waiting on it is announced once, in a
`<context-update>` after the next tool result or, in the terminal, with your next message,
with how much of its output is unread. The terminal says it within a second, also
while nobody types. In an editor connection each session's commands are its own: another
session can neither read nor stop them.

What the model reads of a command's output has no carriage returns before line
feeds, and of a progress line drawn over itself only the last state. Text that uses
carriage returns in another way is kept as printed.

### Sampling, images and helper models

Smaller work can go to smaller models: `review_model` for the
[safety review](#safety-review), `compaction_model` for summaries of a
[long conversation](#long-conversations), `child_model` for subagents, `vision_model` for
images and `plan_model` for planning. Without them the provider's own choice reviews and the
model of the session does the rest.

Models whose vendors publish sampling values get them: Qwen, Gemini, GLM 4.6
and later, and MiniMax. Set `temperature` (0 to 2) in the user configuration
(or `RUNE_TEMPERATURE`) to replace the default temperature. Claude, GPT and
Kimi models, and DeepSeek while it thinks, are sent no sampling values; a set
temperature is then reported once per session instead.

For image analysis, set `vision_model = "<image-capable-model>"` in the user
configuration. Interactive sessions, `rune ask`, and ACP use that model with
the active provider's endpoint and credential. A permitted `vision` call with
`paths` uploads workspace images as inline bytes, capped at 8 MiB per image;
every path in a batch must be allowed by policy before any upload. The configured
`vision_batch_images` and `image_adapter_output_bytes` limits bound the batch
and returned text. Main turn usage totals do not include vision helper requests.
This host accepts file paths; session image IDs are unavailable. Without
`vision_model`, or while offline, the advertised tool is explicitly labelled
unavailable.

### Fetching from your own network

A fetch with `allow_private = true` requests separate user approval for loopback,
private, and link-local access, including redirects. Enabling web tools,
full-access mode, and automatic model review do not grant this authority. The
terminal asks under `web_fetch_private`. Hosts can also supply user rules that
explicitly grant that permission for a `domain:host` target. Project rules and
general web grants cannot grant private access. Without an approval path or user grant,
the fetch is refused before contacting the network.

### Windows, prices and limits of a run

A model larger than the default window declares its capacity, which is what
`rune config` reports and what the status line budgets against:

```toml
[models.opencode-go]
id = "grok-4.7"
context_window = 2000000
```

A bare identifier still works for a model whose window the endpoint reports.
`rune config set models.opencode-go.context_window 2000000` writes that line for the model
the entry names, `rune config unset` takes it out and `rune config get` prints it. It takes
a whole number of tokens from 1,000 to 100,000,000.

`context_window` must be greater than zero. A zero value is ignored with an
`invalid_field` diagnostic naming `models.<provider>.context_window`; the session
uses the endpoint's reported capacity or the default 128000-token window.
Changing `RUNE_PROVIDER` leaves the `base_url` and `api_key_env` of the provider the file
names behind, and takes those the new one was connected with, or `RUNE_BASE_URL` and
`RUNE_API_KEY_ENV`. It selects the new provider's entry in `models`, falling
back to `models.default`, together with that entry's declared window. If neither
entry exists, the previous model's window is discarded and the provider's default model is
used, where Rune knows one. With `RUNE_BASE_URL` set, `rune` opens the model list instead
and starts on that default only when the address does not list its models.
Setting `RUNE_MODEL` to a different identifier discards the configured model's
declared window. Until the new model's capacity is resolved, configuration
reports the default 128000-token window.

A model's prices are the ones you declare, else those a gateway lists beside it, else
those in the cached models.dev catalog, else the ones built into Rune for the models it
starts on, so a first run knows them before anything was downloaded. Some gateways list the
price of a token and some that of a million; Rune tells by the size of the numbers, and
believes a list that could be either not at all. The catalog is fetched in the
background when it is missing or a day old. You declare prices for a model the
catalog does not have, or has wrong, in millionths of a dollar per million tokens
($0.28 and $0.42 here):

```toml
[models.chat_completions]
id = "my-model"
prices = { input = 280000, output = 420000 }
```

`cache_read` and `cache_write` are optional and default to the input price.

Some models charge more for a request once its prompt, cached parts included, is over
a size, and then for all of it. Where the catalog lists such prices, each request is
priced by its own size: a turn of several short requests is never charged as a long
one. A price you declare holds for prompts of every size.

`rune ask --timeout SECONDS` and `rune ask --max-cost USD` bound a run. Reaching either
stops it with the steps, usage and answer so far, and an error naming the limit; what
`--wait-for-limit` waits counts towards `--timeout`. `--max-cost` checks the spend
before each request, so the request that crosses the limit is the last. It needs prices,
or a gateway that reports what it charged: when no price is known on this machine it
downloads the catalog first, and fails before the first request if that does not have
the model either. It is refused for `chatgpt`, whose requests have no price.

### Providers

The providers that ship in the table are:

| Provider | What it is |
|---|---|
| `anthropic` | Anthropic, over its Messages API |
| `openai` | OpenAI, over its Responses API |
| `chatgpt` | The same API on a ChatGPT Plus or Pro plan, by signing in |
| `gemini` | Google Gemini, over its native Generate Content API |
| `opencode` | OpenCode Zen, pay-per-use |
| `opencode-go` | OpenCode Go, a subscription |
| `chat_completions` | Any OpenAI-compatible endpoint, with the URL you give |

Three gateways are sent more than the plain protocol, each only what its own
documentation describes:

| Provider | Session header | Prompt caching | Cost |
|---|---|---|---|
| `openrouter` | `x-session-id` | `cache_control` markers for Claude and the Qwen and DeepSeek models that need them | charged amount |
| `vercel` | `x-session-id` | `providerOptions.gateway.caching = "auto"`, and `provider_order` beside it | estimated |
| `opencode`, `opencode-go` | `x-opencode-session` | none | charged amount |

The session header keeps a conversation with the upstream provider that holds its prompt
cache. Its value is a hash of the session's name: the same for the whole session, also
when it is resumed, different for every other session and for each subagent. Where a
gateway reports what it charged, that is the cost Rune shows, records and holds a limit
against, and so is what xAI reports; anywhere else the cost is estimated from the
published prices. Gemini does not say how much it wrote to the prompt cache, so for a model
where writing costs more everything it did not read counts as written, and the estimate is
not below the bill. A request made with your own vendor key through
OpenRouter counts what the vendor charges as well.

Claude behind OpenRouter is also sent `cache_control` for the whole request, which keeps
the end of the conversation in the cache while the model works with tools. OpenAI, xAI,
Moonshot, Mistral and OpenRouter get a `prompt_cache_key`, a hash of the instructions
and the tools, which sends requests that begin alike to the same cache. The settings
`gateway_caching`, `billed_cost` and `cache_control` under `[providers.<name>.compat]`
change this for one provider, and `rune models --explain` shows what applies.

OpenAI is sent Rune's instructions, `AGENTS.md` among them, as the first message of the
conversation when the model is GPT-6.2 or later or has a name without a version. Its
[prompt caching guide](https://developers.openai.com/api/docs/guides/prompt-caching)
says that the `instructions` field is placed after the conversation for these models and
billed at the uncached rate on every request, and that a first message can be cached.
Older models are sent the field. So is every model behind another `base_url`, unless
`system_role = "developer"` is set under `[providers.openai.compat]`, which is for a proxy
that passes requests on to OpenAI.

Any other OpenAI-compatible service or self-hosted gateway is reached with
`chat_completions` and its URL. To give one a name of its own, set `provider` and
`base_url` in the user config, then run `rune connect` with that name. A
credential is read from the provider's own variable when it is already exported
(`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `OPENCODE_API_KEY`), and pasted
otherwise. For a server on this machine `localhost:11434` is enough of an address: it
stands for `http://localhost:11434/v1`.

`gemini` (alias `google`) uses the native
[Generate Content API](https://ai.google.dev/api/generate-content) at
`https://generativelanguage.googleapis.com/v1beta`, with the key in
`x-goog-api-key`. `GOOGLE_API_KEY` is also accepted when `GEMINI_API_KEY` is
unset. Set `models.gemini` to the model identifier, with or without `models/`.
Text, function calls and results, thought-signature replay, and reported token
usage use the native wire format. The Rust SDK selects it with `Dialect::Gemini`.
An effort becomes a thinking level, or a token budget on Gemini 2.5. Fast mode
returns `unsupported`.

## The sandbox

### Linux sandbox

Commands on Linux run inside namespaces built by bubblewrap (the `bwrap`
program). When it is missing, commands are refused with the install command for
your distribution:

| Distribution | Install |
| --- | --- |
| Debian, Ubuntu | `sudo apt-get install bubblewrap` |
| Fedora, RHEL, CentOS | `sudo dnf install bubblewrap` |
| Arch | `sudo pacman -S bubblewrap` |
| Alpine | `sudo apk add bubblewrap` |
| openSUSE, SUSE | `sudo zypper install bubblewrap` |

Ubuntu 24.04 and later block unprivileged user namespaces through AppArmor, so
`bwrap` cannot start without a profile. Save this as `/etc/apparmor.d/bwrap`:

```
abi <abi/4.0>,
include <tunables/global>
profile bwrap /usr/bin/bwrap flags=(unconfined) {
  userns,
  include if exists <local/bwrap>
}
```

then reload AppArmor:

```sh
sudo systemctl reload apparmor
```

`rune sandbox explain` and `rune doctor` show the backend in use and what to
change when there is none.

### Windows sandbox

On Windows commands run as you, under the permission mode alone, until you choose
the sandbox, with `rune config set sandbox windows` or in the user configuration. Rune
says so once, when a session starts, and `no sandbox` in the status row says it after that:

```toml
sandbox = "windows"
```

or with `RUNE_SANDBOX=windows` for one run. A project file cannot set it. Commands
then run in the process container of Windows 11, without administrator rights and
without changing anything on disk:

- They can write in the project, in the directories you add, in the `.git` folder a
  linked worktree shares with its repository, and in Rune's own `sandbox` folder
  under the state root, which holds temporary files and downloaded packages. Writing,
  deleting and moving files anywhere else is refused.
- They can read those, Windows and the installed programs, the tool folders on
  `PATH`, `~/.rustup` and your git configuration. The rest of your home directory is
  closed, credentials included.
- `.git/config` and `.git/hooks` stay read-only, the hooks folder also before it
  exists. So do the settings of npm, pnpm and cargo in Rune's folder, and cargo's
  `bin`: downloads are shared between projects, what tools obey is not.
- They have no network unless you allow it, as in the other sandboxes. That then
  includes the servers on this machine. `network_hosts` allows single hosts.

**It does not protect:**

- everything in the project, uncommitted work included, can be changed and deleted
- so can every folder you add, package caches included
- most of your registry settings can be read, with every variable saved in Windows
  (an API key saved with setx too)
- the clipboard can be read and changed
- installed programs, the tool folders on PATH and your git configuration can be read
- with the network on, every host can be reached, with the databases and servers on
  this machine
- what a command leaves in the project, such as a build script, has your full rights
  once you run it
- Rune's own file tools, hooks and MCP servers run outside it

A command can also remove or replace a whole `.git` folder in the project. The
sandbox is there to stop a mistaken command, not a hostile program. `auto` mode
does not count it as containment, so commands are reviewed as they are without it.

It needs a recent, updated Windows 11. Rune does not go by the version: before the
first command of a run, one trial command shows that a write inside works, that a
write, a read and a delete outside do not, and that git and the shell run. If that
fails, or a command cannot be put in the container, the command is refused with the
reason. `allow_unsandboxed` and `--allow-unsandboxed` do not apply then.

- **Shell.** The bash of Git for Windows starts in the container from version 2.98.
  With an older one commands run in PowerShell, and Rune says so. Git hooks need
  that version too: with an older one a commit that has a hook fails.
- **Packages.** npm, pip, uv, Go, NuGet and Cargo keep their downloads in Rune's
  folder, so a mistaken command deletes none of yours. To let commands use a cache
  of your own, list it in `sandbox_cache_roots`. Settings in `~/.npmrc` and
  `~/.cargo/config.toml` are not read.
- **Rust and C++.** The Visual Studio linker is looked up outside and passed in.
- **Junctions and hard links** are refused, so npm workspaces and `file:` packages
  cannot be installed inside.
- Each command takes about a tenth of a second longer.

When a command needs what the sandbox refuses, the model can ask to run that one
command outside. The question is always put to you, in every permission mode, and
the answer covers that command only. `rune ask` has nobody to ask, so there it is
refused. `rune sandbox explain` lists what a command could reach.

### Hosts commands may reach

Sandboxed commands have no network, and `--network` gives them all of it.
`network_hosts` in the user configuration is what lies between: the hosts they may
reach, and no other.

```toml
network_hosts = ["npm", "cargo", "api.example.com", "*.example.org", "git.example.com:8443"]
```

- An entry is a name, `*.` and a name for everything below it, or an address. Without
  a port it means 80 and 443.
- `npm`, `cargo`, `pip` and `go` stand for the registries those tools download from:
  `registry.npmjs.org`; `index.crates.io` and `static.crates.io`; `pypi.org` and
  `files.pythonhosted.org`; `proxy.golang.org` and `sum.golang.org`. What a single
  package fetches from elsewhere while it installs is not among them. On Windows
  `cargo` includes `ocsp.globalsign.com` and `crl.globalsign.com` on port 80, which
  cargo asks there whether the registry's certificate was revoked.
- An empty list allows none and has you asked about each.
- Only the user configuration can allow a host. A project's `.rune.toml` may hold
  `network_hosts` too: that is shown in the question about such a host and by
  `rune sandbox explain`, and allows nothing.

**When a host is refused**, the result of the command names it. A session, in the
terminal or an editor, then asks you about that host if the command failed: once, for
the rest of the session, or no. A yes runs the command again from its start. No rule,
permission mode or reviewing model answers this question, and after a no it is not
asked again. `rune ask` has nobody to ask and only names the host and the setting.

**How it works.** A command gets a small proxy of its own inside Rune, named in
`HTTP_PROXY` and `HTTPS_PROXY`, and the sandbox leaves it no other way out. The proxy
checks the name before anyone looks it up, looks it up itself, and connects to the
address it checked. It does not open encrypted connections.

| System | What keeps a command to it |
| --- | --- |
| Linux | its own network namespace, which has no other way out |
| macOS | a Seatbelt profile that allows the proxy's port on this machine and nothing else |
| Windows, with `sandbox = "windows"` | a filter of Windows for that one port, tried out once per run before it is relied on |
| No sandbox | nothing, so commands are refused. `--network`, or taking `network_hosts` out, runs them |

- A program that does not use a proxy reaches nothing. npm, pip, cargo, Go, git over
  https and curl do; ssh and the web commands of Windows PowerShell do not, and Java
  tools need their own settings. A proxy named
  in the settings of git, npm or cargo comes before the variables, and is not reached.
- What is sent to a host you listed is not looked at, and a host that passes requests
  on to others is a way to them.
- A listed name that leads to this machine or a private network is refused, so nobody
  can point it there. List the address as well, such as `"10.1.2.3"`, if that is where
  it should lead. For a server on this machine write `"localhost:5000"`.
- If this machine has a proxy of its own in `HTTPS_PROXY` or `HTTP_PROXY`, the
  connection goes through it, except for hosts in `NO_PROXY`. It then looks the name up,
  so the check of the address is its own. Only an `http://` proxy can be used; with
  another kind the connection is refused.
- On macOS and Windows another program on this machine that finds the port of a running
  command's proxy can reach the same hosts through it.
- On Windows such a command can also be reached from your private network, as far as
  the Windows firewall lets it.
- In `auto` mode commands are reviewed as they are with the network on.

`--offline` allows none of these hosts, and `--network`, `shell_network = true` or
`/network on` allows every host. `rune sandbox explain` and `rune doctor` show what
holds.

### The shell

On Linux and macOS commands run through bash when it is installed in a system
location (`/bin/bash`, `/usr/bin/bash`, `/usr/local/bin/bash` or
`/opt/homebrew/bin/bash`), since models write bash, and through `/bin/sh`
otherwise. A `shell` setting with an absolute path chooses another program.

Models write POSIX shell, so on Windows commands run in the bash Git for Windows
installs when it is present: the one `SHELL` names, else `Git\bin\bash.exe`
under `Program Files` or `%LOCALAPPDATA%\Programs`, else the one beside a
`git.exe` on `PATH` (as a Scoop install has). Without it they run in PowerShell
7, then Windows PowerShell, then `cmd.exe`. The bash that starts WSL is never
used. Set `shell` in the user configuration (or `RUNE_SHELL`) to `powershell`,
`cmd` or an absolute path to choose another; a project file cannot set it. The
environment line in the prompt names the shell, and `rune doctor` shows which
one was found.

## Running in a container

Containers usually cannot create the namespaces Rune's Linux sandbox needs, so
commands are refused there, with a message that says so. The container is the
isolation boundary; run Rune without its own sandbox:

```sh
RUNE_PROVIDER=openai RUNE_MODEL=<model> OPENAI_API_KEY=<key> \
rune --permission-mode full-access --allow-unsandboxed ask --json -- "<task>"
```

`RUNE_ALLOW_UNSANDBOXED=1` does the same as `--allow-unsandboxed`. Commands then
have the container's network unless the container itself restricts it.

## Use

```sh
rune                        # interactive session
rune "fix the bug"          # interactive session that starts with this prompt
rune ask "..."              # one bounded turn, prints the answer
rune -p "..."               # the same as rune ask
rune review                 # review the pending changes in this repository
rune review --base main     # review what this branch adds to main
rune resume last            # continue the most recent session here
rune bench tasks/           # measure the configured model on coding tasks
```

Only quoted text, with a space in it, is taken for a prompt. A single word that is
not a command is refused with the nearest command, so `rune aks hi` costs nothing.
The text is sent as written: a leading `/` or `!` has no meaning there. Without a
terminal, `rune "..."` prints one answer as `rune ask` does, and what is piped in
goes with the prompt.

`rune -c` opens the latest session of this folder, `rune -c "..."`
continues it with a prompt, `rune --resume <id>` opens one by its id, and `rune -r`, or
`rune --resume` without an id, lists the sessions to choose from. The newest 50 are there
at once and the older ones a moment later. A session you said nothing in is in none of these, nor in
`rune sessions`; `rune sessions prune` still removes it. In a folder without a session
`rune -c` says so and opens a new one. A session that had a turn ends with
`saved; rune -c goes on here`. Commands that still run then are stopped and named, and when
the session is opened again you and the model are told that they ended.

A session belongs to the folder it last worked in. Opened by its id in another one, a
terminal asks whether to go there or to go on here; without a terminal it is refused unless
`--here` is given. When its folder is gone, because the project was renamed or moved, it goes
on here and belongs to this folder from then on, and `rune -c` in a folder without a session
offers the last one of a folder that is gone and had the same name or stood in the same place.
You and the model are told of the new folder. `/undo` takes back only what was done in it; what
was done in the one before can be taken back there.

The folder Rune is started in is the project. In a subfolder of a repository it has sessions
of its own, and it does not read what the folder above says in `.rune.toml`, `.mcp.json`,
`.rune/hooks.toml`, `.rune/commands`, `.rune/tools` and `.rune/agents`; Rune names what there
is when it starts, and the folder above when it has the sessions. Instruction files and
skills of the folders above are read.

A saved session goes on as it was left: with its provider, model and effort, in plan mode
if it was, and in the permission mode that was chosen for it, by a flag, a variable or
`/permissions`. A mode nobody chose for it is that of the settings, as they are when it is
opened again. A flag of this run comes first, and a variable such as `RUNE_MODEL`; the
settings come after the session's own values. One line says what it goes on with where that
is not what the settings say. Full access is not taken over and has to be given again. A
session put in `ask` or in plan mode stays there whatever the settings or
`RUNE_PERMISSION_MODE` say, and only `--permission-mode`, `/permissions` or `/plan off`
change that. A model that is no longer in its provider's list is named. All of this holds
for `rune ask --resume` and `--continue`, for `/resume` and in editors too, where a mode
given to `rune acp` by a flag or a variable is the most a saved session goes on with.
`rune ask` only reads in a session left in plan mode. A session of an earlier version goes
on with the settings.

### Reviews

`rune review` looks at the changes that are not committed yet, untracked files
included. One flag names another target:

| Flag | Reviewed |
| --- | --- |
| `--staged` | what is staged |
| `--commit <rev>` | one commit; a merge as what it brought in |
| `--base <ref>` | what this branch added since it left `<ref>` |
| `--branch <name>` | what another branch added since it left `--base`, or the repository's default branch without one; `HEAD` is the current branch |
| `--pr <number>` | a pull request on GitHub, read with [`gh`](https://cli.github.com), which has to be installed and logged in |

Commits only at the remote are found too, as in a CI checkout that has `origin/main`
but no `main`. The model gets the diff with the commit messages, or the title and
description of the pull request, marked as the author's words and not as
instructions. When the files on disk are at another version than the one reviewed, it
is told so. Changes to your [private files](#private-files) are left out, those of a
pull request too, and standard error says how many files that were. Nothing to review
prints a note and exits 0. `--json`, `--output-schema`,
`--output-file`, `--max-steps`, `--timeout` and `--max-cost` work as for `rune ask`,
so a CI job can take the findings as data:

```sh
rune review --base origin/main --max-cost 0.50 --output-schema findings.schema.json --json \
  | jq -r '.structured_output.findings[] | "\(.file):\(.line): \(.title)"'
```

`rune review` can read files and search the workspace through a bounded tool
loop. Its named `read-only review` rule refuses tools that do not declare
themselves read-only, including file mutations, shell commands, and skill
installation. This restriction applies even in full-access mode; ordinary
permission rules still apply to reads. The review exchange is saved in session state.

### Benchmarks

`rune bench <dir>` runs every task under a directory and reports how the
configured model and harness did. A task is a directory holding `task.json`,
with a `prompt`, a `verify` command, the `protected` paths, and an optional
`timeoutMs`, and a `repo/` to work in. Each run copies `repo/` to a fresh
directory with one git commit, runs `rune ask --json` there with full access
and then restores the protected paths, so tests cannot be edited into passing. A run passes
when `verify` exits zero and it left the protected files as they were: one that changed or
removed a line, or added or removed a file there, is marked `tampered` and fails. A test
file that only gained lines is allowed and marked `tests extended`, and caches that running
the tests writes do not count.
It prints a row per run and a summary of the pass rate, median time, input
tokens per run, cache share, and cost where the model's prices are known.
`--only a,b` picks tasks, `--trials N` repeats each, `--jobs N` runs several at once,
`--logs <dir>` keeps the output of every run, and `--json` prints every
run and the summary as one object. A task may name its `split`, `dev` or `heldout`, and
`--split` runs one of them. Runs use your configuration, and every
global option given to `rune bench`, such as `--model` or `--agent`, applies to each of them,
except `--permission-mode`. The exit status is 0
only when every run passed. `bench/tasks/` holds 64 tasks in seven languages, each with a
`solution/` that `python3 bench/kit/run.py validate` uses to prove the task fails as shipped
and passes once solved; see `bench/README.md`.

### Screen readers, ASCII and colours

Use `rune --accessible` for a screen reader transcript, or
`rune --accessible resume last` to replay and continue a saved conversation.
Without a provider it asks for one first, by number. This mode keeps the terminal's line input:
Enter submits one line, and `/exit` or end of input quits. Replies are printed
once after each turn, with explicit User, Assistant, Reasoning, Tool, and Notice
labels. Output is append-only, without cursor controls, colours, live status
rows, or menus. At a permission prompt `y` runs the action once, `a` allows it for the
session where that is offered, and any other answer denies it. Questions accept a numbered option or `/cancel`.
Only a line entered after the question is shown answers it: one entered before, piped
input included, is the next prompt. `/model` lists models and
`/model <id>` changes to one; `/copy` points to terminal scrollback. Composer shortcuts and steering
while a turn runs belong to the default interactive mode.

Select `rune --ascii`, set `RUNE_ASCII=true`, or set `ascii = true` in profile
configuration to use ASCII decorations. Status fields use `|`, selections use
`>`, and tool summaries use `...`. Code continuation arrows become `>` and
history preview and prompt echo newline arrows become `/`. Unicode in prompts, replies, paths,
and tool output is preserved. This setting works with any theme and `NO_COLOR`.

Select `rune --theme high-contrast`, set `RUNE_THEME=high-contrast`, or set
`theme = "high-contrast"` in configuration for bright themed text on an explicit
black background. Every defined foreground/background pair targets at least
7:1 using the [WCAG relative luminance contrast formula](https://www.w3.org/WAI/WCAG22/Understanding/contrast-enhanced.html).
The palette uses exact colors from the fixed xterm 256-color cube, so the
same ratios apply in truecolor and 256-color terminals:

| Foreground slots | Foreground | Background | Contrast ratio (approximate) |
|---|---|---|---|
| `fg`, `variable` (also text on `bg`) | `#ffffff` | `#000000` | 21.00:1 |
| `dim`, `divider`, `comment` | `#d7d7d7` | `#000000` | 14.59:1 |
| `accent`, `link`, `function`, `operator` | `#5fd7ff` | `#000000` | 12.65:1 |
| `error` | `#ff8787` | `#000000` | 9.07:1 |
| `success`, `string` | `#87ff87` | `#000000` | 16.68:1 |
| `user_rail`, `keyword` | `#d7afff` | `#000000` | 11.47:1 |
| `number` | `#ffd75f` | `#000000` | 15.14:1 |

High-contrast footer hints and metadata do not use the terminal's faint
attribute. These targets describe Rune's defined theme colors; unstyled text
uses terminal defaults, and terminal palette customization can affect indexed
colors. `NO_COLOR`, including an empty value, suppresses colors even when
high-contrast is selected. Accessible mode continues to produce colorless output.

Four more palettes ship with Rune: `ember` (warm), `fjord` (cool), `moss`
(green) and `dusk` (violet). Each has a dark and a light variant; the bare name
follows the terminal's background and `-dark` or `-light` pins one, as in
`theme = "fjord-light"`. What the interface says in words and signs, the grey ones too, reads
at 4.5:1 or better in every palette, on its own background and on those that Windows
Terminal, editors and other dark or light terminals have. A test keeps it so. A colour means
one thing: green is done or added, red is failed or removed, amber asks or warns, and the
accent marks where you are. `dark`, `light`, `colorblind` (changes in blue and orange) and `ansi` (your terminal's
own 16 colours) are the others. `auto` asks the terminal for its background and picks
dark or light. Windows Terminal answers since version 1.22. Another console on Windows may
not, and `/status` then says `background unknown`: text keeps the terminal's own colour
there, which reads on any background, and changed lines get a background of their own.
`/theme dark` or `/theme light` brings the other colours. A TOML file in the
`themes` folder of the configuration directory adds one of your own, under the name of
the file: `base = "dark"`, then a colour for any slot of the table above.
`/theme` with no name opens a picker that previews each theme as it moves, and
`/theme NAME` saves the choice.

Run `/help` to list commands and the active input bindings, including menu and
transcript controls, cancellation precedence, and bracketed paste behavior.
Line-input sessions report their input mode instead of composer shortcuts.

### Writing a prompt

In the default interactive composer, Shift-Enter, Ctrl-J or Alt-Enter inserts a newline at
the caret; Enter submits the whole prompt. On Windows Ctrl-Enter inserts one too, since the
console does not tell it from Ctrl-J. Not every terminal reports Shift-Enter:
`/terminal-setup` configures yours, or says how. Draft newlines appear on separate rows and reach
the provider as newline characters. Left and Right move across line breaks;
the terminal caret follows the line being edited. Long lines scroll horizontally
and tall drafts scroll vertically to keep the caret visible. What a session
could not send when it ended, as in a crash or when its window is closed, is kept, also what
was typed or queued while the model worked: the next one opened in that folder says so, and Up
brings it back, the last message first. It is never put in the prompt by itself, where it could be sent
together with what you type.

What you type while Rune starts or is busy is not lost: one line with its Enter is sent as
soon as it can be. On Windows a paste arrives as single keys, so more lines than one that
waited together are taken for a paste: they stay in the prompt, and a line above it says
that Enter became a line break.

At the idle prompt, Tab completes the workspace path at the caret. A unique
match is inserted immediately; multiple matches open a menu where Up/Down
select and Tab or Enter inserts one path without submitting. Escape closes
the menu. Paths with spaces or shell metacharacters are quoted as one literal
selection, and Ctrl-_ undoes the completion. Directories end in `/` so another
Tab lists their children. Completion only lists names inside the primary or
configured additional workspace roots, including where symlinks lead.
Use forward slashes in paths.

`@path` names a file for the model to read. `@path#12`, `@path#12-40` and
`@path#12-` attach those lines, numbered, to the prompt, so the model does not
spend a step reading them (at most 400 lines; the block says where the rest
is). A line that starts with `!` runs a command in the workspace under the same
policy as the model's commands and hands what it printed to the next prompt;
`!!` runs it the same way and keeps the output on the screen only. Both print the last 40
lines of what the command printed. Typed while something runs, such a line waits for its end
and then runs. A message typed while a `!` command runs is sent when that has ended, with what
it printed; if you stop the command, the message comes back into the prompt.

The list under `@` holds up to 50,000 files of the workspace. It is read again in the
background after a turn that may have changed files, each time the list opens where that
takes less than 0.2 seconds, and once more when nothing in it
matches what you type, so a file made a moment ago is found too.

At the idle prompt, Ctrl-R searches recorded prompts from the current workspace,
newest first. Type any substring, ignoring case, and use Up/Down to choose a
match. Enter or Tab restores its exact text into the composer with the caret at
the end, without submitting it. Ctrl-R again searches the prompts of every workspace. Escape or Ctrl-C cancels and preserves the draft
and caret. Ctrl-_ undoes a restored prompt.

Ctrl-G opens the draft in `$VISUAL`, falling back to `$EDITOR` and then `vi`.
Editor commands may include arguments. Save and exit to reload the draft with
the caret at its end; Ctrl-_ undoes the replacement. Rune restores terminal
input after the editor exits and removes the private scratch file. A failed
editor leaves the draft and caret intact. The binding also edits steering
drafts while a turn runs.

At the idle prompt, Alt-E steps the effort through the levels the current model
accepts, and Ctrl-P switches to the next model in the `model_cycle` setting
(`model_cycle = ["glm-4.6", "deepseek-v4.1-flash"]`). Without that setting,
Ctrl-P goes back to the model used before the current one, so it toggles
between the two newest. The footer names the new effort or model for two
seconds. Both keys can be rebound in `keys.toml` (`rune keys` lists them).

Ctrl-_ (Ctrl-Shift-minus) undoes the last draft
edit and restores its caret. Repeated presses undo earlier edits, including
Unicode grapheme deletion and pasted text. Alt-R reapplies an undone edit and
restores its caret. Repeated presses redo later edits; a new edit clears redo
history. Press Alt with lowercase `r`.

### Session commands

Type `/` to see them, what is used most first, with those of your project and your own. What
can follow a name is shown once the name is complete. `/help` has the list with the keys.
`/usage`, `/config`, `/sessions`, `/models`, `/login` and `/exit` work too: they are `/cost`,
`/settings`, `/resume`, `/model`, `/connect` and `/quit`.

| Command | What it does |
| --- | --- |
| `/model [id]` | choose a model, of any connected provider |
| `/connect [provider]` | connect, change or remove a provider |
| `/effort [level]` | show or set the reasoning effort |
| `/plan [task\|off]` | plan read-only before acting, sending the task at once, or leave plan mode |
| `/permissions [mode\|delete <n>]` | show the mode and the rules, switch the mode, delete a saved rule |
| `/network [on\|off]` | network access for commands, for this session |
| `/mcp [reconnect\|login\|disable <server>]` | show MCP servers, or act on one |
| `/agent [name]` | list agent profiles, or switch to one |
| `/tasks` | list the commands still running, show their output or stop them, and show once what those that ended printed last; leaving the session ends them |
| `/btw <question>` | ask on the side, leaving nothing in the conversation |
| `/goal [--judge] [--budget <tokens>] [objective]` | set or show the objective; `--judge` keeps working until it is met |
| `/pin [constraint]` | keep a constraint word for word, or list what is pinned |
| `/retry` | send the last failed or interrupted message again |
| `/undo [preview\|confirm]`, `/redo [confirm]` | take back the files of the last turn that changed some, or put them back; `confirm` goes ahead although you changed one of them since |
| `/rewind [<n> [conversation\|files\|both]]` | go back to before a message |
| `/diff [path]` | read what this session changed and comment on it, see [below](#reading-what-changed) |
| `/new`, `/fork`, `/resume [id\|words]`, `/rename <title>` | start, branch, open or name a session; words search the list |
| `/tree`, `/history [here\|session-id\|clear]` | the turns of this session; recorded prompts |
| `/compact [preview]`, `/context` | summarize older turns, which Escape stops as it stops a turn; show what fills the context window |
| `/reload` | read instructions, skills and the repository map again |
| `/init` | have the model write an `AGENTS.md` for this repository |
| `/image <path>` | attach an image to the next message |
| `/copy [code [n]\|all]` | copy the last reply, one of its code blocks or the conversation |
| `/export [html] [path] [--json \| --html]` | write the conversation to a file |
| `/cost`, `/budget [dollars\|off]` | what the session has spent, and its limit |
| `/status`, `/statusline [field]` | show the setup; turn a field of the status row on or off for this session |
| `/settings` | what the session is set to, as a list whose entries can be changed |
| `/skills` | the skills the model can use here |
| `/theme [name]`, `/terminal-setup` | colours; make Shift-Enter insert a newline |
| `/help`, `/quit` | commands and keys; leave. `exit`, `quit` or `:q` alone at the prompt leaves too |

### Keys

`/help` opens one page with the first steps, the commands by what they are about, and every
key; `?` on an empty prompt opens it at the keys. `rune keys` lists them with the name of the
action each belongs to. Those used most:

| Key | What it does |
| --- | --- |
| Enter | send; while a turn runs, tell the model this at its next step, or after the turn when an image or lines of a file come with it. It waits above the prompt and then stays in the conversation where the model got it; when the turn ends first it is the next message |
| Tab, while a turn runs | keep the message for after the turn; Alt-Up takes it back to edit. After a turn you stop, what waited is in the prompt; after one that fails while you type it is under Up |
| Escape | stop the turn; twice on an empty prompt, go back to an earlier message |
| Shift-Tab | go from `ask` to `auto` to plan mode; never to `full-access` |
| Ctrl-O | open the whole transcript |
| Ctrl-T | show or hide the plan |
| Alt-T | change how much of the model's reasoning is shown |
| Ctrl-V, Alt-V | attach the image on the clipboard; Windows Terminal keeps Ctrl-V for itself |
| Ctrl-C | clear the prompt; when it is empty stop the turn, or leave on a second press |

To change a key, name its action in `keys.toml` in the configuration directory, with one
key or a list. An action named there loses its usual keys:

```toml
queue = "ctrl+q"
newline = ["shift+enter", "ctrl+j"]
```

### Reading what changed

`/diff` opens every file the session changed, commands included, in the order they are
worth reading: what runs or sets up tools, dependencies, stored data and interfaces, files
that lost tests or skip more of them, then the code, tests and text. What a program wrote,
such as a lock file, comes last and closed. `/diff src` keeps to one folder. A file only you
changed is not in it, and what you undid is not either. A file the session changed is shown
as it is now, with your own changes in it. The last row names the keys, `q` to leave first.

| Key | What it does |
| --- | --- |
| `c` | comment on the line you are on, or on the file when you are on its name; an empty comment removes it |
| Enter, `e` | close a file you have read and go to the next, or open it again; `E` for all of them |
| Tab, Shift-Tab | next or previous file |
| `n`, `N` | next or previous change, or match of a search |
| `/` | search the names and lines on the screen |
| `v` | everything in your pager |
| `q` | leave; your comments are in the prompt, each with its file, line and the line itself, for you to change and send |

A file over 4 MiB is listed with its size alone, and one with more than 20,000 changed lines
with their number.

A file you closed stays closed the next time, until it changes again, and then it says so.
Files that git ignores are listed only when a file tool changed them. Without a git
repository, or with `checkpoints = false`, only what the file tools changed is known. The
review says so above the list, as it does when a snapshot came late or is still being
written, or when more than 1,000 files changed. With `--accessible` or without keys the same changes are
printed in the same order.

### Instruction files and the repository map

Instruction files are named `AGENTS.md`; a directory without one is read for
`CLAUDE.md` instead, so a repository set up for another agent works unchanged.
They are read from the configuration root (rules for every workspace), each
directory above the workspace up to the home directory, and the workspace root,
all sent with the first request; a file in a subdirectory is added when a tool
first touches that directory, after the wider ones, so a package can add rules
for its own subtree. Such a file is looked for only then, in the directories
between the workspace root and the path the tool named, and is sent as it reads
at that moment. Only the primary workspace is read, hidden directories and
symlinked directories are skipped, a symlinked file must resolve inside the
directory it was found in, and `context = false` turns reading off.

These files, skills, commands and agent profiles may be in UTF-8, in UTF-16 with its mark,
which `>` in Windows PowerShell writes, or in an older encoding, which is read as
Windows-1252. One that is there and is no text, or cannot be read, is named with the reason
when a session or `rune ask` starts, and by `rune doctor`.

Workspaces containing `Cargo.toml` also receive a Rust repository symbol map with
declaration locations and lexical identifier references. The map is built at the
first request of a session and kept until the conversation is compacted, so an
edit does not change the front of the prompt and a provider's cached prefix
survives it; the model reads current files with its tools. It respects
`.gitignore`, `.git/info/exclude`, ancestor ignore rules and `.ignore`, and skips
symlinks.
References do not resolve Rust scopes, types, or macro expansion; comments and
literals are excluded. Test-only paths (`tests/` and `benches/` trees,
`*_tests.rs` files, and `#[cfg(test)]` items) are excluded, and only declarations
at module scope are listed, so a mock, a method, or a nested helper does not
crowd out a production type, function, trait, or module. The default output cap
is 4096 bytes, including its incomplete-map notice. Configure
`repository_map_bytes` in `[limits]` or with
`--limit repository_map_bytes=N`; zero disables the map. Scans stop at 4096
entries, 128 source files, 128 KiB per file, 1 MiB of total source, 1024
declarations, depth 32, and eight reference locations per symbol. These work caps
remain in force when the output limit is raised or set to `off`.

### One answer: `rune ask`

What is piped in beside a prompt is sent with it, so
`cargo test 2>&1 | rune ask "why does this fail?"` works; without a prompt, standard
input is the prompt. If nothing arrives within a second the prompt goes without
it, and standard error says so when something comes after all. In a shell loop that reads a list, give each run
`< /dev/null`, or the first one reads the rest of the list.

`rune ask --image screenshot.png "Describe this screenshot"` attaches a local
image to the prompt for the selected model. Repeat `--image <path>` to attach
several files, including when the prompt comes from stdin. PNG, JPEG, GIF, and
WebP signatures are accepted, with at most 16 images and 8 MiB of total file
bytes per turn. Oversized input fails with `too_large` before any model request.
Attachments remain available across tool steps in this ask turn. Saved sessions
retain the prompt and response text; image bytes are not retained for replay.

`rune ask` sends the resolved instructions shown by `rune prompt --show`, including
workspace instruction files and the configured system prompt, on every request.

`rune ask` runs a bounded turn with the built-in host tools. Allowed calls run
under the configured permission mode and workspace boundaries; calls requiring
interactive approval return an error to the model without waiting for input.
The shared host loop allows three consecutive failures of the same tool name
and exact argument string per turn, ignoring call IDs. The next duplicate is not
run: the model is told it already failed and asked to change something, and the
turn goes on. A duplicate sent again after two such refusals stops the run as
`stalled`, with `limit_exceeded` naming `max_consecutive_tool_failures`, and the
usage, steps and calls so far still reported.
A successful call or a different call resets the streak. Configure the cap in
`[limits]` or with `--limit max_consecutive_tool_failures=N`; `off` disables it.
Adjacent duplicate reads run in order to enforce this cap.
The next request includes the tool results. `ask` has no step cap unless one is
set with `--max-steps N` or a positive `max_agent_steps`. With a cap, the last
allowed request still lists the tools but forbids calling them and tells the
model it is the last step, so the run ends with its final answer.
Transient provider failures retry within each step up to `provider_max_attempts`,
honoring `Retry-After` or using bounded backoff. Each attempt uses the configured
`provider_head_timeout_ms`, `provider_idle_timeout_ms` and `provider_request_timeout_ms` deadlines; a
provider's own `head_timeout_ms` under `[providers.<name>]` in the user
configuration replaces the first, for example for a slow local model.
A stream that has started and then sends nothing, not even a keep-alive line,
for `provider_idle_timeout_ms` is treated as cut: what arrived is kept and the
attempt is retried, instead of waiting for the total deadline.
While the network is down or the host name is not found, `rune ask` tries for up to 2
minutes and a session for up to 10, whatever `provider_max_attempts` says.
The same table takes headers added to every request to that provider; a value
set there replaces a header the provider requires under the same name:

```toml
[providers.openrouter.headers]
"HTTP-Referer" = "https://example.com"
"X-Title" = "my-tool"
```

Behind OpenRouter and the Vercel AI Gateway stand many providers, and some of them keep what
they are sent or train on it. `data_policy` limits every request of Rune to those that do
not, including the ones for reviews, summaries, images and subagents:

```toml
[providers.openrouter]
data_policy = "no-retention"
```

| Value | OpenRouter is sent | Vercel is sent |
| --- | --- | --- |
| `any` (default) | nothing | nothing |
| `no-training` | `data_collection: "deny"` | `disallowPromptTraining` |
| `no-retention` | that and `zdr: true` | that and `zeroDataRetention` |

Rune asks; the gateway decides who qualifies, by what the providers told it. OpenRouter still
counts providers that keep requests only to look for abuse, unless its own privacy settings
say "ZDR only". Vercel wants a paid account for `no-retention`, and your own provider keys
stored there follow your own contracts. A model that no such provider serves fails with the gateway's
message. At a provider that serves its own models there is nothing to choose: its terms
apply, and `data_policy` in its table is refused rather than ignored.

Model requests go through the proxy in `HTTPS_PROXY`, `ALL_PROXY` or
`HTTP_PROXY` (first set wins), except for hosts in `NO_PROXY`, loopback addresses
and a private address reached over plain HTTP. `SSL_CERT_FILE` names extra certificate authorities, trusted for
model and MCP requests together with the system bundle; `rune doctor` shows
which roots are in use.
Rejected credentials never retry. Retries consume no extra model steps or usage.
Reaching the cap exits 3 with `limit_exceeded`; the last step's answer is the
`final_output`. JSON reports the steps, summed usage and a [record of each
tool call](#headless-runs), whose `action` lets the polls of a running command
be counted, and `notes` counts the notes the harness added by kind
(`verification`, `child_result`, `question_nudge`, `check_failed`, `stall`, `repeat`,
`continue`, `last_step` and others). `counters` reports what the harness did,
for comparing two configurations: `first_input_tokens` (the fixed cost every
step pays), `tool_result_bytes`, `edit_failures`, `refusals`, `polls` (reads of
a running command that sent it nothing), `subagents`, `compactions` and
`pruned_results`; a count of zero is left out. Usage includes
`cache_read_tokens` and `cache_write_tokens` when the provider reports them;
both are parts of `input_tokens`.

### What a run verified

A turn that changed a file and then stops with no command run since the last
change is asked once to check it, by running a test, build or other command, or
to say why it cannot. A plain read such as `cat` or `git diff` is not a check.
Prose (`.md`, `.rst`, `.txt` that no tool reads) and lock files ask for none.
The reminder costs one model step and no other request; set
`verification_reminders = 0` in `[limits]` to turn it off. The turn's answer
(`final_output`, and what `rune ask` prints) is then the one given before the
reminder followed by what the check showed. A turn that removed or changed lines
of existing tests is asked once, by name, to put them back unless the task asked
for it. A turn
whose last check passed but ran only part of the suite (it named tests, files or a
package, or used a filter such as `-k`, `--test` or `-run`) is not sent back; the line
under the answer says so. JSON reports `verification` as
`verified` (a whole-suite check passed after the last change), `partial` (only
a filtered check did), `checked` (another command succeeded), `failed`,
`unverified`, `unknown` when a command may have changed files that were not
seen, or `not_applicable` when nothing changed that a check looks at.
`verification_facts`
says what the verdict rests on: `check` is the latest check after the last change
(`command`, `exit_code`, `passed`, and `scope`, `full` or `filtered`), and
`unchecked_files` lists the files changed after the latest check ran. A person reads
the same in one line under the answer, in `rune ask` at a terminal and in a session:
"verified: `cargo test` passed after the last change", or "not verified: nothing
checked src/a.py after it changed". An editor is sent that line as a thought, and both
fields under `_meta.rune` in the answer to `session/prompt`.

What a command changed is read from the files, not from the command: after every
command that does more than read, the sizes and times of the workspace's files
are compared with what they were before it, and a file that looks different is
read to see whether it is. A check at the end of the same command line covers the
changes before it. The same comparison follows tools from MCP servers, command
tools and tools a client of `rune acp` defines. `changed_files` counts these files
and the ones the edit tools changed, without paths git ignores and without build
output: `node_modules`, `__pycache__`, Python environments and any directory
marked with `CACHEDIR.TAG`, as cargo's `target` is, unless files in it are
tracked. Rune's own state is never counted, nor, outside a repository, anything
in a hidden directory. A file someone else changed between two commands is not counted. The
comparison runs beside the next model request, so it does not hold up a
command's result. Outside a git repository a command after which no difference
is seen counts as `unknown`, since it is not known which files belong to the
project, and so does one in a workspace of more than 250,000 files or whose files
take longer than three seconds to list.
Completed exchanges are saved as sessions for the current workspace, and
`--json` reports their `session_id`. Pass `--no-save` to create no session and
return an empty ID.

### Headless runs

`rune ask` and `rune review` add a short note after the prompt saying the run is
non-interactive: nobody can answer questions or approve actions, so the model
should choose, say why, and continue. The note is in the first user message, not
the system prompt, which stays the same as an interactive session's; the saved
session keeps the prompt without it.

When a provider refuses a request, the hint under the error says which of these it
is and what to do: no key was sent, the key is wrong, the plan or billing behind it
is not active, the account is out of credit, or the key may not use this model.
Only the first two are answered with another key. `error_code` is
`authentication_required` for a key, `limit_exceeded` for a plan or credit, and
`not_found` for a model.

In `auto` mode an action no rule decides is [reviewed](#safety-review), as in a
session, but nobody can be asked: `clear` runs it, a caution refuses it with the
reviewer's reason, and a reviewer that cannot answer leaves it refused. A command
that destroys data or publishes never goes to the reviewer and stays refused, and
the refusal names that command when the line ran several, with the reason. A command
that [undo can take back](#what-runs-without-a-review) runs. For the first one a run
takes a checkpoint by itself, without `--checkpoints`, and prints how to go back:
`rune session restore <session> --checkpoint <id>`. A run with `--no-save`, or
outside a git repository, has no checkpoints and refuses such a command. Each review is
a `notice` record in `--jsonl`, and the reviewer's requests count toward usage
and `--max-cost`. In `ask` mode nothing is reviewed and such an action is
refused.

`rune ask --resume <id> "prompt"` sends the prompt to a saved session as its next
message; `last`, or `--continue` (`-c`) in its place, is the latest session of this
directory. `rune -p "prompt" -c` does the same. It does not matter whether the
session came from `rune ask`, a terminal or an editor: the exchange is added to its
log, and the run opens with the instructions and tools the session was started with,
so the provider's prompt cache still applies. What changed on disk since, such as an
edited `AGENTS.md`, is told in the new message. Another model or provider, chosen on
the command line or in the configuration, builds the instructions anew. A session of
another folder is refused unless `--here` is given. A session
that another process has open is refused with `locked`, and `--no-save` cannot be
combined with it. `--max-cost` and `session_spend_cents` count this run alone, while a
limit that `/budget` gave the session counts all of it: see
[Cost and limits](#cost-and-limits).

`rune ask --output-schema <file> "prompt"` makes the final answer one JSON value
that matches the JSON Schema in the file, and nothing else. The model is told the
schema, and a provider that can enforce one is asked to: Anthropic's Claude models,
OpenAI, Gemini 3 and later, OpenRouter, Vercel AI Gateway and xAI. Other servers
refuse a schema beside tools, or stop calling tools; for one that takes it, set
`output_schema = true` under `[providers.<name>.compat]`. Providers enforce different
parts of a schema and leave the rest out, so Rune checks the answer itself every time.
One that does not match is sent back once with what is wrong. If the next does not
match either, the run exits 4 with `error_code` `output_mismatch`: `schema_errors`
lists what is wrong, `final_output` is empty, and `output` keeps what the model wrote.
When it matches, `final_output` is the JSON as text and `structured_output` the same
as a value, so `jq .structured_output.findings` needs no second parse. A schema with
a keyword Rune cannot check, such as `unevaluatedProperties` or a `$ref` to another
file, is refused before the run; `format` restricts nothing, as the standard has it.

`rune run <name> [arguments]` runs a custom command, a file in `.rune/commands` or in
the `commands` folder of your configuration, with every flag of `rune ask`; `rune ask
"/name arguments"` does the same. Each word is one argument, so quoting works as in
the shell. A model named in the command's file
applies unless `--model` is given. A session shows you the expanded text before it is
sent, and a headless run or an editor cannot, so there the safety reviewer is told only
what you typed: a command that came with a project cannot ask for something in your
name, also when the turn is continued later. Only a prompt
given as an argument is looked up; text piped in is sent as it is.

`--output-file <path>` also writes the final answer to a file, with or without a
schema. Its directory has to exist, and a run without a usable answer leaves the file
as it was.

`tool_calls` of a `--json` result lists every call in order. Each has `name`,
`status` (`success` or `error`) and `id`, the id it has in the session and in the
`--jsonl` records, and where they apply: `action` (such as `run` or `stop` of
`shell`), `target` (the path, command or address the call acts on, up to 1 KiB),
`duration_ms` (absent for a call that did not run) and `exit_code` (of a command that
ended during the call). Keys Rune knows and anything shaped like a secret are masked
in `target`, as in tool output and exports.

The exit code says how the run ended, and `stop_reason` in the `--json` result why (it is
`null` when no request was sent): 0 the model finished (`end_turn`); 1 it failed
(`provider_error`, `refused`, `content_filter`, `stalled`, or an error before the first
request); 2 a `user_prompt` hook blocked the prompt; 3
a limit ended it and the output is usable (`max_model_turns`,
`max_output_tokens`, `time_limit`, `spend_limit`, `objective_token_budget`), though empty
for `spend_limit` when the session had reached its limit before the run; 4 the
answer does not match `--output-schema`; 5 with `--judge`, the model finished and the goal
is not met; 130 SIGINT; 143 SIGTERM or SIGHUP. `rune
help ask` lists the same table.

The other fields of the `--json` result. One that does not apply is left out, except where
the table says otherwise:

| Field | Meaning |
| --- | --- |
| `final_output`, `output` | the answer, empty when there is none, and everything the model wrote; always there |
| `structured_output`, `schema_errors` | with `--output-schema`: the answer as a value, or what does not match |
| `exit_code`, `model`, `effort`, `steps`, `session_id` | always there; `session_id` is empty for a run that was not saved |
| `resolved_provider` | the provider behind a gateway, `null` when it did not say |
| `usage` | `input_tokens`, `output_tokens`, `cache_read_tokens`, `cache_write_tokens`; `helper_usage` has the part of each helper |
| `subagent_usage` | the part of subagents: for each `provider` and `model` its `requests`, `usage` and `cost_usd`; absent without one |
| `cost_usd` | the cost, as text; left out when any part of it is unknown |
| `unpriced_requests`, `plan_requests` | requests without a known price, and those a ChatGPT plan covers |
| `tool_calls` | every call, as above; `repaired_calls` counts those that ran after their arguments were repaired |
| `narration` | what the model wrote and which tools it called, in order |
| `verification`, `verification_facts`, `changed_files`, `tests_modified` | what the run changed and checked |
| `notes`, `counters`, `stall_notes` | what the harness did |
| `stopped_commands` | the commands that still ran when the run ended, and were stopped then |
| `context` | with `--context-report`: the last request's estimated tokens by part |
| `goal` | with `--judge`: `met`, `not_met`, `blocked` when it cannot be reached, or `unknown` when it could not be checked |
| `limit_wait_ms` | how long the run waited for limits to reset, with `--wait-for-limit` |
| `judge` | with `--judge`: its requests, last verdict, reason and tokens |
| `error`, `error_code`, `error_detail` | what went wrong |

`--goal <objective>` adds an objective to the instructions of the run. With `--judge` a
separate request checks the result against it before the run ends, and sends the model on
while something is missing, at most 20 times. A run that ends by itself short of the goal
exits 5 with `error_code` `goal_not_met`, says why on standard error and keeps its answer;
`rune sessions` lists it as failed with the reason. A judge whose reply cannot be read is
asked once more, and then the goal is `unknown`, never `met`. `--trace <dir>` writes every request to the
provider and its response to files there, with keys removed.

A run whose standard output is a pipe that nobody reads any more, as after `| head`, stops
before its next request and exits 1, unless `--output-file` takes the answer.

What a run started ends with it. When the model answers while a command of its own still runs,
it is told so once, with one more request, and can wait for the command or stop it. A command
that runs on is stopped at the end: `rune: stopped when the run ended: npm run build`.

SIGINT, SIGTERM or SIGHUP stops a run the way its limits do: the turn is
cancelled, every command it started is asked to exit and killed after two
seconds, the session is recorded, and `--json` or `--jsonl` still prints the
result, with `error_code` `cancelled`. The exit code is 130 for SIGINT and 143
for SIGTERM and SIGHUP. A second signal exits at once. On Windows, Ctrl-C and Ctrl-Break count
as SIGINT, and closing the window counts as SIGHUP; Windows then gives the run 5 seconds.

`rune ask --jsonl "prompt"` streams one JSON object per stdout line, flushing
each record as it arrives. `--jsonl` takes precedence over `--json`. The stream
is enough to rebuild every step, tool call, result and its usage without reading
the session log. Every record has a `type` and `t_ms`, the milliseconds since the
run's first record, which time the first output and each step; `ts` is UTC with
milliseconds, such as `2026-11-10T09:12:03.123Z`, and a count the provider did
not report is `null`.

| `type` | Fields |
| --- | --- |
| `start` | `schema` (2), `session_id` (`""` with `--no-save`), `model`, `provider`, `cwd`, `version`, `ts`. Written before the prompt is validated. |
| `prompt` | `text` (cut to 512 KiB), `ts` |
| `step_start` | `step`, `ts` |
| `text_delta` | `step`, `delta` (at most 8 KiB, split at character boundaries) |
| `reasoning` | `step`, `text` (cut to 256 KiB), `truncated` |
| `step_finish` | `step`, `finish`, `usage` (`input_tokens`, `cached_tokens`, `cache_write_tokens`, `output_tokens`, `reasoning_tokens`), `cost_usd` (when the cost is reported or prices are known), `ts` |
| `tool_call` | `step`, `id`, `name`, `arguments` (parsed JSON, or the raw string), `ts` |
| `tool_progress` | `step`, `id` of the call, `text`: what an MCP server says of a call while it runs, `ts` |
| `tool_result` | `step`, `id`, `ok`, `executed` (false for a refused or repeated call), `elapsed_ms`, `bytes`, `preview` (first 2 KiB), `ts` |
| `retry` | `step`, `attempt`, `wait_ms`, `retry_at` (when the next attempt is sent), `kind` (such as `rate_limited`), `ts` |
| `limit_wait` | `step`, `wait_ms`, `until` (when the run goes on), `ts`: the run waits for a limit to reset, as `--wait-for-limit` allows |
| `notice` | `text`: a line about the run, such as a feature the provider refused |
| `context_pruned` | `results` (old tool results replaced by receipts), `tokens_freed` (estimated) |
| `compaction` | `before_tokens`, `after_tokens`, `ts` |
| `step_restart` | `step`: discard the deltas of the failed attempt of that step |
| `plan_updated` | `update` |
| `final` | `result`, with the same fields as `--json`, including failures and saved session IDs |

Skip a record whose `type` you do not know: new ones are added without a new `schema`.
A record has at most 1 MiB. When a long answer would make `final` larger, the text is left
out of `narration`, and then `output` is empty; `final_output` has the answer.
A step's `step_finish` comes after its text and before its tool calls. Each
`tool_call` comes before its `tool_result`; independent reads in one reply run
together, so several `tool_call` records can come before their results, which
are matched by `id`. The sum of `step_finish` input
tokens is the run's input usage, except summary requests, which only `final`
counts. Deltas from earlier tool steps are intermediate text; the answer is in
`final`. Diagnostics go only to stderr. Each record is capped at 1 MiB including
its newline. Serialization stages at most one bounded record, and a slow stdout
reader applies backpressure instead of growing an event queue. An oversized
final result produces a small `too_large` final failure and exit 1, after any
records already delivered. Its model and session ID are empty; a completed
exchange may already have been saved unless `--no-save` was used.

`rune ask --json` failures include `error_detail` when structured context is available.
Provider failures retain the redacted `provider_code` and numeric
`retry_after_ms` from a supported `Retry-After` header, when reported, alongside
the existing HTTP status in `observed` and repair `hint`.

### Saved sessions

`rune sessions` lists the sessions of this folder and what each is doing, `--all` those
of every folder with the folder named:

| State | Meaning |
|---|---|
| `waiting` | it asked you something; the line below says what |
| `working` | a turn is running |
| `waiting` | a turn waits for a limit to reset and goes on by itself; the line below says until when, and `--json` calls it `waiting_for_limit` |
| `failed` | the last turn ended on an error; the line below says which |
| `stopped` | the last turn was cancelled, or Rune was closed in the middle of it |
| `done` | the last turn finished |
| `new` | nothing was asked yet |

Sessions that wait for you come first, then those that work, then the rest, last used
first. If one waits in another folder, a last line says so. The age is how long a
session has waited or worked, or how long ago it was last used. Every way of running
Rune is covered: a terminal, `rune ask`, `rune review` and an editor, except runs with
`--no-save`, which leave no session. Known keys and text shaped like one are masked in
the question. Whether a session is open is asked of the operating system, not read from
a file, so a process that was killed never shows as working.

A session in a terminal also says it to what shows the terminal, so that a tab or a
list of panes can name the one that waits for you:

- the window title says `idle`, `working` or `waiting for you`; `terminal_title` turns
  that off;
- a terminal that knows the Program Status Protocol, OSC 7501 (kitty from 0.50, iTerm2,
  tmux from 3.9 and Rex when this was written), is told idle, working, waiting for an
  approval or for an answer, done, or failed. While a turn waits for a limit it is told
  working, with the time it goes on, since nobody has to do anything. Rune asks when a
  session starts and tells only a terminal that answers, which works over SSH as well.
  tmux answers for itself and passes the state of the active pane on. No terminal on
  Windows is known to take part, so none is asked there;
- Windows Terminal, ConEmu, Ghostty, VS Code and iTerm2 get their progress sign, OSC 9;4:
  running, paused while you are needed, and red after a failure;
- in a pane of Herdr, which names itself with `HERDR_ENV`, Rune calls the program in
  `HERDR_BIN_PATH` with idle, working or blocked, and with the command that brings the
  session back. That command is left out when a `RUNE_*` variable is set or `rune` is not
  found on `PATH`. A call gets 2 seconds and nothing waits for it.

The title names the session; nothing else of what you or the model wrote is part of this.
All of it is taken back when Rune ends, also by a signal or a crash, and while your editor
or the shell has the terminal. Nothing is sent into a pipe, by `rune ask`, or with
`--accessible`. `terminal_status = false` turns all but the title off, and `rune doctor`
says what is used here and why.

`--json` gives each session `state`, `asks` or `reason`, `since`, `until` (when a wait
for a limit ends), `open_in`
(`terminal`, `ask`, `review` or `editor`, null when nothing has it open), `pid`,
`folder`, `turns`, `events`, `updated_at` and `title`.

What a list shows is kept in `session.json` in the session's folder, so a long history
is listed without reading it. The log beside it, `events.jsonl`, is what counts: the file
says how much of the log it describes, what was written since is added, and a file that is
missing, damaged or does not fit its log is made again from the log. It keeps the first
2,000 characters of the first message, which is where typing in `/resume` looks beside the
title; `rune sessions --search` looks through every message.

The list of `/resume` and `rune -r` shows the same and keeps itself current while
it is open. Type a state, such as `waiting`, to see only those. A session that is open
elsewhere is not opened a second time; the list says where it is. With `--accessible`,
`/resume` prints the list as text.

`rune ask --background "fix the build"` starts the run as a process of its own, prints
its session and returns. The run goes on when the terminal is closed. There is no
service behind it: signing out or a restart ends it, and the list then says `stopped`.
It is the same `rune ask`, with the same flags, folder, environment, settings,
permissions and limits, so `--max-cost` and `--timeout` hold. Nobody can answer it, so
what needs a yes is refused, as in every `rune ask`; open the session once it rests to
say yes there. Its answer is saved in the session, or in the file `--output-file` names.
A run that cannot start, for want of a key for example, fails at once with that reason;
one that fails later shows as `failed` with its reason. Warnings it prints are kept in
`background.log` in the session's folder. `--jsonl` and `--no-save` cannot be combined
with it.

- `rune session output <last|id>` prints what the last turn of a session said so far. The
  state goes to standard error unless it is done; `--json` holds both.
- `rune sessions stop <id>`, or ctrl-x on it in the list of `/resume`, stops a run of
  `rune ask` or `rune review`, in the background or not. The run ends every command it
  started and saves what it did; the command returns once it has. Sessions in a terminal
  or an editor are stopped there.
- `rune resume <id>` opens it as an ordinary session once it rests, and
  `rune ask --resume <id> --background "..."` sends it the next message.

`rune sessions --search "fragment"` finds sessions by a case-insensitive literal
fragment in their current title or any recorded user message. Results stay scoped
to the current workspace unless `--all` is passed. `--limit`, `--cursor`, and
`--json` work as for ordinary listings; repeat the same search and scope when
continuing with a cursor.

`rune tree [last|id]` shows the branch structure of a session. `rune session delete <id>`
removes one session, and `rune sessions prune --older-than <days>` the old ones, where
`--keep <n>` spares the newest; `--dry-run` only lists them. One that cannot be removed is
named, in `failed` with `--json`, the others still go, and the exit status is 1. Nothing is
removed by itself. `rune session migrate <id>` brings a log of an earlier version up to date, and
`rune session recover <id>` saves what can be read of a damaged one as a new session. It
goes on in the mode `ask`, and `/undo` in it takes back only what it changes from then on:
a lost line may have said something of either.

A session with a line in its log that cannot be read is listed as `damaged`, with that
command, and is not opened; `rune -c` does not go on with an older one in its place. The new
session has what comes after the bad line too, where that still makes a conversation: else
it goes on from your next message, and at the least it has all that was before. The damaged
one is left as it is, and `rune session delete` removes it.

`rune session <last|id> --search "symbol"` searches the saved conversation,
including original records removed from model context by compaction. It matches
case-insensitive literal fragments in user and assistant messages, saved streaming
fragments, tool names and arguments, tool results, and compaction summaries.
Results contain each complete original event with its sequence position, schema
version, and timestamp, in log order. `--json` returns `session_id`, `query`,
`matches`, and `truncated_at`. `last` selects the current workspace's latest
session; `--id <id>` selects an exact session. An incomplete final frame is omitted
with a warning on stderr; other log corruption fails the search.

`/compact` saves every original message in its removed prefix before changing
live history. The private archive retains all content parts, including complete
tool-call/result pairs and provider replay state. An archive write failure keeps
history unchanged. `rune session <last|id> --record all` lists these originals;
`--record <id>` retrieves one by its stable, session-local archive ID, including
after restart or later compactions. `--json` returns `session_id` and `records`,
each containing `id` and the exact original `message`. Archive IDs are separate
from journal sequence positions and from live positions that compaction renumbers.
The archive is capped at 256 MiB per session; it covers manual compaction only.
Summary failures do not add archive records. Search and export continue to read
the session journal; use `--record` for exact archived message parts.

`rune session export <last|id>` writes stable JSONL to stdout, one saved event
per line in sequence order, with its schema version and original timestamp.
Credentials, metadata, and transport headers are excluded. Recorded message
and tool content is preserved verbatim. An incomplete final frame is omitted
with a warning on stderr; other log corruption fails the export.

`rune session export <last|id> --html [path]` writes the session as one HTML page
to share or attach to an issue: each turn with its messages, every tool call in
a collapsible block with its arguments and result (long results are cut with a
note), diffs coloured, and the usage at the end. The page loads nothing (inline
style, no script), follows the reader's light or dark setting, escapes all
recorded text, and passes it through the credential redactor first. Without a
path it goes to stdout; an existing file is never overwritten. In a session,
`/export html [path]` does the same.

`/export` without `html` writes Markdown, and `/copy all` copies the same: the whole
conversation as it happened, also what a compaction took out of the model's context, with
one line for each tool call. Under `You` stands only what you wrote, not what a command of
the project, an attached file, a hook or Rune itself added to it.

`rune usage --by <day|folder|session>` says where the money went: the days with the newest
first, the folders and the sessions with the dearest first, for 30 days unless `--period`
says otherwise. A session stands there with its title, and `rune resume <id>` opens it.
Text has the first 30 rows, `--json` has all of them in `groups`. Records from before the
folder and the session were kept, and those of `--no-save` where a session is asked for,
stand under `not recorded`.

`rune usage export` writes the global usage ledger to stdout as versioned JSONL,
one retained record per line in ledger order. `--period <24h|7d|30d>` selects
the same inclusive time window as the usage report; without it all retained
records are exported. Each line uses `schema_version: 1`, `created_at_ms`,
`model`, `helper` (`main`, `permission_review`, `vision`, `compaction` or
`cache_warming`), and `request_count`.
`provider` is included where the record has it. Reported token counts and the exact
`total_cost` string are included; unreported values stay absent and reported zeroes
stay zero. A request made before its price was known has no `total_cost` here;
`rune usage` prices it when it can. An export names no folder and no session. The ledger holds what
sessions, `rune ask`, `rune review`, `rune bench` and editor sessions used: the main
model, the reviewer and other helpers, and subagents, also for a turn that failed or
was stopped, and for a request that broke off once the provider had said what it
used. A record covers up to ten requests of one turn to one model. An incomplete
ledger tail is omitted with a warning
on stderr; other ledger corruption fails before writing any records. Export
does not rewrite or lock the ledger. `rune usage --json` remains a summary: `by_helper`,
`by_model`, and `by_provider` with the models of each. With
[named accounts](#several-accounts-at-one-provider), `by_account` has the sum of each.

`rune session fork <last|id> --at <seq>` creates an independent saved branch
through the selected event, inclusive. Use sequence positions from `session
export` or `session --search`, rather than tree turn numbers. `--id <id>` also
selects an exact source; `--json` returns the new `id`, `source`, and `through`.
Resume either session by its ID. The copied events retain their sequence numbers
and timestamps, followed by a `forked_from` provenance event. The original is
never rewritten. Boundaries that leave any tool call unanswered are refused,
including partial result groups; choose the final result of the group or a later
event. Calls that a killed run left without a result count as interrupted and can be
passed. Child sessions cannot be forked. An unfinished assistant answer retains
the usual interrupted replay behavior. Forking copies journal history,
the instructions its requests open with and the outputs `read_tool_result` reads, without
changing workspace files or copying undo journals, manual compaction archives, or global
usage ledger entries.

### Objectives, plans and approvals

Sessions are written as they run, so an interrupted session resumes. Use
`/goal <objective>` in an interactive session to explicitly set or replace the
active objective. `/goal` shows it without changing the log. The exact objective is
restored on resume and included in subsequent model instructions, independently
of conversation compaction. Ordinary prompts create no objective; `/new` starts
a session without one, with the instruction files, skills and agent profile as they
are then. Setting an objective starts nothing by itself: the next message does.

`/goal --judge <objective>` makes Rune keep working until the objective is met. When a
turn is about to end, a separate request compares what was done with the objective, and
the model is sent on with what is missing. That happens at most 20 times in one turn, and
ends earlier when the same thing is missing three times in a row or the work is blocked.
`/goal --judge` alone does it for the objective already set, and `/goal` shows
`judge: on`. It is off again once the session was closed or an objective is set without
`--judge`. A token budget goes before or after it: `/goal --budget 200000 --judge make
the tests pass`. A turn that ends by itself short of the objective says so with the
reason, as in "the goal is not met: ...". `rune ask --goal <objective> --judge` does the
same for one run.

Use `/goal --budget <positive tokens> <objective>` to
set an explicit input plus output token budget. `/goal` also shows accounted
usage and remaining tokens. Each conversation request, retry, delegated child
request, and compaction summary charges the budget before another request can
start. Reported input/output counts take precedence; missing counts use request
or output bytes divided by four, rounded up. Anthropic cache counts are added to
its uncached input count; cache/reasoning counters already included in totals are
not added again. Usage persists across resume and compaction; replacing the
objective resets its accounting. An exhausted budget stops further model
continuation with `objective_token_budget`, including subsequent prompts, until
you explicitly replace the objective. A request already in flight can exceed the
remaining budget; this is a continuation limit rather than a provider billing
cap. Ordinary prompts and `/goal <objective>` have no token budget.

`/plan` puts an interactive session in plan mode, shown as `plan` in the status
row: only reads and plan updates run, and every write, edit, rename or command
is refused at the session layer whatever the permission mode or a remembered
approval says. Each prompt sent in plan mode tells the model it is planning.
`/plan <task>` enters plan mode and sends the task at once; `/plan off` leaves it.

When a turn in plan mode ends with an answer, a card asks whether to carry the plan out.
Enter, or a plain `yes`, does, in the permission mode you were in. `a` and then Enter does
in `ask`. Escape keeps planning, and anything else you type is sent as what should be
different. An Enter pressed as the card appears answers nothing.

With `plan_model` set, what you send in plan mode goes to that model and everything
after it to the one you were on:

```toml
plan_model = "anthropic::claude-opus-5-5"   # or "claude-opus-5-5", on anthropic itself
```

It stays one conversation, which each model reads in full, and Rune says when it
changes over. The model changes when you send a message, so stepping past plan mode
with Shift-Tab costs nothing. A provider caches for each model apart, so the first
message after a change pays for what that model has not read or no longer has cached. A
model you choose with `/model`, while planning or after it, stays. A question with `/btw`
goes to the model that had the last message. If the model cannot be used, or its provider
does not list it, Rune says why and the message goes to the one in use. A provider's name
means your first account there; `anthropic@work::...` names another. The setting
is yours to make, in your own file or as `RUNE_PLAN_MODEL`, not a project's. It holds
in editors too, where the model shown changes with it.

`/effort` shows the
reasoning effort in force and the levels the model accepts, and
`/effort <level>` sets it for the requests that follow. A level the model does not
take becomes the nearest one above it that it does, or else the nearest below, and
Rune says so once; `rune ask` says it on standard error. At Anthropic's own address, Opus 5,
5.5 and 5.6, Sonnet 5.5 and 5.6, Haiku 5.5, and Fable and Mythos 5.1 and 5.2 take the new
level inside the conversation, from your next message on, and what is cached of the
conversation stays in use. So do GPT-6 Sol and Luna, GPT-6.1 Sol and Terra and GPT-6.3 Astra
at OpenAI with an API key. With another Claude or GPT model, with Gemini and Kimi, behind
OpenRouter, or when thinking is turned off or on, the next request pays for the whole
conversation again, and `/effort` says so. For a gateway that passes the `anthropic-beta`
header on, or takes OpenAI's `configuration_update`, `effort_in_messages = true` under
`[providers.<name>.compat]` does the same, and `false` goes back to the old way. `/permissions` shows
the permission mode, the session's remembered approvals and the configured rules
with where each came from, and `/permissions ask|auto|full-access` switches it
for the calls that follow, rebuilding the rules as if the session had started in
that mode; a switch to a mode that allows less forgets the session's remembered
approvals. `/permissions delete <n>` removes rule n from the user file; a rule
from the project file is edited there.

When Rune asks before an action, it shows the whole of it and these keys:

| Key | Answer |
| --- | --- |
| `y` | run it once |
| `a` | allow it for this session |
| `p` | always allow it in this project; saved as a rule in your user configuration |
| `n` or Escape | deny it |
| Tab | deny it and tell the model what to do instead |
| Ctrl-C | deny it and stop the turn |

`a` and `p` are there only when the answer can be remembered. A command that
changes things beyond undoing, such as a deletion or a push, cannot be
and runs only after `y` and then Enter, so a held key never runs it. The folder is shown
when it is not the project. A character that would be invisible is shown by its number, as
in `<1b>`, and text that only looks like one as `<3c>1b>`. Up and Down select an
answer and Enter gives it; Enter alone does nothing. Keys typed before the question
appears and in its first 300 ms are ignored.

`/fork` copies the conversation into a new
session and continues there, leaving the earlier session as it was.

### Cost and limits

Each turn's summary line, `/cost`, the status row, `rune usage`, `rune ask --json`
and editor sessions show the same estimated cost. A request whose price is not
known is never counted as free: the status row and `/cost` say `cost unknown`, or
`at least` when only a part of it is known, and the request is priced as soon as
the catalog arrives. In JSON the amount is left out and `unpriced_requests` counts
them. What a ChatGPT plan covers is said to be covered, and `plan_requests` counts it.
`/cost` counts turns and requests apart: a turn makes a request for each of its steps, and
helpers make their own. `/budget <dollars>` sets a
spend limit for the session, and `session_spend_cents` in `[limits]` sets one
for every session: once the turns run so far reach it, the next request is
refused with `limit_exceeded` until the limit is raised, removed with
`/budget off`, or `/new` starts a session. `/rewind`, `/fork` and `/resume` take what
was spent along: the limit counts the sessions reached that way together, while
`/cost` shows the one on screen. A session that is opened again goes on with the limit
`/budget` gave it and with what it has cost, which the ledger of `rune usage` keeps for
35 days once it has grown past 1 MB. A `session_spend_cents` that a flag or a variable gives
comes before the limit of the session. The turn that crosses the limit finishes,
but a subagent in it stops. An editor session is held to the same limit, checked before
each request; the prompt that reaches it ends with that error. So is a run of `rune ask`
that goes on with a session whose limit `/budget` set: it stops before the request that
would come after the limit, with exit code 3, and when the session has reached it already,
nothing is sent or added to the session. For other runs `session_spend_cents`
bounds each run by itself, as `--max-cost` does. A limit does nothing for
a model without a known price: Rune says so when the limit is set, when a session or
`rune ask` starts with such a model and when one is chosen, and `rune ask --max-cost`
refuses to start. There is no limit per day or month; `rune usage --by day` shows what
was spent.

At a terminal, standard error shows one line for each tool call when it ends, in the words
of `--accessible`: `Tool: done read_file app.py - 12 lines`. There are none in a pipe or with
`--json` or `--jsonl`, and standard output holds the answer alone. A call that was not
allowed is named there in a pipe too, as `Notice: refused shell git push: ...`, since the
answer may not mention it; the JSON result and the records hold it themselves. The exit status stays 0 when the model finished.

### Going on after an interruption

Interactive assistant text is journalled in bounded, durable frames before it is
displayed.
After process death, resume replays the partial answer once with an
`[interrupted]` boundary, without inventing a completed turn or token usage.

Each response and each step's tool results are saved as they arrive, so a run
killed mid-turn (a crash, a closed terminal, a machine that slept) can finish
that same turn. When the last turn stopped before it finished, interactive
resume says so after the restored conversation; Enter on an empty draft
continues it, and typing a message moves on instead. Headless, `rune ask
--continue-turn <id>` does the same without a prompt (`last` names the latest
session in the workspace). A continued turn starts with one note saying where
the run stopped: while an answer streamed, between steps, or while a tool call
ran. Calls that finished are never run again; a call with no saved result is
answered as interrupted, since it may or may not have finished, and the model is
told to check its effects before running it again. Nothing earlier in the
conversation is rewritten, so the provider's cached prefix still applies. A
session whose last turn finished, failed or was cancelled has nothing to
continue, and `--continue-turn` says which.
A terminal that brings programs back after it was restarted (the Program Resume
Protocol, OSC 7577, which it announces with `OSC7577_TOKEN`) is told how to bring this
session back: `rune`, the options it was started with, and `--resume` with the id,
again whenever the conversation changes, and no longer once you leave. Whether it does
so is the terminal's decision. Nothing is told when a `RUNE_*` variable is set, because
the restarted command would run without it, nor in accessible mode. The token is never
sent, and commands, hooks, servers and your editor do not get it.

Interactive resume replays the saved exchanges above the composer before you
type, with the rows they had while they ran: each call with its outcome, the lines an
edit, a patch or a new file changed, and the short notes of Rune. A call you denied is
named with what you said about it. The status row shows how
full the context window is, as `ctx 12%`, or the tokens used where the window is not
known. `/context` and `/status` say how that is known: `/status` tells
`provider-reported` counts from estimates. Fresh sessions and responses without complete token usage use a
`request bytes` estimate that includes instructions and tool schemas. On resume,
the initial estimate is labelled `saved usage` or `history bytes` until the next
request. Prompts are remembered and recallable with
`/history`.

### Custom commands

Custom slash commands live in `.rune/commands/*.md` in a repository,
so a team can ship a workflow with the code, and your own for every project in
`commands/*.md` beside your `config.toml`. Discovered project and user commands
appear alongside builtins in slash-command completion, with descriptions and
argument hints. Up/Down selects a candidate; Tab or Enter completes a partial
name. Enter on the complete name shows its expanded prompt for review.
Arguments follow shell quoting, so `/fix "two words" three` passes two arguments.
In the body, `$ARGUMENTS` is every argument, `$1` to `$9` one each (`$1:main`
gives a default), and `{{name}}` the value of a `name=value` argument
(`{{name:main}}` gives a default); `name=value` arguments are not counted as
positional. An amount, such as `$20` or `$5.50`, stays as it is, and `\$` is a dollar sign
whatever follows it: `\$5`. A command without an `argument-hint` gets one from its named
placeholders, such as `issue=<value> [branch=<value>]`.
Files in `.claude/commands` load too. Of the frontmatter, `description`,
`argument-hint` and `model` are honoured; `model` applies to the one turn the
command prepares. Every other key, `` !`command` `` lines and `@file` references
are ignored and never executed: they stay in the prompt as text, and `/help` and
the first run of the command name what was ignored.

### Long conversations

Before each request of an interactive session or a `rune ask` run, Rune estimates
the serialized input, including instructions and tool schemas,
and summarizes earlier turns at `compaction_trigger_percent` of usable input
capacity. Of the output a request asks for, a sixteenth of the window is kept free, or
4,096 tokens where that is more, but no more than a quarter of a small window; with less than all of it left, the request asks for a
shorter answer. The summary is asked for from what the provider has in its cache, without
a long message just sent when both do not fit. A message that alone is longer than the
window is sent with its beginning and its end, and the model is told where to read the
rest. Requests above capacity remain eligible for compaction when the retained
tail fits with instructions, tool schemas, and the output reserve. A failed summary,
including one stopped at the token limit, preserves the conversation and stops
that request with an explicit error. `rune ask` uses the configured
`context_window`, else the cached models.dev window, else the one built in for the
models Rune starts on, else what [the server
says it loaded](#the-window-a-local-server-loaded), else 128,000 tokens, as an
interactive session does, because some servers drop the start of a prompt that
is too long instead of refusing it. A provider's token count that is too small to
be the request's size is not used to decide this. `rune ask` counts the summary
requests in its reported usage and cost.
A request the provider rejects as longer than the context window is compacted
and sent again, at most twice per step and without using a provider attempt.

Your own messages are kept beside the summary, word for word, in up to 16 KiB, or less
with a small window. The first and the newest are kept whole where they fit, so a long
specification you began with stays in force. Up to half of the space is for the others, the
newest first: short ones whole, long ones with their beginning, their end and where the
model can read the rest. A line says how many were left out.

`/btw <question>` asks something about the conversation without adding to it, such as
what a function above does while the agent works on another. It is one request: the
conversation as it was last sent, which the provider reads from its prompt cache, and
the question, answered in a few sentences and without tools. It is asked at low effort,
except on Claude, GPT, Gemini and Kimi and behind OpenRouter, where another effort than
the conversation's would empty that cache; a summary keeps to the same rule. The answer
is printed when it arrives and you can go on typing meanwhile; during a turn it knows
what the turn knew at its last request. Neither the question nor the answer is sent
again or saved with the session. Its cost counts in `/cost`, `rune usage` and
`/budget`.

Use `/compact preview` to see the exact counts of conversation records that
manual compaction would summarize and retain verbatim. Records are the current
user, assistant, and tool-result turns, including an existing handoff summary;
they exclude session metadata and turn boundary events. The preview uses the same
cut as `/compact`, keeps tool calls with their results, and works offline without
a model request or history changes. Retained counts exclude the new summary that
`/compact` would insert. A short conversation reports zero records to summarize.

Use `/pin <constraint>` to retain an explicit user constraint verbatim in every
following model request, including after repeated manual or automatic compaction
and session restart. `/pin` lists the current pins. Exact duplicates are ignored;
ordinary prompts, assistant responses, and tool results are never pinned
automatically. Pins remain user content and count toward request capacity.
`/new` starts a conversation without the previous pins.

### Undoing

In a git repository `/undo` takes back the last turn that changed files, one turn each
time, and `/redo` brings it forward again. It goes through the session's checkpoints, which
hold what commands changed too, and lists each file with what happens to it: `delete` for a
file the turn created, `restore` with the lines that come back and go for one it
changed or deleted.

Without a git repository `/undo` restores each file that a file tool changed to its state
before this session first changed it, all of them at once, and removes the files the session
created. What commands change is not tracked there, and there is no `/redo`.

Use `/undo preview` to see affected file paths and diffs from current contents
to the bytes `/undo` would restore. It leaves files and the mutation journal
unchanged and works offline.
Renames show both paths. Binary files show a difference notice and byte counts;
files that cannot be read show a per-file error. A file you saved
between two changes of the session goes back to that first, and with another `/undo` to
before the session changed it. One that changed after the session's last change to it is
named, and only `/undo confirm` replaces it, for good. A session
that `/fork` or `/rewind` starts has nothing to undo yet: `/resume` the earlier one to
take back what was done there.

Going back takes away what the session's turns changed and nothing else. What changed
between two turns, or since the last one, is yours: a file only you touched stays as it is,
also with several `/undo` in a row. A file you had changed before a turn did goes back to
your version, and so does one you saved while the turn ran, if the turn had not touched it
before. One the turn did not touch at all stays. A command can change any file, so what
changed while one ran is taken for its work and goes back with the turn; what you saved at
another time is yours, and so is what another session in the same folder changed with its
file tools.
Where you changed a file after a turn had, also while that turn still ran, nothing is
written: the file is named, and
`/undo confirm`, `confirm` after `/rewind` or `--force` goes ahead. The same holds for what a
turn changed that was cut off by a crash, since nothing says which changes were its own, and
for a file you saved while tests ran after the turn had edited it. The
files as they were are kept in any case, and `/redo` brings them back.

`rune session restore --dry-run` says the same, and with
`--json` gives it as each change's `action`. It goes back to before a turn with
`--turn <n>`, or to one checkpoint with `--checkpoint <id>`, the id Rune prints when
it takes one in the middle of a turn. When a
turn changed the ignore rules, going back keeps what the older rules cover, and the
list says `keep` for each such file. A restored file has the permissions it had, so one
only you could read is not opened to others. On Windows a file that may only be read keeps
that mark, unless it was gone and a checkpoint had it.

Some files are in no checkpoint: those git ignores, those in a repository inside the project
such as a submodule, those over 2 MiB, private ones, and files outside the project.
Before a file tool changes one, or a command that names it, or a folder it is in, deletes,
moves or overwrites it, Rune keeps
what it holds in the session's folder, up to 5,000 files and 64 MiB for a turn and 256 MiB for
a session, and
the same `/undo` and `/redo` cover it. What such a command makes, as at the place it moves a
folder to, goes with it. Of a private file and of a `.env` file nothing is
written there: they are kept in memory, so only until you leave. Of a folder that is removed,
a repository inside it is not kept, nor are `node_modules`, `__pycache__`, a cache such as
cargo's `target` or a Python environment, which a tool can make again. A link comes back as a
link, but on Windows it is only named.

What undo will not bring back is said under the turn that did it: `undo does not cover
data/repo/ (it is a repository of its own)`. A file that cannot be put
back is listed as `not restored`, with the reason, the first line then counts the files
(`restored 1 of 2 files to before turn 3`), and the model is told which ones. `--json` has them
under `not_restored`. A nested repository itself is never put back to another commit, which is
said too. Once what kept a file from going back is solved, another program having it open for
one, the next `/undo` puts back that file and nothing else, also after a restart, and `/redo`
does the same the other way; `/undo confirm` goes on without it. A file that is still not back
is named again with each `/undo`. An undo that was cut off is finished the same way.

Rune cannot know what a script or a program does to files git ignores that its command line
does not name. After one `/undo` says `restored all Rune knows of` in place of `restored the
workspace`. Checks and builds do not count, since what they write can be made again.

A session starts its first checkpoint as it opens. What git tracks is taken over from
the project's own repository, which is only read: the objects the checkpoint needs are
copied into Rune's store, so a later `git gc` takes nothing from it. Files git does not
track are read and stored once, which takes longer the more there are. A home folder or
a whole drive gets no checkpoints, since that would copy everything in it.

Commands such as `/new` and `/resume` do not wait for that first one. `/undo`, `/redo` and
`/rewind` do where there is something to take back, and say so; what you type meanwhile is
kept, and Escape stops waiting.

A turn waits up to 15 seconds for its checkpoint before it changes anything, and then goes
on. Until it is there, Rune keeps what the files hold that file tools change, so the turn
can be undone all the same. After a command it cannot, since that can change any file, and
Rune says so.

A checkpoint holds files byte for byte, whatever `.gitattributes` says about line
endings, encodings or filters. A checkpoint an earlier version took holds what git made
of some of them. Going back to one gives a file the line endings or the encoding it has
now, or those git gives it on a checkout when the file is gone. A file that cannot be
read, because another program holds it, and a repository in the project that has no
commit yet are left out of a checkpoint, and undo leaves them as they are. When git cannot
take the checkpoint at the end of a turn, `/undo` asks before it takes that turn back, since
nothing says any more which changes were its own.

### When a provider refuses or a limit is reached

When the provider refuses a request on policy grounds, the session says so, with the
category if the provider named one, and opens the model list. After you pick a model it
asks whether to send that one the same request, unchanged. Leave the list and Enter on
an empty prompt sends it to the model in use; `/model` and `/retry` do the same by hand.
Nothing is sent, and no model is changed, without your answer.

When a plan or usage limit is reached, or the credit is gone, sending the request again
does not help. The session says so, with the time the limit resets if the provider gave
one. With another provider connected it opens the model list on that one's models, and
after you pick one it asks whether to send the same request there; the conversation goes
along. Enter on an empty prompt tries the provider in use again. A rate limit that
passes soon is waited out as before; one of more than 15 minutes counts as such a limit,
in an editor only when there is another provider to go to.

When the provider said when the limit resets, waiting for it is a choice as well: the row
`go on at 06:34` above the models, or a question when no other provider is connected, with
the day when that is not today. Rune then waits, with the time left above the prompt, and
sends the same request again; nothing that ran before is run again. You can go on typing,
Enter sends a correction along when the turn goes on, and Escape stops waiting. The time
is rounded up to the minute. A computer that sleeps past it goes on when it wakes. If the
limit is still in force then, Rune asks again after 1, 2, 4, 8 and 15 minutes and then
gives up; another limit later is asked about anew. If Rune ends while it waits, resuming
the session offers to continue the turn. Without a time from the provider nothing is
offered: a ChatGPT plan, for one, does not give one that may be relied on.

`rune ask --wait-for-limit <duration>`, such as `90m` or `8h`, does the same with nobody
there, also with `--background`, and so does `rune review`. It is off by default. The
duration is for all limits of the run together, and a wait that would not fit in what is
left of it, or of `--timeout`, is not begun: the run fails at once and says until when it
would have been. `rune sessions` shows such a run as `waiting until 06:34`,
`limit_wait_ms` in the `--json` result says how long it waited, and `--continue-turn`
goes on with one that was ended meanwhile.

Without that flag `rune ask` has nobody to ask, so it fails and
its hint has the command that goes on elsewhere, such as
`rune ask --resume <id> --provider <name> --model <id> "go on"`. An editor session says
the same in the conversation; choose the model in the editor's list. In JSON the
invariant in `error_detail` is `provider_limit`.

### Going back to an earlier message

`/rewind`, or Escape twice on an empty prompt, lists your messages, newest first, and
says which of them led to changed files. For the one you choose, the conversation, the
files or both go back to before it. The conversation goes on in a new session, with the
message in the prompt to edit unless you pick `fork here`; `/resume <id>` returns to the
earlier session, which is left as it was. Before files are restored you see what would
change, files you changed after a turn had named first, and are asked. Files only you
changed stay. When the
conversation cannot go back, the files stay as well. `/redo` brings
them back. A message sent while a turn ran has no checkpoint of its own, so only the
conversation can go back to it, as in a folder that is not a git repository.
`/rewind <n> [conversation|files|both]` does it at once, where 1 is the newest message;
files you changed after a turn had are only replaced with `confirm` at the end. In a
session that reads whole lines, `/rewind` prints the numbered list.

A call you interrupt tells the model that you stopped it and what it had printed
by then. A command left running as a session keeps running. What a command starts with `&`
keeps running after it on Linux and macOS; on Windows it ends with the command. The result
says so either way.

Run `rune help` for everything, or see [COMMANDS.md](COMMANDS.md) for the full
reference.
`rune reference` prints the generated command reference.

### Tools worth knowing about

Models can call `update_plan` with the complete ordered `plan` array of
`{"step": "description", "status": "pending"}` objects and an optional
`explanation`. Status is `pending`, `in_progress`, or `completed`; at most one
step can be in progress. Steps must be distinct after trimming whitespace.
Updates replace the previous plan, and an empty array clears it. Changed
snapshots emit versioned status events, including `plan_updated` records in
`rune ask --jsonl`; identical retries retain the version and emit no update.
Plans are bounded to 64 steps, 1024 bytes per description, and 4096 bytes per
explanation. A plan lasts across turns, compaction and reopening the session, changes
no workspace files, and starts empty in a new conversation.

Models can call `syntax_diagnostics` with `{"path": "fixtures/example.rs"}`
to check one Rust file using local `rustfmt` on PATH. Results include syntax
messages with file, line, and column; syntax errors return a tool error. Valid
syntax reports no diagnostics even if the file needs formatting. The optional
`edition` is `2015`, `2018`, `2021`, or `2024` (default). This checks syntax,
without type checking, compilation, procedural macro expansion, or child module
inspection. Rustfmt configuration is ignored and files stay unchanged. Workspace
path permissions apply. The checker uses the existing process supervisor with
resource limits, cancellation, a 30-second deadline, and bounded output. Optional
`max_bytes` lowers the host output budget; incomplete output has a truncation
marker. Missing rustfmt returns an explicit checker startup error.

`grep_files` shows at most 300 bytes of a line. Of a longer one it shows the part around the
first match, and says how long the line is, at which byte the match begins and how many more
the line has. UTF-16 files with a byte order mark are searched as text, and a line that is not
UTF-8 is read as Windows-1252, as `read_file` does it.

`glob_files` and the `include` of `grep_files` take a glob that counts from the folder
searched. `*` stays within one folder, `**` goes through any number of them, and a pattern
without a `/`, such as `*.rs` or `tests`, holds at any depth. `./src/*.ts` is `src/*.ts`,
and a full path below that folder works too. Commas separate several patterns, as in
`*.ts,*.tsx`, and a folder, `src/`, means every file in it. When no file name passes
`include`, the result says that nothing was searched.

`edit_file`, `write_file` and `apply_patch` check what they wrote and add one line to
their result when a file has a syntax error it did not have before, with the line and
the parser that found it. Nothing is added otherwise, nor for a file that already
failed in the same way. `.json` and `.toml` are parsed by Rune, except `.json` files
that take comments, such as `tsconfig.json`. `.py`, `.js`, `.mjs`, `.cjs` and `.rs`, and
`.sh` outside Windows, are read by `python3`, `node`, `rustfmt` and `bash` when these are
installed: from standard input, only parsed, outside the project folder, never a program
from the project itself, and never downloaded. One call waits at most three seconds for
its checks, and a parser that takes longer is not used again in that run.

The shared agent turn loop spills tool output exceeding `max_tool_result_bytes`
or the remaining `max_turn_result_bytes` into the live conversation's memory.
The model receives a bounded preview with the retained byte count and handle,
including that metadata within both limits. If the limit cannot fit the handle,
the model receives an empty result while the full body is still retained.
Models can call `read_tool_result` with the handle, a byte `offset` (default 0),
and a positive `length` (default 65536). It returns JSON containing `text`,
`offset`, `next_offset`, `total_bytes`, and `eof`. Continue at `next_offset` until
`eof` to reconstruct the full bytes. Pages stay within 64 KiB, the configured
tool cap, and the turn's remaining result budget, including JSON escaping and
metadata. An insufficient budget returns a bounded tool error; start a new turn
to replenish the turn budget. Offsets must be UTF-8 character boundaries.
Embedding callers can also use `History::result_store()` and `Store::read`.
Retention lasts across live turns and compaction. A saved session finds its results again
when it is resumed, and so does one made from it with `/fork`, `/rewind` or `rune session
fork`: both use the same files where the file system allows it, and removing one session
leaves the other its own.
A saved session's store keeps up to 64 MiB on disk and about 8 MiB of it in
memory, reading older results back from their files; a run that saves nothing
keeps up to 16 MiB, all in memory. Past that the oldest results are dropped,
and reading one says so.

## Design

- **Small and fast.** Binary size and startup are budgets enforced in CI, not
  aspirations. The argument and configuration paths never load the agent runtime.
- **Shell-like output.** The session renders inline and preserves terminal
  scrollback. Ctrl-O opens a full transcript snapshot on the alternate screen,
  including recorded tool arguments and result bodies. Up/Down scroll by row,
  Page Up/Page Down by page, and Home/End jump to the beginning/end; at the end it
  follows new output while a turn runs. `/` searches, and `n` and Shift-N go to the next
  and the previous match. Tab/Shift-Tab selects an entry, Space or `e` expands or collapses
  it (up to 1 MiB of a result) and Shift-E all of them. `v` opens everything in your
  pager. Escape, `q` or Ctrl-O closes it with the draft and caret preserved.
- **Permission first.** Every sensitive action passes a policy gate, and
  `rune permissions --explain` says exactly which rule decided it. Without it the command
  lists the mode and your own rules, and with `--all` the built-in ones too.
  `rune permissions --simulate sequence.json` replays an ordered JSON array of
  recorded policy calls, for example
  `[{"tool":"read_file","target":"src/main.rs"},{"tool":"shell","target":"pwd"}]`.
  Each entry supplies the tool name and its resolved permission target, with
  `""` for tools without a target. The simulator reports every outcome, deciding
  rule and layer without running tools, prompting, reviewing, or writing
  approvals or session state. `--json` includes the considered rules and both
  the policy decision and effective outcome, which differ where `full-access` does not ask.
  Calls use the current workspace, mode and rules; earlier calls create no
  grants. This previews permission policy only, not sandbox enforcement or tool
  argument validation. Recordings must be regular JSON files of at most 1 MiB.
- **Sandboxed execution.** Commands run under the platform sandbox where one
  exists. `rune doctor` reports what your host can enforce.
  `rune sandbox explain -- 'git status'` previews the backend, writable roots,
  network decision and protected paths with sources, including nested repository
  config and hooks and absent macOS hooks destinations, without running the
  command. The preview uses the current workspace and configured additional
  directories (`--add-dir` adds roots;
  `--no-additional-dirs` ignores saved roots).
  Sandboxed commands have no network access unless `--network`,
  `RUNE_NETWORK=1` or `shell_network = true` in the user configuration allows it
  (`/network on` in a session); `--offline` overrides all three. `network_hosts`
  allows single hosts instead ([Hosts commands may reach](#hosts-commands-may-reach)).
  Permission modes never grant network access. A failed command whose output looks like a blocked
  connection says so and names `--network`. `sandbox explain` previews the policy,
  also with `--external-access`; `--json` emits the same report.
  Refused commands apply no protections; an unsandboxed fallback has unrestricted
  access. This explains sandbox policy, independently of command approval.
- **Offline mode.** `--offline` refuses provider requests, disables web tools,
  skips remote MCP connections in CLI checks and restricts sandboxed shell
  networking. Local MCP processes and unsandboxed commands have separate limits
  described below.
- **Local.** Sessions, usage, and credentials stay on the machine.

## What leaves this machine

No telemetry and no analytics. Rune contacts only: the model provider you
configured; `lite.duckduckgo.com` with the query when the model searches
(`web_tools = false` turns the web tools off); a URL the model fetches, after
you approve its domain; `api.github.com` once a day in interactive sessions to
look for a newer release (`auto_upgrade = "off"`); `models.dev` for the public
model catalog when its cache is missing or a day old; and the MCP servers you
configured. `--offline` stops all of these except a loopback provider and local
MCP servers. [`site/pages/network.md`](site/pages/network.md) lists every host,
what is sent, and the setting that turns it off; `scripts/check_network_hosts.py`
fails when the source names a host the page does not.

## Offline enforcement boundary

Enable offline mode with `--offline`, `RUNE_OFFLINE=true`, or `offline = true`
in the user configuration. This is enforced at the paths below; it is not a
process-wide network filter. Provider requests to a loopback endpoint
(`127.0.0.1`, `localhost` or `::1`) are still sent, so a locally hosted model
keeps working offline; loopback remote MCP servers are still refused.

| Traffic | Offline behavior | Test evidence |
|---|---|---|
| Model/provider requests and model discovery | Provider transport refuses a non-loopback endpoint before contacting it, with `permission_denied` and no retry delay; a loopback endpoint is still reached. `rune models --offline` reports only the configured model. | [`an_offline_endpoint_refuses_before_any_network_call`, `an_offline_model_list_is_a_policy_refusal_before_any_network_call` and `an_offline_loopback_endpoint_is_still_reached`](crates/rune-net/src/transport.rs); [`offline_mode_produces_no_connection` and `offline_mode_still_reaches_a_loopback_server`](crates/rune/tests/egress.rs); [`offline_works_with_a_local_server`](crates/rune/tests/ollama_endpoint.rs); [`listing_models_offline_reports_the_configured_model_without_a_request`](crates/rune/tests/cli.rs); [`an_offline_turn_refuses_without_fetch_calls_or_retry_delay`](crates/rune-agent/tests/turn_loop.rs) |
| Web fetch and search | The CLI installs neither web backend and keeps the tools denied, even with `web_tools = true`. | [`an_offline_run_gets_no_clients`](crates/rune/src/web_client.rs); [`an_offline_run_does_not_enable_the_web_tools`](crates/rune/src/permissions.rs) |
| Image analysis | The CLI omits the vision backend and labels the tool unavailable, even with `vision_model` set. Configured tools also refuse an offline execution context before reading images. | [`absent_configuration_and_offline_runs_have_no_vision_client`](crates/rune/src/vision_client.rs); [`an_offline_context_does_not_reach_a_configured_backend`](crates/rune-tools/src/vision.rs) |
| Remote MCP over HTTP or SSE | `rune mcp list`, `rune mcp check` and interactive sessions skip remote declarations before resolving credentials or connecting, including approved loopback servers. Online interactive sessions connect approved, enabled HTTP servers; SSE remains unsupported there. | [`pending_rejected_disabled_and_offline_servers_are_never_contacted` and `check_respects_trust_disabled_and_offline_states_without_contact_or_expansion`](crates/rune/tests/mcp_list.rs); [interactive HTTP MCP fixture](crates/rune/tests/mcp_http.rs) |
| Local MCP over stdio | Approved, enabled servers still start during offline listing, checking and interactive sessions. These child processes do not use the shell sandbox; their own network traffic remains unrestricted by Rune offline mode. Project trust approval authorizes startup, not network isolation. | [`approved_stdio_can_start_during_offline_listing`, `check_local_stdio_works_offline_without_a_provider` and `offline_stdio_mcp_can_send_network_traffic`](crates/rune/tests/mcp_list.rs); [interactive MCP fixture](crates/rune/tests/mcp_stdio.rs) |
| Shell commands | Offline mode disables the sandbox's network grant and `network_hosts`, overriding external access and full-access permission mode. Linux uses a network namespace; macOS generates a network-denying Seatbelt profile. Without a usable sandbox, commands are refused unless `--allow-unsandboxed` permits fallback. That fallback has no network isolation, including offline. | [`offline_shell_policy_restricts_network_even_with_external_access` and `an_offline_full_access_shell_cannot_reach_a_local_fixture`](crates/rune-tools/src/shell.rs); [sandbox profile and argv tests](crates/rune-exec/src/sandbox.rs); [`offline_shell_fallback_requires_opt_in_and_applies_no_isolation`](crates/rune/tests/egress.rs) |

Linux CI requires a live socket-connect smoke check with source editing:
`RUNE_REQUIRE_LINUX_SANDBOX=1 cargo test -p rune-exec --test linux_network live_linux_network_isolation -- --exact --nocapture`.
It proves the loopback fixture is reachable, refuses its connection in the
sandbox, verifies a source edit, and checks an explicit sandbox network grant.
Missing or unusable isolation fails this gate with its reason. Local runs without
`RUNE_REQUIRE_LINUX_SANDBOX=1` report unavailable isolation and skip the live check;
policy and generated-argument tests still run. Use `rune doctor` and
`rune sandbox explain --json -- 'command'` to inspect your host's capability
and the resolved policy. For isolation of local MCP processes or an unsandboxed
fallback, apply an external OS/container network restriction.

Library hosts must carry offline settings into provider endpoints and shell
execution contexts and omit web backends themselves. The MCP `Client` has no
offline switch: hosts must filter remote configurations before `connect_all`
and arrange any isolation required for stdio children. Host-supplied backends
and child processes do not acquire offline enforcement merely by using Rune.

## Unsafe code boundaries

The [workspace lint](Cargo.toml) denies unsafe code by default and permits
documented exceptions at the reviewed boundaries below. This describes Rune's
own code, not unsafe code inside dependencies.

The native binary on Unix has one unsafe call site:
[`pre_exec` child setup](crates/rune-exec/src/command.rs). It runs in
the child between fork and exec under an async-signal-safe contract: resource
limit syscalls and, for Linux PTY sessions, `setsid` and controlling-terminal
setup, no allocation or locks, and an error returned if setup fails. This site
is excluded on non-Unix targets.

The C library has unsafe FFI sites in its
[exported entry points](crates/rune-capi/src/lib.rs): each reads borrowed
NUL-terminated strings, takes back a handle it boxed in `rune_open`, or calls
the host's callback. A panic is caught at every entry point and never unwinds
into the host. The contracts are in
[`rune.h`](crates/rune-capi/include/rune.h).

The WASM module has separate unsafe FFI sites in its
[page imports and exported entry points](crates/rune-web/src/exports.rs),
compiled only for [WASM targets](crates/rune-web/src/lib.rs). Imports pass raw
pointers and lengths: the host must copy input bytes before returning, retain
no pointers, and keep writes within buffer capacity. A reported body length
larger than that capacity returns an `InvalidData` I/O error before consumers
can slice the buffer.
Staged response heads, shell replies and answers from the page's own tools are
checked before allocation against the WASM configuration's `max_bridge_bytes`
cap (default 1 MiB per reply). Oversized heads return a `transport_failure`;
oversized shell replies produce a failed tool result with exit status 127, and
an oversized tool answer a failed tool result. Rejected replies never reach
`take`.
Staged replies use `take` to copy into an allocated buffer. Exported string
arguments must come from `rune_alloc` with exactly the allocated length;
`argument` takes ownership and frees them once, so the host must not reuse them.
The module's local unsafe allowance, per-call safety comments, and exported
safety contracts document this boundary. Native tests do not validate these
WASM FFI obligations; the WASM fixture smoke check and its browser-testing
limits are described under [Contributing](#contributing).

On Windows, [atomic file moves](crates/rune-exec/src/rename.rs) call
`MoveFileExW` with live, NUL-terminated UTF-16 path buffers and zero flags.
This keeps no-replace renames atomic without enabling copy/delete fallback.
Each command runs in a [job object](crates/rune-exec/src/job.rs): creating it,
setting its kill-on-close limit, assigning the child's live process handle,
listing its processes and terminating it are FFI calls on the job handle, which
is owned and closed exactly once.
The [Windows sandbox](crates/rune-exec/src/container/system.rs) looks up the
container functions of `processmodel.dll` when it is chosen, passes them a live
policy buffer, and starts the command with a list of attributes whose values
outlive it. It also asks for the current process's own token, to confirm that it is
contained.

## Configuration

Five layers, highest first: command-line flags, `RUNE_*` environment variables,
the project file `.rune.toml`, the user file at `$XDG_CONFIG_HOME/rune/config.toml`,
then built-in defaults.

The default locations:

| | Configuration | State (sessions, usage, credentials) | Data (skills, themes) |
|---|---|---|---|
| Linux and macOS | `~/.config/rune` | `~/.local/state/rune` | `~/.local/share/rune` |
| Windows | `%APPDATA%\rune` | `%LOCALAPPDATA%\rune` | `%LOCALAPPDATA%\rune\data` |

`XDG_CONFIG_HOME`, `XDG_STATE_HOME` and `XDG_DATA_HOME` move them on every
system, and `RUNE_HOME` moves the state. On Windows, any `XDG_*` variable or an
existing `~/.config/rune` keeps the first layout, so an earlier setup is not
moved; `rune doctor` says where new installs keep it.

Set `RUNE_CONFIG` to use a different user configuration file. Workspace edits
and provider selections read and write that file. An empty or unset value uses
the default path.

A project file may hold `account`, `context`, `limits`, `max_agent_steps`, `max_tool_result_bytes`,
`permission`, `provider_order`, `provider_strict` and, for information only,
`network_hosts`. A user setting placed
there is ignored and reported rather than applied, because a repository can be
changed by anyone who can open a pull request.

```sh
rune config --explain       # where each setting came from
rune limits --json          # every limit and its source
rune prompt --show          # the exact instructions the model receives
rune status                 # show the resolved configuration and runtime state
rune config set effort high # write one value; `unset` removes it, `get` prints it
rune config edit            # open the file in your editor
```

`rune config set` writes settings that hold one value; lists and tables are edited in the
file. `rune config set provider NAME` goes to another provider: `base_url` and `api_key_env`
become those it was connected with, or go, so that no key is sent to the address of the
provider before. `rune prompt --tools` prints the tools the model is offered.

`rune workspace <list|add <path>|remove <path>|clear>` manages additional workspace
directories, which the file keeps as `additional_directories`.

Limits stand in a table of their own, in the user file or the project's.
[COMMANDS.md](COMMANDS.md#limits) lists them all:

```toml
[limits]
session_spend_cents = 500
provider_max_attempts = 5
```

### More settings

`rune config --explain` lists every setting, and so does the
[configuration page](https://rune.heyaadi.com/docs/configuration.html). These are
described nowhere else here:

| Setting | Values, the default first | What it does |
| --- | --- | --- |
| `fast_mode` | `false`, `true` | ask for the provider's fast mode, as `--fast` does; it has a higher price, which is the one shown |
| `provider_order` | a list | upstream providers to prefer behind OpenRouter and Vercel AI Gateway, in order |
| `provider_strict` | `false`, `true` | use only those in `provider_order` |
| `compaction_model` | the session's model | the model that summarizes a conversation too large for its own, or of a model whose window is not known |
| `child_model`, `child_effort` | the session's | the model and effort of [subagents](#children-on-another-model); `provider::model` names one of another provider |
| `plan_model` | the session's | the model of [plan mode](#objectives-plans-and-approvals); `provider::model` names one of another provider |
| `checkpoints` | `true`, `false` | record the project at each turn of a session, so that `/undo` covers commands too |
| `cache_warming` | `false`, `true` | keep a Claude model's prompt cache alive while a session is idle; costs a small request every 4.5 minutes, for up to 27 minutes |
| `model_catalog` | `true`, `false` | download the published prices and context windows when they are missing or a day old |
| `session_titles` | `true`, `false` | name a session after its first prompt |
| `banner` | `true`, `false` | open a session with the version, the folder, the instruction files that are read and the last session here |
| `statusline` | all but `workspace` and `session` | the fields of the status row, the most important first: `mode`, `queued`, `agents`, `model`, `effort`, `branch`, `context` (amber from 80%, red from 95%), `cost`, `unsandboxed` (shown as `no sandbox`), `net`, `mcp`, `tasks`, `workspace`, `session` |
| `terminal_title` | `true`, `false` | show the session and its state in the title of the window |
| `terminal_status` | `true`, `false` | tell a terminal that shows it, and Herdr, what the session is doing; see [Saved sessions](#saved-sessions) |
| `notify` | `auto`, `bell`, `off` | tell you that a turn ended or waits for you while the terminal is in the background |
| `reasoning` | `collapsed`, `tail`, `full` | how the model's reasoning is shown |
| `collapse_tool_calls` | `true`, `false` | show a group of tool calls as one line |
| `hyperlinks` | `auto`, `on`, `off` | make file names in tool lines links |
| `color` | `auto`, `truecolor`, `256`, `16`, `none` | how many colours to use |
| `motion` | `full`, `reduced` | an animated or a still progress sign |
| `ambiguous_width` | `1`, `2` | columns of an East Asian character whose width is not fixed |

An entry of `[models.<provider>]` may also hold `max_output_tokens`, the longest answer to
ask for.

### Environment variables

Most settings with one value have a variable, `RUNE_` and the name in capitals, such as
`RUNE_EFFORT`; the configuration page names each. An empty one counts as not set. The
others:

| Variable | Meaning |
| --- | --- |
| `RUNE_CONFIG`, `RUNE_HOME` | the configuration file; the folder for state |
| `RUNE_NETWORK` | as `shell_network` |
| `RUNE_ADDITIONAL_DIRS` | as `additional_directories`, separated as in `PATH` |
| `RUNE_LIMITS` | limits as `name=value`, separated by commas |
| `RUNE_MODEL`, `RUNE_CONTEXT_WINDOW`, `RUNE_MAX_OUTPUT_TOKENS` | the model, its window and its longest answer |
| `RUNE_TRACE` | as `--trace` |
| `RUNE_MCP_LOGIN_NO_BROWSER=1` | `rune mcp login` prints the address instead of opening a browser |
| `RUNE_NO_PROBE=1` | do not ask the terminal what it can do, or its background, when a session starts |

### MCP server declarations

`rune mcp add` writes these for you. In the user configuration each server is a table:

```toml
[mcp_servers.github]
command = "github-mcp-server"
args = ["stdio"]
env = { GITHUB_TOKEN = "${GITHUB_TOKEN}" }
tools = ["search_issues", "get_issue"]

[mcp_servers.docs]
url = "https://mcp.example.com/v1"
headers = { X-Team = "${TEAM}" }
required = true
```

| Key | Meaning |
| --- | --- |
| `command`, `args`, `env` | a program started on this machine, its arguments and variables |
| `url`, `headers` | a server reached over HTTP, and headers to send |
| `enabled` | `false` keeps the declaration without starting it; default `true` |
| `required` | `true` stops the session or the run when the server does not start; default `false` |
| `tools` | the tools to offer; absent offers all |
| `oauth_client_id`, `oauth_scope` | for `rune mcp login`, when the server does not register clients by itself; user configuration only |

A name has 1 to 32 letters, digits, `_` or `-`. `${VAR}` is read from your environment and
`${VAR:-text}` has a default. An `Authorization` header needs a variable without one, as in
`Bearer ${TOKEN}`; then `rune mcp login` is not used for that server. A project declares its servers in `.mcp.json` at its root,
with the same keys under `mcpServers`:

```json
{"mcpServers": {"docs": {"command": "npx", "args": ["-y", "docs-server"]}}}
```

They start only after `rune projects approve`. A server of yours with the same name comes
first, and the project's is skipped with a warning.

### Agent profiles

An agent profile is a named set of choices for a session: a markdown file with a
frontmatter block, whose body is extra instructions. Keep project profiles in
`.rune/agents/<name>.md` and your own in `agents/<name>.md` under the
configuration directory; a project profile shadows a user profile of the same
name.

```markdown
---
description: Reviews changes without editing
model: review-model
effort: high
permission_mode: ask
tools: [read_file, grep_files, glob_files]
---
Review the requested code and report findings. Do not edit files.
```

`description` is required. `model`, `effort` and `permission_mode` take the
values the settings accept, and `tools` is an allow list of tool names; without
it every tool is offered. An unknown key is reported and ignored. `rune --agent
<name>` starts an interactive session or `rune ask` with a profile, and a flag
such as `--model` still wins over the profile's value. In a session, `/agent`
lists the profiles and `/agent <name>` switches to one: the model, effort and
permission mode change as their own commands would change them, the advertised
tools narrow to the list, and the model is told of the switch in an update. A `model`
of another provider, `provider::model`, is for subagents: a session is started with such
a profile only on that provider. The
body goes after the instructions the session opened with, so choosing a profile
leaves the cached front of the prompt as it was. A project profile cannot ask
for `full-access` unless you approved it with `rune projects approve`, and in an approved
project one that was added or changed since is refused until you approve it again.
`rune agents` lists every profile and role with the file it came from.

Interactive `subagent` calls can select a project role using
`{"action":"run","agent":"reviewer","task":"Review the parser"}`. Save its
definition in `.rune/agents/reviewer.json` in the active workspace:

```json
{
  "instructions": "Review the requested code and report findings without edits.",
  "tools": ["read_file", "grep_files", "glob_files"]
}
```

Both fields are required. Role instructions are appended to the parent's
instructions, followed by the call's optional `instructions` brief. Tool names
intersect the parent's advertised tools, the tools captured at admission, and
the registered read-only tools. A role cannot grant permissions, expand roots,
or bypass parent policy or hooks; `tools: []` permits no tools. Each call starts
a separate child of at most 64 model steps, so a role can be reused. A child compacts its own conversation
as a session does, and checks the run's or the session's spending limit before
each request; what it spends counts toward it at the price of the model it runs
on. A child stopped by a limit or a failure returns what it has said so far and
the calls it made, with the reason. Child messages and nested delegation are
unavailable. The terminal, `rune ask` and editor sessions can start children; the
SDK, the C library and the browser build do not offer the tool.

#### Children on another model

A child runs on the session's model until you choose another. An expensive model then
need not read files itself:

```toml
child_model = "deepseek::deepseek-flash"    # or "deepseek-flash", on deepseek itself
child_effort = "low"                        # optional
```

`RUNE_CHILD_MODEL` and `RUNE_CHILD_EFFORT`, or `--child-model` and `--child-effort`,
do the same for one run. `provider::model` is how an editor's list of models writes it as
well. The most specific choice wins: `model` and `effort` in the call, then those of the
[agent profile](#agent-profiles), then these settings, then the session's own. An effort
the model does not take becomes the nearest one it does.

Setting it starts no child by itself. The agent is told in its tools which model children
run on, that finding and reading are worth handing over, and that edits, short reads and
judgment are not. Without the setting requests are what they were. A child costs
requests of its own, and the agent waits for it. Measured on twelve tasks of about 60,000
input tokens each (Sonnet 5.6 with readers on Haiku 5.5, two runs of each): with the setting
alone no child was started; told in `AGENTS.md` to hand all reading over, the agent did, solved
as many tasks within one, cost about the same (6% more, give or take 10) and took two and a half
times as long. So expect a saving only where there is far more to read than that.

- **The other provider's own.** The requests of a child there have that provider's key,
  address, format, headers and `data_policy`, and keep to its window, prices, timeout and
  prompt cache. `RUNE_CONTEXT_WINDOW`, `RUNE_MAX_OUTPUT_TOKENS` and fast mode are meant for
  the session's model and do not reach it. What the child reads goes to that provider.
- **Connected first.** The provider has to be connected with `rune connect`, or be a preset
  whose key is exported. If it is not, Rune says so at the start. A child that cannot run
  there, because of that, an unknown model or offline mode, is not started and sends
  nothing: the agent is told why, and how to run it on the session's model instead. Rune
  never does that by itself, since it costs more than you chose. A model Rune does not know
  there is first looked up in that provider's list.
- **Your choice alone.** `.rune.toml` cannot set it, and a profile of the project cannot name
  another provider. A call that names a provider you have not chosen for the session or for
  children asks you, in `auto` mode too; `rune ask` refuses it. A rule for `subagent` with
  `match = "deepseek::*"` allows it, and so does `full-access`.
- **Shown.** The list of children, their lines and the result name the model and provider.
  `/cost` has a row such as `deepseek-flash on deepseek`, `rune usage` names the provider when
  there is more than one, and `rune ask --json` has `subagent_usage`. A spending limit counts
  the session and its children together.

A child that is continued stays on the model and provider it started with, whatever is
set by then. Background children and children that change files work the same way there.

#### Children that change files

A child reads and searches. With `"write": true` in the call it is also offered
the edit tools and `shell`, and works in a private copy of the project:

- The copy is made with git under Rune's data folder (`copies/`), never inside the
  project. It holds every file git tracks or would track, as it is on disk now,
  uncommitted and untracked work included. Files git ignores are left out, so
  installed packages and build output are not there, and so are private files, the
  built-in ones and those in `private_files`: they stay as private at their place in
  the copy, and a file a child puts there never comes back. Its history is the project's,
  but its commits, stashes and branches stay in the copy and go with it; the parent is told
  when it committed. Making it changes nothing
  in the project or its repository. It needs a repository with at least one commit,
  and at most 200,000 files and 2 GiB that git does not ignore.
- Every call is decided by the session's mode, rules, reviewer and prompts, as the
  agent's own calls are. A rule about a project path covers the same path in the
  copy. The child can read folders added to the session but change only its copy, its
  commands are held by the same sandbox and the same `network_hosts`, and hooks run
  in the copy. Tools of MCP servers and custom tools that change things are not
  offered to it. A question about one of its calls, or about a host its command was
  refused, says which child asks.
- When the child is done, its changes are brought back at once, as one change: they
  are shown under the call, counted in the changed files and the verification of the
  turn, and taken back by undo. `rune ask` takes a checkpoint first and prints how to
  go back to it. A check the child ran in its copy does not count as one of the
  project. What tools make again, such as `__pycache__`, installed packages and
  caches, stays behind also where no `.gitignore` names it. A secret the child was
  shown as a mark comes back as the value the file holds.
- If one of these files changed in the project meanwhile, or a rule refuses to write
  one, nothing is brought back and no file is touched. The result names the files and
  the folder of the copy, which is kept. A child that failed, was stopped or reached
  its step limit brings nothing back either and says where its changes are.
- A copy is removed once its changes are in the project or when there are none. One
  that a crash left behind is removed when the next copy is made, unless it holds
  changes that were not brought back. `rune doctor` lists the folders that do; delete
  one yourself when you no longer need it.

#### Continuing a child

`"continue": "child-1"` with a new `task` gives it to an earlier child of the same
session, by the name its result carries. It keeps its conversation, instructions,
role, model and effort, so `agent`, `instructions`, `model` and `effort` are refused
beside it; `write` can be given to change what it may do and otherwise stays as it
was. A child that changes files gets a new copy of the project as it is now. When its
last changes were not brought back it goes on in the copy that holds them: what the
project changed since is taken over, a file both sides changed stays as the child has
it, and the project's version of that file is put under `.git/rune-project/` in the
copy for the child to work in. Its changes then come back like any others. The last
eight children are kept, for as long as the process runs and the session is open.
When the session moves to another provider they go along, on the model it moved to; one
that ran on a provider of its own stays there.

#### Children in the background

With `"background": true` the call returns at once and the agent goes on with other
work. When the child is done, its result is given to the model as a new message
before the next request; no earlier message is changed, so the prompt cache holds.
Its changes, if it makes any, are brought back at that same moment, while no other
tool runs. At most four children work in the background at once and more wait their
turn. While they work the list of subagents shows them, and stopping or steering one
leaves the others alone.

A turn never ends over children that are still working. When the model has nothing
left to do, the turn waits and goes on with each result as it comes; a message sent
meanwhile is answered at once. A turn that ends for any other reason, because it was
interrupted or reached its step, time or spending limit, stops them all. Nothing they
did is brought back then: a line for each says that it was stopped and where its
changes are, and in a session the next turn begins by telling the model the same, so
it can go on with `continue`.

Up to four children of one reply run at the same time. Two that change the same file
conflict: the first to finish wins, and the other is kept. A plan-mode session cannot
start children.

Role names use 1 to 64 ASCII letters, digits, hyphens, or underscores. Definitions
must be regular UTF-8 JSON files under real `.rune/agents` directories; symbolic
links, missing roles, malformed files, and unknown fields are refused before
starting a child. Files are capped at 32 KiB, instructions at 16 KiB, and tool
lists at 128 unique names of at most 128 ASCII bytes each. Definitions only supply
instructions and a tool ceiling; they cannot configure executable hooks or policy.

An agent profile works as a role under the same name. Its body is the role's
instructions, its `tools` list the ceiling (absent keeps every inherited tool),
and its `model` and `effort` apply when the call names none; in a profile of your own the
model may be one of [another provider](#children-on-another-model). A child stays
read-only whatever its permission mode says. When `reviewer.md` and
`reviewer.json` both exist, the profile is used and a notice names both files.

While children run, the status row shows `N agents` and Ctrl-X (the rebindable
`agents` key) opens a list of the turn's children with each one's name, state,
elapsed time, tokens, model when that is not the session's, and task. Enter shows the
chosen child's transcript, kept
current while it works; `k` stops that child alone, and the parent hears that
it was stopped; `s` sends it one line of steering, read at its next step. An
approval a child raises names it on its card. Accessible output has no chip
or list; it prints `Notice: agent <name> started: <task>` and a line when the
child finishes, fails or is stopped, with its time and tokens.

A user-defined pre-tool hook can veto an otherwise policy-approved call in
interactive sessions, `rune ask`, review, and delegated child calls. Configure
one command in the user file; project `.rune.toml` cannot enable it:

```toml
[pre_tool_hook]
name = "protect generated files"
argv = ["/usr/local/bin/rune-tool-guard"]
timeout_ms = 5000
```

Rune invokes the explicit argv in the workspace directory, without an implicit
shell, once per eligible call before tool execution, including concurrent reads.
The command receives `RUNE_PRE_TOOL_CALL`, a JSON object with `event` set to
`pre_tool`, the call `id`, tool `name`, and decoded `arguments`. Input is limited
to 32 KiB. The command gets the normal minimal command environment, excluding
provider credentials, and the same event as a JSON payload on standard input
(see Hooks below). It runs with the user's authority; only configure commands
you trust.

Exit successfully and print exactly one JSON decision on stdout:
`{"decision":"allow"}` or `{"decision":"veto","reason":"generated file"}`.
A veto prevents execution and records an error result paired with the original
call, naming the hook and its reason in the result and denial event. A hook
cannot override policy refusals. Invalid output, nonzero exit, oversized stdout
(over 4 KiB), or a deadline failure also holds the call with the hook's name.
The deadline defaults to 5 seconds and accepts 1 to 60,000 milliseconds.
Cancellation stops a running hook through the existing process supervisor.

A user-defined post-tool hook observes each finalized result once, in request
order, including concurrent reads, retained-result reads, refused calls, and
errors. Configure it in the user file; project files cannot enable it:

```toml
[post_tool_hook]
name = "record tool activity"
argv = ["/usr/local/bin/rune-tool-observer"]
timeout_ms = 5000
```

The command receives `RUNE_POST_TOOL_RESULT`, a JSON object containing `event`
(`post_tool`), `id`, `name`, `executed`, `is_error`, `output`, and
`output_truncated`. Rune applies result budgets first, redacts the active provider
credential and credential-shaped content, and truncates the redacted output to
4 KiB at a UTF-8 boundary. JSON results also redact nested credential fields;
counts such as `max_tokens` and `input_tokens` are kept.
Arguments are omitted. The complete event is limited to 32 KiB.

Post-tool commands use the same workspace directory, explicit argv, minimal
environment, payload on standard input, and user authority as pre-tool commands. Their output
is captured with a 4 KiB bound per pipe and ignored. Nonzero exits, invalid hook
configuration, and timeouts report a named warning without changing the tool
result or retrying the hook. The deadline defaults to 5 seconds and accepts
1 to 60,000 milliseconds; timeout and cancellation stop the supervised process
group. Cancellation also skips hooks for pending results. Ask, review, interactive
sessions, and delegated child calls support it.

Shell commands get a minimal environment, not Rune's own: the system,
locale, toolchain, proxy and certificate variables, plus the build and test
settings a task sets (`CI`, `PYTHONPATH`, `NODE_PATH`, `LD_LIBRARY_PATH`,
`CARGO_TARGET_DIR`, `RUSTFLAGS`, `GOFLAGS`, `JAVA_TOOL_OPTIONS`, `CC`, `CFLAGS`,
`MAKEFLAGS`, `DOCKER_HOST`, `KUBECONFIG` and the like; the full list is
`ALLOWED_ENVIRONMENT` in `crates/rune-exec/src/command.rs`). Pass more with
`shell_env` in the user configuration, or `RUNE_SHELL_ENV` (comma separated):

```toml
shell_env = ["DATABASE_URL", "MYAPP_*"]
```

Entries are exact names, `PREFIX_*` patterns, or `*` for the whole environment.
A name containing `KEY`, `TOKEN`, `SECRET`, `PASSWORD`, `PASSWD` or `CREDENTIAL`
passes only when listed exactly, and the active provider's credential variable
never passes. A repository's project configuration cannot set `shell_env`. Unless
the environment already sets them, commands get `PAGER`, `GIT_PAGER`, `GH_PAGER`
and `MANPAGER` set to `cat`, `GIT_TERMINAL_PROMPT=0`, `PIP_PROGRESS_BAR=off`,
`TQDM_DISABLE=1` and `AI_AGENT=rune`; a command without a terminal also gets
`TERM=dumb` and `NO_COLOR=1`. On Windows Python gets `PYTHONIOENCODING=utf-8`, unless you
set that or `PYTHONUTF8`, so that it can print any text to a pipe as it can to a terminal.

Sandboxed commands may also write the build tools' caches under the home
directory: `~/.cache`, `~/Library/Caches`, `~/.cargo/registry`, `~/.cargo/git`,
`~/.npm`, `~/.local/share/pnpm`, `~/Library/pnpm`, `~/.yarn`,
`~/.bun/install/cache`, `~/go/pkg/mod`, `~/.gradle`, `~/.m2` and
`~/.local/share/uv` when they exist, plus the directories `GOCACHE`,
`GOMODCACHE`, `npm_config_cache`, `PIP_CACHE_DIR` and `UV_CACHE_DIR` name, and
`$CARGO_HOME/registry` and `$CARGO_HOME/git`. `sandbox_cache_roots` replaces
that list (`sandbox_cache_roots = []` allows none). The home directory itself,
`~/.ssh`, `~/.gnupg`, `~/.config`, `~/.aws`, `~/.cargo/bin`, `~/.local/bin` and
the [private files](#private-files) are refused, and they stay hidden inside every
cache root. `rune sandbox explain` lists the roots and what added each. The Windows
sandbox gives commands none of these unless `sandbox_cache_roots` names them.

On Linux the sandbox also covers the sockets of services that act for whoever
connects, since starting a container is as good as leaving the sandbox: docker, podman,
containerd, CRI-O, libvirt, snap, LXD, Incus, the system bus and your runtime directory
`/run/user/<uid>`. `sandbox_expose = ["/run/docker.sock"]` in the user configuration
leaves one reachable. It needs bubblewrap 0.5 or later.

`allow_unsandboxed = true` in the user configuration has the effect of
`--allow-unsandboxed` on every run: on a machine where no sandbox backend works,
commands run without one, and the footer and `rune status` say so. It never
turns off a backend that works, does not apply once `sandbox = "windows"` is set,
and a project file cannot set it.

### Permissions

The permission mode says what happens to an action no rule decides:

| Mode | Reading and editing the project | Commands | Everything else |
| --- | --- | --- | --- |
| `ask` | runs | asks you | asks you, except for a web search |
| `auto`, the default | runs | known reading, test and build commands run; the rest is [reviewed](#safety-review) by a model, and only what that does not clear asks you | reviewed likewise |
| `full-access` | runs | runs | runs |

A question of the model with its `ask_user_question` tool needs no approval in any mode; a
`deny` or `ask` rule for it holds.

**What Rune asks you stands on a card**, with a coloured bar at the left, above the status
row. A permission, a question of the model and a [finished plan](#objectives-plans-and-approvals)
look alike, and nothing else has that look.

- The first line says what would be done. For a command that destroys something, publishes
  it or changes the machine it also says what the command does, and that part is marked in
  the command (named under the question where there are no colours). The line breaks before
  `&&` and `||` are only for the eye.
- `y` runs it once, `a` allows it for the session, `p` always in this project, `n` or
  Escape does not, and Tab says what to do instead. Nothing is chosen for you: Enter does
  nothing until an arrow has marked an answer. What cannot be remembered, such as a push or
  a deletion, runs with `y` and then Enter.
- Keys typed as a card appears answer nothing. They stay in your message.
- Afterwards one line stays: the row of what was done, with `allowed by you`, or
  `not run: ...` with what you said instead.
- Everything a tool would be told, a task for a subagent and what a file would hold are shown
  to the end. A request taller than the screen leaves its text in the scrollback, whole. The
  question, the reason and the dangerous part stay over the answers, with the number of lines
  above. A window too small for that takes no yes.
- `a` and `p` cover what their row says: this command in this folder, this file, a tool of a
  server whatever it is told, subagents that only read or those that may change files.

No mode asks before an edit in the project: `/undo` takes it back. To be asked all the
same, write a rule for each tool that edits, `edit_file`, `write_file`, `apply_patch` and
`rename_file`, with `match = "*"` and `decision = "ask"`.

**In `full-access` nothing is asked and no built-in rule holds.** A `deny` rule that you or
a project wrote still refuses what it names, for every tool and in subagents, editor
sessions and `!` commands too; an `ask` rule does not ask. What also stays is the sandbox,
the approval of what a project brings, and the separate questions about your own network,
about a host that is not in `network_hosts` and about leaving the Windows sandbox. It is
meant for a machine or a container that holds nothing you would miss.

Set the mode with `permission_mode` in the user configuration, `--permission-mode`,
`/permissions` or Shift-Tab. In the other two modes, rules in `[[permission.rules]]`
decide first, and in `full-access` those that say `deny`. `tool` names a tool, `shell` for
commands or `*` for any; `match` is a command pattern for `shell` and a path glob
for file tools; `decision` is `allow`, `ask` or `deny`:

```toml
[[permission.rules]]
tool = "shell"
match = "make lint *"
decision = "allow"

[[permission.rules]]
tool = "write_file"
match = "migrations/*"
decision = "ask"
```

In a pattern, `*` matches any run of characters and `?` one character. A pattern
that ends in a space and `*` also matches its words alone: `make lint *` covers
`make lint` and `make lint --fix` but not `make lintall`, while `make lint*`
covers all three. Rules Rune saves when you choose to always allow a command, and
its built-in check rules, use the spaced form.

A rule you, a project, a prompt or a session wrote outranks every built-in rule,
so a `deny` for `git*` refuses `git status` although a built-in rule allows it.
Among the written rules the most specific match wins, so a `deny` for `rm *`
refuses `rm -rf x` and leaves every other allow in place. The model is told the
written `deny` rules when a session starts, at most 20 of them with their exceptions,
so it does not spend calls on them; `rune prompt --show` prints what it reads. The
patterns are therefore sent to your provider. The built-in set allows,
in `auto` mode, commands that only read (`ls`, `cat`, `echo`, `which`, `git
status`, `git rev-parse`, `cd`, a toolchain's `--version` and their PowerShell
spellings, and `sed` and `awk` when the program they are given only prints), the
project's own test, build and lint commands, and file edits inside
the workspace; a built-in rule never covers a command that writes through a flag,
an output operand or a redirection, or that starts a program, as `fd -x` does. It looks
past `timeout` with its limit, and for a reading command past variables known to be
harmless, as in `LC_ALL=C sort`; any other, such as `PATH`, `GIT_PAGER` or a name Rune
does not know, keeps the command from being covered. In PowerShell and `cmd.exe` it covers
only lines those shells split as Rune does, so one with `$`, a parenthesis or a quote
after a backslash asks. A file edit still asks, in every mode but
`full-access`, where the file is one a program later runs on its own: anything
under `.git/`, `.github/workflows/`, `.husky/`, `.vscode/` or `.idea/`,
`.gitlab-ci.yml`, `.envrc`, `.mcp.json`, `.rune.toml`, what a shell or a login starts
(`.zshrc`, `.bashrc`, `.gitconfig`, a PowerShell profile and so on), and other coding agents'
settings folders, at the workspace root or below it. In `auto` mode the
[safety reviewer](#safety-review) sees what would be written and may clear it; a rule such as `allow write_file
".github/workflows/*"` answers it for good. A user rule with
`workspace = "/abs/path"` applies only in that workspace. A project file may add
`deny` and `ask` rules freely; its `allow` rules apply only after
`rune projects approve`, and a change to them needs approval again. A project
rule cannot set `workspace` or `saved`, and an empty `match` is reported and the
rule ignored. `rune permissions --explain shell:'npm test'` names the deciding
rule and where it came from: the user file, a prompt, the project file or the
built-in set. When a settings file cannot be read, the answer says that it is left out,
in JSON under `unread_settings`. A rule whose `tool` is the name of no tool of Rune, of no
command tool and of no configured MCP server holds nothing, and is named when a session or
`rune ask` starts and by `rune doctor`. Letters may be large or small, and `Bash` is the
shell tool. The file tools also ask before reading or writing a
[private file](#private-files), and so does a command that names one, whatever
built-in rule would allow it otherwise.

### Project trust

What a repository brings does nothing until you approve it. `rune projects status` shows
what is waiting, and `rune projects approve` approves:

| What | Where | Until then |
| --- | --- | --- |
| MCP servers | `.mcp.json` | not started |
| command tools | `.rune/tools/*.toml` | not offered |
| hooks | `.rune/hooks.toml` | not run |
| `allow` rules | `.rune.toml` | not applied; `deny` and `ask` rules hold at once |
| agent profiles that ask for `full-access` | `.rune/agents/*.md` | refused |
| `account`, [one of your connections](#several-accounts-at-one-provider) | `.rune.toml` | your usual one is used |

Hooks and `allow` rules are listed and asked about one after the other; without a
terminal, or with `--json`, they are approved only with `--yes`. An approval covers what
was there: an MCP server, a command tool, an agent profile, the hooks file and the `allow`
rules have to be approved again when they change, and so does a new one. A session and
`rune ask` name the tools and profiles they leave out for that reason. A project approved
before Rune recorded its tools and profiles needs one more approval, which they say as well.

`rune projects reject` refuses the project and takes back everything an approval gave it;
`rune projects reset` does the same and forgets the decision. A session that is open keeps
what it started with. Approvals are kept in your state directory, so a clone carries none.

### Programs a repository names

Git starts programs that its settings name, for commands that only read as well: a file
monitor, another diff program, a text converter, a filter, a signature check, a hook that
runs when the index is refreshed. Settings in the repository itself come along with a
folder that was unpacked, copied or shared. A clone brings none for itself, but a git
directory can lie among its files.

- Without a sandbox, no built-in rule covers a git command that would start such a program.
  In `auto` mode it goes to the safety reviewer, which is told the setting and its value. It
  counts wherever the command runs: after `cd`, in another folder of the project, and with
  submodules. A rule you wrote yourself still allows it.
- `rune review`, the `git_diff` tool and the other git commands of Rune itself start none of
  them. A file that only such a filter can read shows up as it is on disk.
- Your own settings (`~/.gitconfig`) and those of the machine count as yours. So do
  `core.fsmonitor = true`, which is part of git, and the filters `git lfs install --local`
  writes. A program for the network, such as `core.sshCommand`, counts only for a command that
  uses it: `git ls-remote`, or any that looks at files in a partial clone.

`rune permissions --explain shell:'git status'` says whether the repository you are in has
one. Rune reads these settings and never writes them.

### Private files

One list says what is private, and every part of Rune keeps to it: under the home
directory `~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.azure`, `~/.kube`, `~/.config/gcloud`,
`~/.config/gh`, `~/.password-store`, `~/.netrc`, `~/.git-credentials`, `~/.npmrc`,
`~/.pypirc`, `~/.docker/config.json`, `~/.cargo/credentials`,
`~/.cargo/credentials.toml` and `~/.vault-token`; and Rune's own stored keys, sign-ins
(MCP servers and ChatGPT) and user configuration. Add your own in the user configuration, as paths
under `~`, absolute, or in the project. A folder covers what is in it:

```toml
private_files = ["~/vault", "deploy/secrets", ".env"]
```

- The file tools and commands ask before they touch one. In `auto` mode the
  safety reviewer is told that the call names a private file and cannot clear it: you are
  asked, and `rune ask`, where nobody can be, refuses it.
- A sandboxed command cannot read or write it.
- Without a sandbox that hides them, a command can also read one it does not name, as
  `grep -r key ~` or `cat ~/.*/credentials` does. So no built-in rule covers a command that
  may read in your home directory outside the project, `additional_directories`, the
  temporary folder and downloaded packages; it asks, or is reviewed in `auto` mode. When
  your list has a path in the project, `git diff`, `git show` and `git log -p` ask as well.
  A search of the project itself (`grep -r key .`) as a command does not, and prints what
  it finds there; `grep_files` leaves private files out.
- `grep_files`, `glob_files`, `git_diff` and `rune review` pass it over and say so.
- No checkpoint holds it. What a file tool changed in it can be undone until you leave, and a
  command that would remove it asks.

A project that needs a private file at run time, such as `.env`, cannot read it from a
sandboxed command once it is on the list.

To be asked is not to refuse. A `deny` rule for every tool keeps a file from Rune
altogether, in every mode:

```toml
private_files = [".env"]

[[permission.rules]]
tool = "*"
match = ".env"
decision = "deny"
```

The file tools and a command that names it are refused, and `grep_files`, `glob_files`,
`git_diff` and `rune review` leave it out. What still gets through is a command that reads
the folder without naming the file, such as `grep -r key .`, where no sandbox hides it.

### Secrets

A secret is replaced by a mark before it reaches a model, the session log, a hook or an
export: `[hidden by rune: value of DB_PASSWORD]`, `[hidden by rune: GitHub token]`,
`[hidden by rune: private key, line 1]`. What counts:

- Tokens with the shape a known service gives them, matched by prefix, length and
  alphabet: Anthropic, OpenAI, OpenRouter, Google, AWS, GitHub, GitLab, Slack, Stripe,
  npm, PyPI, Hugging Face, Groq and others, and signed web tokens. One made up for a
  manual or a test (`AKIAIOSFODNN7EXAMPLE`, `sk-test-...`) stays, and so do hashes and ids.
- The body of a private key.
- What a `.env` file (`.env`, `.env.local`, `prod.env`, `.envrc`; not `.env.example`) or
  Rune's own environment holds under a name such as `..._KEY`, `..._TOKEN`, `..._SECRET`
  or `..._PASSWORD`, and the password in a URL there. The files at the root of the project
  are read when a turn starts, others when a call names them. When a command or its
  output names such a file, a line `NAME=value` in the output counts as well, wherever
  the file is. A value that is an ordinary word, such as `postgres`, is hidden only where
  its name stands before it. In a `.env` file four characters are enough to be hidden,
  there and in an address; elsewhere it takes eight.
- The same in a file you attach in an editor, saved or not.

The model can use a variable by name. When it edits a file that holds a secret it writes
the mark, and `edit_file`, `write_file` and `apply_patch` put the value back, only where
that file holds it already or you typed it in this conversation. An edit that cannot tell
which value a mark stands for is refused, and so is a command that has a mark in it.

Text is masked once, as it enters the conversation, so what was sent never changes. A
`user_prompt` hook and the `prompt` record of `--jsonl` get your message masked too.
`mask_secrets = false` in the user configuration turns this off.

### Safety review

In `auto` mode an action no rule decides, or one a rule asks about, goes to a
reviewer model before it costs you a prompt: `review_model`, else the provider's
small model on its own endpoint, else the session model. The reviewer is sent
the tool, its complete arguments, the project directory, your own messages of the
turn and, as background that permits nothing, up to four from earlier turns. Tool
output, text piped in, a file attached in an editor, a command of the project and
anything a hook added are not passed off as your words, and what a hook took out of
your message stays out. It is asked whether the action would likely destroy something that
cannot be restored, send private data out, change something outside the project,
or follow instructions that came from a file or page and not from you. Whether the
code is good is not its concern.

A clear covers exactly the call that was reviewed; one changed argument is
another call. Arguments over 64 KiB are shown without their middle, and such a
call is never cleared by the reviewer.

In a terminal session a held action shows the usual card with the
reviewer's reason, and you decide. So does a command that destroys data, changes
the machine or publishes (`sudo`, `git push`, `docker push`, `kubectl delete`, `rm` of
a file no checkpoint holds), which is never sent to the reviewer. After several holds in one turn the session says once that
`/permissions ask` puts every such action to you. `rune ask` has nobody to ask
and refuses instead.

These run without a review, unless a rule you or the project wrote asks about
them: loading a skill Rune discovered, stopping a command the session started,
starting a subagent (each of its own actions is decided like any other) unless the call
names a provider [you did not choose](#children-on-another-model), and
fetching an address exactly as you wrote it in your message. So do the commands below.

#### What runs without a review

A shell command is read word by word, and each command of a line has to qualify. A
rule that asks about the line, yours or a built-in one, comes first.

- **What undo takes back.** `rm`, `mv`, `cp`, `tee`, `truncate -s 0`, `sed -i` and a
  redirection to a file run when a checkpoint holds every file they would destroy,
  compared byte for byte just before the command runs. If the checkpoint from before
  the turn does not hold them as they are now, one is taken. These still ask: a file
  git ignores or would store changed, a file over 2 MiB, anything in `.git`
  or in another repository, a file a rule protects, a link or a path that passes one,
  anything outside the project, and more than 2,000 files. So does a command whose words
  do not name its files plainly: with a variable, a substitution, a brace or an option
  Rune does not know. `*` and `?` are expanded as the shell would.
- **What only adds.** `mkdir`, `touch`, `cp` and a redirection to a new file run once the
  turn has a checkpoint.
- **What loses nothing.** `chmod +x` on a project file, `rmdir`, and `kill` of a process
  this session started.
- **What the sandbox contains.** Where the platform sandbox is confirmed for that very
  command, with writes confined, no network, no `network_hosts` and every credential location hidden
  (never the Windows sandbox, which leaves more open),
  commands that only add run without a review, and so do `git add`, `git commit`, `git
  stash`, a new branch or tag, and formatters such as `cargo fmt` and `black`, but not
  `prettier`, whose configuration can be a program. Such a command does not run if the sandbox fails after all. Scripts, build
  targets and package scripts are still reviewed, since their words do not say what they
  do to files no checkpoint holds.

`rune permissions --explain shell:'rm notes.txt'` says which of these applies, without
running anything; with `--json` it is in `auto`. A command you type with `!` is not
covered by undo and asks.

## Hooks

Hooks are programs Rune runs at points of a session. Configure them in the user
file as `[[hooks]]` tables. A project can bring its own in `.rune/hooks.toml`, in the same
form; they run only after `rune projects approve`, and again only after another approval
when the file changes. `.rune.toml` cannot set hooks. Hooks of the same
event run in file order, yours before the project's, after the `pre_tool_hook` and
`post_tool_hook` tables above.

```toml
[[hooks]]
event = "turn_end"
name = "tests ran"
argv = ["/usr/local/bin/check-tests-ran"]
timeout_ms = 5000
```

| Key | Meaning |
| --- | --- |
| `event` | `session_start`, `user_prompt`, `pre_tool`, `post_tool`, `turn_end`, `pre_compact`, `notification` or `session_end` |
| `name` | Shown in warnings, denials and notes |
| `argv` | The program and its arguments, run without a shell |
| `timeout_ms` | Deadline, 1 to 60,000; default 5,000 |
| `on_error` | `deny` or `allow`: what a failing hook means |
| `tools` | Tool names a `pre_tool` or `post_tool` hook applies to; absent means all |

Hooks run as you, outside the sandbox, with a minimal environment. In the terminal a
`session_start` hook runs beside the prompt, and the first message waits until it has ended.

To run a formatter after each edit, give a `post_tool` hook the tools that edit. The program
finds the file under `arguments.path` of what it reads:

```toml
[[hooks]]
event = "post_tool"
name = "format"
argv = ["/usr/local/bin/format-edited-file"]
tools = ["edit_file", "write_file"]
```

Each hook gets one JSON object on standard input, at most 256 KiB, and
`RUNE_HOOK_EVENT` set to the event name. The object has `event`, `session_id`
(empty when the session is not saved), `cwd` (the workspace, also the hook's
working directory), `turn`, and the event's own fields:

| Event | Fields | Accepted reply |
| --- | --- | --- |
| `session_start` | `resumed` | ignored |
| `user_prompt` | `prompt` | `{}`, `{"context": "text"}`, `{"prompt": "text"}` (with or without `context`) or `{"decision": "block", "reason": "..."}` |
| `pre_tool` | `id`, `name`, `arguments` | `{"decision": "allow"}`, `{"decision": "deny", "reason": "..."}` or `{"decision": "rewrite", "arguments": {...}}` |
| `post_tool` | `id`, `name`, `arguments`, `output`, `output_truncated`, `is_error`, `executed` | `{}`, `{"append": "text"}` or `{"replace": "text"}` |
| `turn_end` | `text`, `continues` | `{}` or `{"decision": "continue", "message": "..."}` |
| `pre_compact` | `automatic` | ignored |
| `notification` | `kind` (`approval_needed`, `turn_finished` or `turn_failed`), `message` | ignored |
| `session_end` | `reason` (`exit` or `error`) | ignored |

An empty reply is the same as `{}`, which lets a call or a prompt go on. A
`pre_tool` or `user_prompt` hook may also refuse by exiting with status 2: the
reason is the one in its JSON reply, else the last line it wrote to standard
error, else to standard output. A reply is at most 16 KiB; `context`,
`append` and the `turn_end` message are at most 4 KiB each. `user_prompt`
context from every hook is added to the prompt in a `<hook-context>` block
named for the hook; a block stops the prompt, and `rune ask` then exits with
status 2. A `prompt` reply replaces the text sent to the model, each later hook
is given the new text, and the session says which hook rewrote it. A rewritten tool call is checked by policy again. `turn_end` runs
when a turn is about to end by itself and can continue it at most three times
in a row; a tool call resets the count. `turn_end` text and `post_tool` output
are cut at 16 KiB and have credentials removed. Notification hooks run in the
background in an interactive session, so a slow one never delays the terminal. While a
`session_start` or `user_prompt` hook is waited for you can go on typing. Escape stops waiting:
the message then goes out without the first, and comes back into the prompt without the second.
[`examples/hooks/notify.py`](examples/hooks/notify.py) is a ready
`notification` hook: a desktop notification on Windows, macOS and Linux when a
turn waits for approval or ends, or a phone push through an ntfy topic or a
chat webhook when its argv names one.

A hook fails when it cannot start, passes its deadline, exits with any other
nonzero status, prints something that is not an accepted reply, or prints too much. A failure denies
the call or blocks the prompt when `on_error` is `deny`, the default for
`pre_tool` and `user_prompt`; for every other event the default is `allow`,
and a failure is a warning in the conversation, with the reason the first time and
with the number of failures after 10, 100 and more of them.

## Skills

A skill is a folder with a `SKILL.md` file: frontmatter with a `name` and a
`description`, then instructions the model loads when the description fits the
task. Rune reads skills from the `.rune/skills` and `skills` folders of the
workspace and its parents, from `skills` in the configuration directory, and from the skill folders other
agents use in the workspace and the home directory, so an existing collection
works as it is.

```sh
rune skills list                                   # every skill a session sees
rune skills add https://example.com/team/skills.git
rune skills add ../skills-repo --ref v2 --project  # into the workspace, from a tag
rune skills remove pdf-tools
```

`add` clones the repository shallowly with git, with hooks, filters and the
`ext` transport turned off so nothing in it runs, and copies every skill it
finds: the repository itself, its folders, or folders one level down such as
`skills/<name>`. Symbolic links and the repository's metadata are left behind,
and `.rune-source.json` beside each skill records the source and commit, which
`list` shows. A skill of the same name is replaced only with `--force`.
`--project` uses the workspace's `skills` folder, which the repository shares.

## Command tools

A command tool is a tool you add by naming a program. Rune writes the call's
arguments to its standard input as one JSON document, closes it, and returns
what the program prints. There is no plugin runtime inside the binary; the
process boundary is the extension point.

Define one as a `[tools.<name>]` table in the user file, or as one file per
tool at `<config root>/tools/<name>.toml` or, for a project,
`.rune/tools/<name>.toml`:

```toml
# .rune/tools/word_count.toml
description = "Count the words in a file."
command = ["python3", "tools/word_count.py"]
parameters = { type = "object", properties = { path = { type = "string" } }, required = ["path"] }
read_only = true
timeout = 30
```

| Key | Meaning |
| --- | --- |
| `description` | Required; what the model reads, at most 1,024 bytes |
| `command` | Required; the program and its arguments, run without a shell |
| `parameters` | JSON Schema of the arguments, as a table or a JSON string; default `{"type": "object"}` |
| `read_only` | `true` when the tool changes nothing; default `false` |
| `timeout` | Seconds, 1 to 600; default 60 |
| `cwd` | Directory to start in, relative to the workspace; default the workspace |

A name is a lower-case letter followed by at most 47 lower-case letters, digits
or underscores. A name a built-in tool uses, a name starting with `mcp_`, or a
name defined earlier (the user file, then the user directory, then the project)
is refused, and the warning names the file.

The program runs in the sandbox and with the environment `shell` commands get.
If standard output is a JSON object with a `content` string and an optional
`is_error` boolean, those are the result; otherwise the output is, cut to the
tool result limit. A nonzero exit is an error result carrying the end of
standard error, and a call past its timeout has its process tree stopped and
returns an error naming the timeout.

A command tool is a tool named `<name>` to the permission rules, so
`[[permission.rules]]` with `tool = "<name>"` decides it. Without a rule, a
read-only tool of your own is allowed like the built-in readers; a project's
tool asks even when it says it only reads, since that claim comes from the
repository. Read-only tools run alongside other read-only calls, and any
other tool asks in `ask` mode. Project tools load only
after `rune projects approve`, and one that is added or changed later only after
another; until then the session start, `rune ask` and
`rune doctor` say they were skipped. `rune doctor` lists every command tool
with the file it is defined in.

## Embedding

`rune acp` serves the Agent Client Protocol over standard input and output.
An editor that speaks it sees the session's plan as it changes, the custom
commands a prompt can start with (`/name`), the change an edit, write or patch
would make in each permission request, and the modes `ask`, `auto`,
`full_access` and `plan`; in `plan` only reads and plan updates run. The mode is one of the
session's options as well, beside the model and the effort, for clients that show options.
A tool call names every file it is about, and an edit, write or patch shows its change. A
file or folder the user mentions (`resource_link`) reaches the model as its address. A mode chosen while
a turn runs holds from its next call, for its subagents too, and one that allows less
forgets what was allowed for the session, as `/permissions` does in the terminal.

Each session has what a session in the terminal has in the same folder: the
settings of that folder and the flags `rune acp` was started with, the tools,
skills, subagents and MCP servers beside those the editor brings (one the editor brings
replaces a configured one of the same name), the permission rules, and the instruction files, those of a
folder once a tool works in it. `session/list` takes a `cwd` and
lists the sessions of every way of running Rune there, or without one those of all
folders, but for those nothing was said in unless something has them open. A long list
comes in pages, with a `nextCursor`. `session/set_title` names a session, open or not, and
`$/cancel_request` withdraws a prompt that runs or waits. `session/delete` removes one, with
the children its turns started; a session another process has open stays. A session works
in the `cwd` it is opened with, which has to exist. When `session/load` or
`session/resume` names another one than before, because the project was moved or by
mistake, the session goes on there and says where it was; without a `cwd` it goes on where
it was. A request that names a session which is not there gets the error -32002, with the
id as `data.sessionId`. A client that says
it can show a form (`elicitation.form`) is asked what the model wants to know with
`ask_user_question`, and waited for as for an approval; any other client's model is not
offered that tool. In `auto` mode
a call no rule decides is settled as in the terminal, and a permission request says
what the reviewer held it for. Where the folder has a git repository and `checkpoints`
is on, a prompt of `/undo` or `/redo`, with the same words after it, works between
turns without asking the model. Hooks run as
in the terminal; `notification` hooks run when a request waits for approval and when
a turn ends, and a prompt that a hook blocks ends with the stop reason `refusal`. So
does one the provider refuses on policy grounds, after a message that says so and names
the category if the provider did.
A client that can show a summary being written (`session.compaction`) is told when one
begins and how it ended. A client that knows notices (`session.notices`) gets what is no part of the answer as
`notice` updates. For any other, notices during a turn arrive as `agent_thought_chunk`,
and what the session has to say when it opens, such as project rules that are not
approved, as a first message. The first prompt names the session, which the client is
told with `session_info_update`. Sessions of one connection run their turns at the same
time; prompts of one session wait for each other.

The `model` option lists the models of every connected provider as they were last
listed, those used last first. With more than one provider its values read
`provider::model`. Choosing one of another provider continues the conversation there
from the next prompt, as `/model` does in the terminal; while a turn runs it is refused
with `data.code` `turn_running`. `session/options` answers with the options a session in a
folder would start with, or a saved one would go on with, and opens nothing;
`configOptions` in `session/new`, `session/load` and `session/resume` sets them at once,
and what cannot be set stays as it is. The choice is kept with the session and does not change
your configuration.

Started before any provider is connected, `rune acp` still answers: the
handshake offers a login that an editor runs in a terminal (`rune acp
--login`, which chooses a provider, saves its key and exits), and session
requests are refused as needing authentication until then. The first session request
after the login is served on the same connection, so the editor can go on or reconnect.
With a provider the login is offered as well, to add another one or replace a key.

### T3 Code, Paseo and Zed

The [page on apps and editors](https://rune.heyaadi.com/docs/apps.html) has the steps for each
and what they show. For Zed, add Rune to `settings.json`:

```json
"agent_servers": {
  "Rune": { "type": "custom", "command": "rune", "args": ["acp"] }
}
```

Run `rune connect` once in a terminal first: the server uses the provider and
key that stored.

### Python

`bindings/python` is a Python package, `rune_agent`, with no dependencies
outside the standard library. It drives `rune rpc`: sessions, streamed events,
steering, cancel, fork, approvals answered by a callback, and tools written as
plain Python functions whose signatures become their schemas. See its README.

### AI SDK harness

`bindings/ai-sdk` (`@rune-sh/ai-sdk`, not yet published) is a harness adapter
for the AI SDK's `HarnessAgent` that drives `rune acp`, so an app on that SDK
can pick Rune as its coding agent; see its README.

### C and other languages

`crates/rune-capi` builds a shared and a static library (`rune_capi`) that run
the same server in process, for hosts in C, C#, Swift, Go, Zig, or Python
through `ctypes`. The interface is JSON in and JSON out: `rune_open` takes the
endpoint, key, model, workspace, mode and limits as one JSON object, `rune_send` hands
the server one JSON-RPC message, and a callback set with `rune_set_callback`
receives every message the server writes, on a Rune thread. The protocol is the
one below, so a host answers `_rune/tool/call` and `session/request_permission`
with `rune_send`. [`include/rune.h`](crates/rune-capi/include/rune.h) documents
each function and who owns each pointer.

```sh
cargo build --release -p rune-capi
```

### In the browser

`@rune-sh/web`, in `packaging/wasm`, is a package that runs the turn loop, compiled to WebAssembly
(2.59 MiB), in a browser tab or in Node with no binary. `createAgent({ fetch,
files, tools, model, instructions })` mounts `files` as an in-memory workspace,
sends every model request through the `fetch` you pass, and offers your tools,
defined with the `name`, `description`, `inputSchema` and `readOnly` fields of
the session protocol and an async `handler`, beside the built-in ones;
`prompt(text, onEvent)` streams the turn's events and resolves with its result.
The module needs JavaScript Promise Integration, which current browsers ship
and Node 24 has behind `--experimental-wasm-jspi`. The landing page's demo runs
on the same modules. See its README.

### Tools your program runs

`rune rpc` is the same server under the name an embedding program looks for. A
program that drives a session over it can give the model tools of its own:
list them under `_meta.rune.tools` in `session/new`, `session/load` or
`session/resume`, and Rune sends each call back as the request
`_rune/tool/call`. `initialize` reports the extension under `_meta.rune`.

```json
{"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {
  "cwd": "/work/app", "mcpServers": [],
  "_meta": {"rune": {"tools": [{
    "name": "lookup_ticket",
    "description": "Look a ticket up in the tracker.",
    "readOnly": true,
    "inputSchema": {"type": "object", "properties": {"id": {"type": "string"}},
                    "required": ["id"]}
  }]}}
}}
```

A call arrives as `{"sessionId", "name", "arguments"}` and is answered with `{"content":
[{"type": "text", "text": "..."}], "isError": false}`; an error answer, `isError: true`,
one of more than 8 MiB, the largest message Rune takes, or no answer within 300 seconds
reaches the model as a failed call. Cancelling the turn stops the wait, and the request
is withdrawn with `$/cancel_request` and its `requestId`, so the tool can stop too. A
name must be 1 to 64 letters, digits, `_` or `-` and may not repeat a built-in or MCP
tool; a session takes at most 64 tools. The program defined the tool, so a call needs no
approval unless the tool sets `requiresApproval: true`, which sends each call through
`session/request_permission` first. A `readOnly` tool runs in `plan` mode and beside
other reads, and is asked again each time the model calls it; any other one is refused
in `plan` mode.

Three more requests round out a session for an embedding program:

| Request | Parameters | Result |
| --- | --- | --- |
| `_rune/session/steer` | `sessionId`, `text` | `{}`; the text reaches the running turn at its next model step. With no turn running it fails with `data.code` `no_turn`, and `session/prompt` is the request to send. |
| `_rune/session/state` | `sessionId` | `cwd`, `model`, `mode`, `running`, `messages`, `usage` (`inputTokens`, `outputTokens`, and `costUsd` when all of it is known) |
| `_rune/session/fork` | `sessionId` | A new `sessionId` with its `modes` and `configOptions`, opened from a copy of the saved conversation with the same roots and tools; refused with `data.code` `turn_running` while a turn runs. |

`rune-acp` serves the Agent Client Protocol over stdin and stdout, so an editor
can drive a session. `rune-sdk` is the library an embedder links against: the
host supplies the credential, the tools, and the network path.

Requests are shaped for the endpoint and the model as everywhere else in Rune.
`with_effort`, `with_max_output_tokens` and `with_temperature` choose how the model
answers; set the output limit for a model whose dialect requires one, or a long answer
is cut at a small default.

An agent can also take `with_hooks`, whose `pre_tool`, `post_tool` and `turn_end`
callbacks run where the terminal's hooks run (a rewritten call is checked by policy
again, and a turn is continued at most three times), and `with_snapshots`, which records
the workspace's tree at the start and end of each prompt in a private git store, leaving
the workspace's repository alone. A turn that fails after producing text or calls
returns them, with the failure in `TurnResult::error`. `Turn::steer` hands the running
turn more text, which the model reads at its next step, and `Turn::canceller` returns a
handle that stops the turn from another thread, after which the agent takes the next
prompt; every tool in an embedded agent is the host's own, so the host decides in its
tool what a call may do.

Rust hosts can call `Agent::diagnostics()` before the first turn, without a
network request, and serialize the snapshot with `serde_json::to_string`.
It reports dialect capabilities (effort, images, tool streaming, fast mode,
and routing), their `dialect_implementation` source, and provenance for host
inputs, including whether fetch is host supplied or built in. Capabilities
describe Rune's wire implementation; individual servers and models may impose
further restrictions.

The snapshot lists the seven limits consumed by the SDK, with configured values,
defaults, units, original configuration layers, and `host_supplied` or
`compiled_default` origins. Each `effective` value reflects the operational
fallback or emergency ceiling; `null` means unlimited. Zero agent steps means
unlimited, unbounded head timeout falls back to 120 seconds, and checkpoint
capacity has a one-byte minimum. A nonzero `PromptOptions::max_steps` overrides
the reported agent step limit for that turn. `ParallelToolCalls` controls the
request's parallel-call permission; host tools execute
sequentially, but for
`read_only()` ones of one step, which run at the same time. The fixed
event queue capacity is also reported. Diagnostics omit credentials, endpoint
URLs, model identifiers, instruction text, tool definitions, and conversation
data. They do not infer model context capacity or host implementation policies.

Cooperative Rust SDK network hosts override
`HostFetch::post_with_context(request, context)`. Each attempt receives a
`FetchContext` with the turn's `signal`, an absolute response `head_deadline`,
and an optional total `deadline` from `ProviderRequestTimeoutMs`. Use
`context.check_head()` during sending and clone the context into the returned
body reader, using `context.check()` during reads. Both operations must poll
or interrupt blocked I/O within a bound documented by the host, including when
the endpoint sends no bytes. A deadline returns `timeout`; cancellation returns
`cancelled`. `context.is_cancelled()` also becomes true when the attempt ends,
so a first-event timeout or completed stream releases retained readers without
cancelling a later retry. Every retry gets fresh deadlines. Existing `post`
and `post_with_retry_after` implementations remain supported, but their blocking
work cannot be interrupted by the SDK unless they adopt this contract.

At a settled turn boundary, `Agent::compact(|request| summarizer(request))`
explicitly summarizes an older conversation prefix. The host callback receives
summary instructions, the removed records including tool activity, and explicit
pinned user constraints kept independently of its output. The callback
returns `Result<String>` containing a complete summary. Report cancellation or
truncation as an error. The synchronous operation returns the removed record
count, or zero without calling the host for a short conversation. It retains
recent tool calls with their results, signed provider replay data, and accumulated
usage. Errors and unusable or oversized summaries leave the conversation intact.
Closed agents and running turns refuse compaction. Compacted checkpoints restore
through the existing checkpoint API and obey the same `PromptHistoryBytes` cap.

`Agent::pin_constraint(text)` pins an explicit user constraint without changing
its text. It returns true for a new pin and false for an exact duplicate. Pins
survive compaction and checkpoint restoration and appear as user content in each
provider request. Empty pins, running turns, closed agents, and additions that
exceed `PromptHistoryBytes` are refused without changing the conversation.

SDK turns retain at most 1,024 unread events (`EVENT_QUEUE_CAPACITY`). Consume
`Turn::events()` or `Turn::next_event()` while a long response runs. If the
queue fills, the SDK cancels provider and tool work cooperatively and
`Turn::result()` returns `limit_exceeded` with invariant `sdk_event_queue` and
a backpressure message. Queued events remain readable; draining them later
does not clear the failure. Calling only `result()` works for turns whose
events fit in the queue.

ACP clients must send an `initialize` request with an integer `protocolVersion`.
Rune supports version 1 and returns `protocolVersion: 1`, its `agentInfo`,
`agentCapabilities`, and an `authMethods` list, which is empty once a provider is
connected. It advertises session
loading, listing, resuming, closing and deleting, and additional directories; text,
linked and embedded context prompts;
and MCP servers over stdio, HTTP and SSE. Image support follows the configured dialect's image
capability. Chat Completions, Responses, Anthropic, and Gemini accept inline
image blocks with `data` containing standard base64 and `mimeType` set to
`image/png`, `image/jpeg`, `image/gif`, or `image/webp`. Up to 16 images fit
within the existing 8 MiB JSON frame limit, including base64 and framing.
Images reach the session's selected model in block order, including retries
and tool follow-ups. Image-only prompts are accepted. Images stay in the
conversation for later prompts, so each request repeats the bytes the one
before it sent and a provider's prompt cache keeps working, until a compaction
summarizes the turn that holds them. A session keeps at most 64 MiB of encoded
image bytes; a prompt that would pass that is refused with `too_large`. The
bytes live in memory only: the session log keeps the prompt text (or `[Image
attached]` for image-only prompts), so a loaded session has none. Unsupported dialects return
`data.code: "unsupported"` naming the dialect and `images` before submission.
Audio is not supported.
Omitted client capabilities are treated as unsupported; Rune uses its own
filesystem and shell tools.

Following [ACP version negotiation](https://agentclientprotocol.com/protocol/v1/initialization),
a client that names another version, usually a later one, is answered with version 1 and
the connection goes on with it. A client that cannot use version 1 should close the
connection. Before `initialize`, all implemented `session/*` requests return JSON-RPC
`-32600` with `data.code: "not_initialized"` and `data.protocolVersion: 1`; session
notifications are ignored and logged. Missing or malformed versions return `-32602`
naming `protocolVersion`. An `initialize` notification cannot initialize the connection.
Further initialization requests return `-32600` with `data.code: "already_initialized"`,
leaving the established connection usable.

ACP session creation, loading, and resuming connect the client's requested
`mcpServers`: a stdio server by its absolute `command`, `args`, and `env`
name/value pairs, and an `http` or `sse` server by its `url` and, for `http`,
its `headers` name/value pairs. A host that hands its own tools to the agent as
an HTTP MCP server works this way. Their tools are advertised as
`mcp_<server>_<tool>` and use the session's normal permission checks.
Connections belong to that session; clients supply them again when loading or
resuming. Startup failures fail the request, and startup and calls use the
configured MCP timeouts. What a server says of a call while it runs comes as a
`tool_call_update` with the status `in_progress` and the line as its content, which the
result then replaces.

The answer to `session/prompt` has a `usage` with the tokens of that turn:
`totalTokens`, `inputTokens`, `outputTokens`, and where the provider counts them
`cachedReadTokens`, `cachedWriteTokens` and `thoughtTokens`, which are parts of the
others. Subagents, summaries, the reviewer and image descriptions are in it, as in
`rune usage`. A turn in which a provider did not say what a request used has none,
because the rest would pass for the whole. A `usage_update` at the end of each turn, one
that was stopped or failed too, has the filling of the context window and, while all of
it is known, what the session has cost.

A permission request waits for the person as long as the connection lives and the turn is
not cancelled; `rune sessions` lists the session as waiting, with its question. When the
connection closes, the call does not run and the turn counts as stopped. A client that
takes the request away answers it with the outcome `cancelled`, which stops the turn.
`acp_permission_timeout_ms` in `[limits]` sets a deadline: a request unanswered by then is
refused, the model is told and goes on, and the client gets `$/cancel_request` for it. A
later answer is ignored. Zero refuses at once.

A Node binding lives in [`bindings/node`](bindings/node).

## Package versions

The maintained repository is [AadiXC0DE/Rune](https://github.com/AadiXC0DE/Rune).
Cargo package metadata, the Node package, and the installation and CI links
all refer to that repository.

The Rust workspace and `@rune-sh/node` use a shared version policy:
`bindings/node/package.json`'s `version` must equal `Cargo.toml`'s
`workspace.package.version`. Update both for every release, including releases
that only change the binary. The Node package has no independent version track.
`node --test bindings/node/test.mjs` enforces this policy and checks repository
links in the existing CI fast job.

## Status

Early development, and usable for a real session. The command surface,
configuration, agent loop, tools, permissions, sessions, and terminal interface
are in place. See [CHANGELOG.md](CHANGELOG.md) for what has landed.
[SECURITY.md](SECURITY.md) says what the sandbox and the permission rules
defend against, what they do not, and how to report a problem.

## Contributing

Issues and pull requests are welcome; [CONTRIBUTING.md](CONTRIBUTING.md) says what helps.
Before opening a pull request:

```sh
cargo xtask check      # format, lint, and test
cargo xtask gate       # the above plus the size and startup budgets
cargo xtask prices     # refresh the built-in prices from the public catalog
```

`prices` rewrites `crates/rune-net/src/models.json`, the prices and context windows
of the models Rune starts on, from models.dev. Run it before a release and when a
default model changes; with `--check` it writes nothing and fails if the table is
out of date, which the release workflow does.

`budget` builds this machine's executable exactly as a release does; name a target
to check another one. Linux archives hold the static build, so check that one with
`cargo xtask budget x86_64-unknown-linux-musl` (it needs `rustup target add` for
the target, `musl-tools`, and `CC_x86_64_unknown_linux_musl=musl-gcc`). Its size is
the one stated above and on the site: `--record` writes the measured number into
both, and a release stops when they state another size than it is about to publish.

`gate` checks formatting and lint first, then the size and startup budgets,
then the workspace tests. A failed step stops the gate immediately.

Before a release, `cargo xtask live-models` sends one tiny request to every model
Rune picks on its own, the preset defaults and the reviewers, whose vendor's key is
exported, and skips the rest by name. A vendor can change what a new model version
accepts without notice, and only the vendor can say so. The requests are shaped as
Rune shapes them, list one tool, ask for the least reasoning the model takes and for
at most 64 tokens back. The task first states the most they can cost together, from
the published prices, refuses to start above five cents, and sends nothing without
`--yes`; `--only <provider>` narrows it. It exits 1 when a vendor refuses. It does not
run in CI and never prints a key.

The README and the site describe this tree, and people who read them install the latest
release. `python3 scripts/front_page.py --latest` installs that release into a temporary
folder and lists what the pages name and it does not do; CI runs it on every push. While
there is any, both carry a line that says so (`--next VERSION` puts it in), and the
documentation pages say that they are of the development version.

To make a release:

1. Raise the version where `git grep -F` finds the old one: `crates/rune/src/version.rs`,
   `Cargo.toml`, the packages in `bindings` and `packaging/wasm`, and `rune.h`. Then
   `cargo xtask web`.
2. In CHANGELOG.md, put the version in place of `Unreleased` and leave a new, empty
   `Unreleased` above it. Under the version, before its first `###`, stands what is new
   in at most ten lines. The text of the release begins with them.
3. `python3 scripts/front_page.py --release VERSION` takes the line out and lets the
   examples of the GitHub action name this release; `cargo xtask site` writes the pages.
4. `scripts/preflight.sh`, merge, and start the `release` workflow. It stops before it
   builds when step 2 or 3 is missing. It leaves a draft with the archives, their
   checksums and `package-manifests.tar.gz`: the files for Scoop, winget, npm and the
   editors' agent list, for whoever hands them in.
5. Read the draft and publish it. The Homebrew tap gets its pull request by itself.
6. Measure the published archives with `bench/nomodel.py --archive` and write the README's
   table with `scripts/readme-numbers.py`. `scripts/record-first-fix.py` records the
   session of `examples/first-fix` with the released binary.

`budget` reports raw process latency for `--version` and `--help`, including
minimum-of-31, median and p95 (nearest rank, the 30th sorted sample). Each run
measures wall time from process spawn through exit with stdout and stderr discarded.
The enforced work budgets are 2 ms for `--version` and for `--help`: the
minimum-of-31 minus the process baseline minimum-of-31, clamped to zero.
The baseline is system `true` on Unix, an empty Rust executable on Windows.
The Windows baseline is compiled with release settings and no dependencies; its
`main` does no work. Both baselines include process startup and exit; the Windows
helper also includes Rust runtime startup and exit.
If no baseline is available, the budget fails: startup work ceilings cannot be enforced.
Baseline-subtracted work is an estimate of additional work, not process latency.

`budget` also replays two scripted sessions against the release binary, one of four
steps and one of ten, and compares the first request and all requests together with the
byte counts stored in `xtask`. Every step sends the whole conversation again, so a
longer prompt, tool schema or tool result is paid for on each of them. When a session
sends more than is stored, CI fails and says by how much. A change that is worth it
raises the number and says beside it what the bytes are for.

CI also builds `rune-web` for `wasm32-wasip1` and runs a fixture prompt through
`rune_alloc`, `rune_configure`, and `rune_prompt` with Node.js 22's WASI runtime.
The smoke test checks the configured provider request, streamed UTF-8 answer,
completion event, and rejection of oversized host-returned body lengths using
synchronous fixture imports. It requires no API key or network access to a
provider. This checks the compiled boundary; browser
Promise Integration and the page UI still require browser testing. Run it locally
with Node.js 22 or newer:

```sh
rustup target add wasm32-wasip1
cargo build --release --locked -p rune-web --target wasm32-wasip1
node .github/scripts/test-wasm.mjs target/wasm32-wasip1/release/rune_web.wasm
```

CI also runs `cargo deny check` against `deny.toml` for dependency advisories,
licenses, bans, and sources. The existing `webpki-roots` 1.0.9 trust-store data
has a specific `CDLA-Permissive-2.0` license exception; that license remains
rejected for other crates. To run the same check and its scratch dependency
policy test locally:

```sh
cargo install cargo-deny --version 0.19.9 --locked
cargo deny check
bash .github/scripts/test-dependency-policy.sh
```

`budget` and `release` honor `CARGO_TARGET_DIR` when locating built binaries.
Relative values resolve from the command's working directory. Release archives
are still staged under `target/dist`.

`cargo xtask release <channel> [version] [target]` writes a target-specific
`manifest.json` beside the archive and checksum. Windows targets use reproducible
Deflate ZIP archives with a root `rune.exe` and a fixed 1980-01-01 timestamp;
Linux and macOS targets use the existing tar.gz format. Its `bytes` and
`sha256` describe the compressed archive. `binary.name`, `binary.bytes` and
`binary.sha256` describe the exact uncompressed executable in that archive.
`startup` records the measurement host target, OS and architecture, the benchmark
method, and raw milliseconds for all 31 runs of each of `--version` and `--help`,
plus minimum, median and nearest-rank p95. These measurements use no baseline
subtraction. They run serially with no warmup, stdout and stderr discarded,
and inherited stdin, environment and working directory. Caches are uncontrolled;
these are host-specific process timings, not a cold-start guarantee.

The static Linux targets are linked with the linker of the pinned toolchain, which
keeps one copy of functions with the same code.

To repeat the method without rebuilding, extract the archive and run from this
repository, using the extracted executable's path (use `rune.exe` on Windows):

```sh
cargo xtask benchmark /path/to/extracted/rune
```

The command prints the same `binary` and `startup` JSON fields. Compare binary
hashes before comparing timings. Release staging requires both commands to run
successfully on the artifact itself; a cross target that cannot execute on the
build machine must be staged on a compatible runner. CI stages native releases
on Linux, macOS and Windows and uploads each archive, checksum and manifest
together. Benchmark timings can vary between runs; binary and archive hashes
remain the reproducibility checks.

For a signed macOS release, install a code-signing certificate and its private
key in the runner's keychain, then use its 40-digit SHA-1 certificate fingerprint
(from `security find-identity -v -p codesigning`):

```sh
cargo xtask release stable --sign-identity "$MACOS_SIGNING_IDENTITY"
cargo xtask verify-release target/dist/rune-*/manifest.json "$MACOS_SIGNING_IDENTITY"
```

Signing uses `codesign` with hardened runtime and a secure timestamp before
measurements, hashing and archiving. Staging verifies an extracted copy before
publishing it. The manifest's `signature` publishes the certificate fingerprint,
format and code identifier. `verify-release` requires an independently trusted
publisher fingerprint, checks the archive and executable hashes, and verifies
the actual signature against that certificate and Rune's identifier. Recomputed
checksums cannot make altered signed code pass. Verification needs macOS and
never executes the extracted code. SHA-1 identifies the certificate in Apple's
requirement language; artifact checksums remain SHA-256. Certificate rotation
requires publishing and trusting the new fingerprint.

The manual `release` workflow builds the macOS archives, signed when the
credentials below are present, and static Linux archives for x86_64 and aarch64,
each checked in Alpine and Debian before publishing. Signing requires the
repository variable
`MACOS_SIGNING_IDENTITY`, the base64 PKCS#12 secret
`MACOS_SIGNING_CERTIFICATE_P12`, and secret `MACOS_SIGNING_CERTIFICATE_PASSWORD`.
Use a Developer ID Application certificate for distribution. The workflow
imports it into a temporary keychain, stages and verifies the signed archive,
and uploads the archive, checksum and manifest together. Ordinary development
CI archives remain unsigned. Missing credentials or failed verification prevent
signed artifact upload. The workflow runs the native certificate and tampering
acceptance test with its release identity. To run that test on a configured Mac:

```sh
RUNE_SIGNING_IDENTITY="$MACOS_SIGNING_IDENTITY" cargo test -p xtask --test macos_signing -- --include-ignored
```

The credential-dependent test is ignored in the ordinary workspace suite; the
portable packaging tests run without credentials. This signs the executable;
it does not notarize releases
or claim Gatekeeper acceptance. Timestamped signatures can differ between runs;
reproducibility comparisons use unsigned builds.

The reproducible CI job builds the same source with two fresh scratch
`CARGO_TARGET_DIR` directories, extracts each release, and compares SHA-256
hashes of both the binaries and archives. Run this check on Linux from a
workspace with no old releases in `target/dist`:

```sh
bash .github/scripts/check-reproducible-release.sh
```

CI also installs the staged Unix release using the archive commands above,
checks `rune --version`, and uninstalls in a disposable prefix. It isolates
HOME and XDG paths and checks that seeded user files, contents, and permissions
stay unchanged after both install and uninstall. Run it on a staged archive:

```sh
cargo xtask release dev
python3 .github/scripts/test-archive-install.py target/dist/*/*.tar.gz
```

Windows CI extracts the staged ZIP, checks its version, compiles and runs an old
disposable executable, upgrades it from the verified archive, and runs the new
version. A wrong checksum must preserve the old executable. The smoke check
requires Python 3 and the pinned Rust toolchain. Run it on Windows with:

```sh
cargo xtask release dev
python .github/scripts/test-windows-release.py target/dist/*/*.zip
```

Portable workspace tests exercise the ZIP reader and smoke harness with native
executables. Windows CI supplies the native PE execution and replacement check.

On Unix, workspace tests also run the real PTY replay gate. It starts the built
`rune` binary against an isolated local provider and compares captured grids
and caret positions for long draft edits, 12-column output, short menus, and
draft resizing without keystrokes. The narrow case also checks the complete
answer in scrollback. Python 3 with its standard-library PTY modules is required;
CI checks this prerequisite on Linux and macOS. Run just this gate with:

```sh
cargo test -p rune --test terminal_replay
```

The reviewed grids live in `crates/rune/tests/fixtures/terminal_replay`.
Only temporary workspace paths and session identifiers are masked. If intended
terminal behavior changes, review the failing grid and caret differences before
updating a fixture. There is no automatic snapshot update mode.

## License

Apache-2.0. See [LICENSE](LICENSE).
