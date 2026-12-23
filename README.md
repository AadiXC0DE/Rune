# Rune

[![CI](https://github.com/AadiXC0DE/Rune/actions/workflows/ci.yml/badge.svg)](https://github.com/AadiXC0DE/Rune/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

Rune is an open-source coding agent written in Rust. It runs in a terminal, in
scripts and CI, in editors that speak the Agent Client Protocol, and inside
other programs through libraries for Rust, Node, Python and C.

It is one native binary for macOS, Linux and Windows. There is no account and
no telemetry, and it works with any model provider, hosted or local.

Try it without installing at [rune.heyaadi.com](https://rune.heyaadi.com): the
page runs the harness as WebAssembly.

## Install

Linux and macOS (installs to `~/.local/bin` after checking the release
checksum):

```sh
curl -fsSL https://rune.heyaadi.com/install.sh | sh
```

Windows, in PowerShell:

```powershell
irm https://rune.heyaadi.com/install.ps1 | iex
```

Homebrew:

```sh
brew install aadixc0de/tap/rune
```

From source, with a Rust toolchain:

```sh
git clone https://github.com/AadiXC0DE/Rune
cd Rune && cargo build --release
```

Release archives for each platform are on the
[releases page](https://github.com/AadiXC0DE/Rune/releases).

## Getting started

```sh
rune                                  # start a session in the current directory
rune "fix the failing test"           # start one with a prompt
rune ask "why does the build fail?"   # one request, then exit
```

`rune` is the only command to learn. The first time, the session opens with a short
list of model providers under the prompt. A key exported in your shell, or a local
model server that is running, comes first and Enter takes it; otherwise choose what
you have and paste its key, or continue with ChatGPT and sign in in the browser. A
question you type before that is kept and is answered once you are connected. Escape
puts the list away.

`/model` lists the models of every provider you have connected, and its last row
adds another one. Nothing needs a restart.

A script names the provider instead:

```sh
rune connect anthropic                # reads ANTHROPIC_API_KEY
rune connect openai --model <id>      # start on a model of your choice
rune connect chatgpt                  # sign in with a ChatGPT Plus or Pro plan
```

`rune doctor` checks the setup, including what the sandbox enforces on your
machine.

## What it does

- **Runs commands in a sandbox.** Seatbelt on macOS and bubblewrap on Linux
  keep writes inside the workspace, hide credential files and turn the network
  off for commands. On Windows 11, `sandbox = "windows"` keeps them from writing
  or deleting anything outside the project and from reading credentials; without
  it they run under the approval rules only.
- **Asks before risky changes.** Reading and editing the project need no
  approval. Commands outside the safe defaults, and edits to files that run on
  their own (git hooks, CI workflows, editor and tool-server settings), ask
  first. `rune permissions --explain` shows which rule decided and where it came
  from.
- **Works with any provider.** Anthropic, OpenAI, Gemini, DeepSeek, Kimi, GLM,
  MiniMax, Mistral, xAI, Groq, OpenRouter, Vercel, OpenCode, and any
  OpenAI-compatible endpoint, including Ollama, llama.cpp and LM Studio.
- **Runs headless.** `rune ask --json` returns a structured result with exit
  codes and cost and time limits, for scripts and CI. A GitHub action reviews
  pull requests and works on issues.
- **Keeps long sessions going.** Sessions are saved and resumable, compact
  themselves near the context limit, and every turn can be undone.
- **Extends.** MCP servers, skills, hooks, custom commands and subagents.

## Use it from other programs

- `rune acp` serves the Agent Client Protocol for editors.
- `rune rpc` holds sessions over JSON-RPC on standard input and output.
- `crates/rune-sdk` embeds the agent in a Rust program; `bindings/node`,
  `bindings/python` and `crates/rune-capi` cover Node, Python and C, and
  `packaging/wasm` the browser.

Working examples for each are in [`examples/`](examples/).

## Documentation

- [REFERENCE.md](REFERENCE.md): configuration, permissions, sandbox, sessions,
  hooks, skills and embedding, in full.
- [COMMANDS.md](COMMANDS.md): every command and flag.
- [SECURITY.md](SECURITY.md): what the sandbox and the rules defend against,
  and how to report a problem.
- [CHANGELOG.md](CHANGELOG.md): what changed in each release.

## Status

Version 0.1 and under active development. It is usable for daily work, and
the command line and configuration may still change between releases.

## Contributing

Issues and pull requests are welcome. Before opening a pull request, run:

```sh
cargo xtask gate    # format, lint, size and startup budgets, and tests
```

## License

Apache-2.0. See [LICENSE](LICENSE).
