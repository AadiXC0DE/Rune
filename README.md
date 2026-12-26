# Rune

[![CI](https://github.com/AadiXC0DE/Rune/actions/workflows/ci.yml/badge.svg)](https://github.com/AadiXC0DE/Rune/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

![A terminal session: Rune runs a failing test, changes one file, and the test passes.](assets/first-fix.gif)
*One real session, waiting time cut. Model, time and cost are in the last frame.*

Rune is a fast, open source coding agent for your terminal. You tell it what you want; it
reads your project, changes files, runs commands and checks the result. It works with Claude,
GPT, Gemini and any other model, hosted or on your own machine.

It is one 8 MB native binary for macOS, Linux and Windows, written in Rust. There is no Node
or Python to install, no account and no telemetry: [what it does without asking you](https://rune.heyaadi.com/docs/trust.html).
It also runs in scripts and CI, in editors that speak the Agent Client Protocol, and
inside other programs.

<!-- five numbers -->

| Measured on Rune 0.2.0 | Linux x86-64 | Windows 11 |
| --- | --- | --- |
| Installed size | 7.5 MiB | 7.6 MiB |
| Memory of an open, idle session of an editor | 7.3 MiB | 9.7 MiB |
| First request to the model, before your own files | 9,550 bytes | 9,616 bytes |
| Requests that repeat the last one unchanged, so a provider can cache it | 10 of 10 | 10 of 10 |
| Times 1,000 files a command changed were restored exactly | 5 of 5 | 5 of 5 |

`python3 bench/nomodel.py $(command -v rune)` repeats this on your machine in a few minutes, without
a key. It says nothing about how well a model solves a task.

<!-- /five numbers -->

What the same work costs with Rune and with three other agents, and where Rune was behind,
is [on one page](https://rune.heyaadi.com/benchmarks.html), with every run. The files are in
`bench/rounds` for [a small model](bench/rounds/haiku-four-agents-results.md),
[a larger one](bench/rounds/sonnet-four-agents-results.md),
[real projects](bench/rounds/projects-four-agents-results.md), where the four cost about the
same, and [long conversations](bench/rounds/conversations-four-agents-results.md), where two
of them cost less. The rules were written before each first run, and every row is there.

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

Homebrew (the full name matters: `brew install rune` is a programming language):

```sh
brew install aadixc0de/tap/rune
```

From source, with a Rust toolchain:

```sh
git clone https://github.com/AadiXC0DE/Rune
cd Rune && cargo build --release
```

Release archives for each platform are on the
[releases page](https://github.com/AadiXC0DE/Rune/releases). Another program called `rune`
in the same folder is left alone, and the script says how to go on.

On Windows without `sandbox = "windows"`, commands run under the approval rules only, not
in a sandbox.

## Getting started

```sh
rune                                  # start a session in the current directory
rune "fix the failing test"           # start one with a prompt
rune ask "why does the build fail?"   # one request, then exit
```

The first time, Rune shows a short list of model providers under the prompt. A key
exported in your shell, or a model server running on your machine, comes first and Enter
takes it. Otherwise choose what you have and paste its key, or choose ChatGPT and sign in
in the browser. What you type before that is kept and sent once you are connected.

To see it work before you let it into a project of your own, there is
[a small one with a failing test](examples/first-fix/).

In a session:

- `/model` changes the model and connects further providers; `/help` lists the rest.
- Escape stops what is running. `/undo` takes back the last changes.
- Shift-Tab switches between `ask`, `auto` and planning, which changes nothing.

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
  approval. In the default mode, `auto`, known reading, test and build commands run,
  a second model reviews the others, and what it does not clear is put to you. A command
  that publishes, or destroys what undo cannot bring back, is always put to you. Edits to
  files that run on their own, such as git hooks and CI workflows, are reviewed too. In
  `ask` mode every command is put to you. `rune permissions --explain shell:'git push'` shows which rule decided and where it came from.
- **Works with any provider.** Anthropic, OpenAI, Gemini, DeepSeek, Kimi, GLM,
  MiniMax, Mistral, xAI, Groq, OpenRouter, Vercel, OpenCode, and any
  OpenAI-compatible endpoint, including Ollama, llama.cpp and LM Studio.
- **Runs headless.** `rune ask --json` returns a structured result with exit
  codes and cost and time limits, for scripts and CI. A GitHub action reviews
  pull requests and works on issues.
- **Works until it is done, if you say so.** `/goal --judge make the tests pass` checks
  each result against the goal and goes on while something is missing, at most 20 times;
  `rune ask --goal "..." --judge` does it in a script.
- **Keeps long sessions going.** Sessions are saved and resumable. Near the model's limit
  they are shortened, keeping what changed and what you asked, and a pasted file longer than
  that is read in parts. In a git repository every turn can be undone.
- **Extends.** MCP servers, skills, hooks, custom commands and subagents.

## Use it from other programs

- `rune acp` serves the Agent Client Protocol for editors and apps:
  [T3 Code, Paseo and Zed](https://rune.heyaadi.com/docs/apps.html).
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

The same on the web, with every setting, key and provider:
[rune.heyaadi.com/docs](https://rune.heyaadi.com/docs/index.html).

## Status

Version 0.2 and under active development. It is usable for daily work, and
the command line and configuration may still change between releases.

## Contributing

Issues and pull requests are welcome; [CONTRIBUTING.md](CONTRIBUTING.md) says what helps
and what to run first.

## License

Apache-2.0. See [LICENSE](LICENSE).
