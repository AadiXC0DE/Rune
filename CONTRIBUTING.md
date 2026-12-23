# Contributing

A bug report with the version and the exact text on screen is as useful as code.

## Report a bug

[Open an issue](https://github.com/AadiXC0DE/Rune/issues/new/choose) with what `rune --version`
prints, your system and terminal, the provider and model, what you typed, what you saw and what you
expected. `rune doctor` checks the setup; paste what it says when it names a problem. Read what you
paste: it may hold paths, names or a key. For a security problem see [SECURITY.md](SECURITY.md).

## Change something

For more than a small fix, open an issue first, so that nobody builds what will not be merged. Rune
stays small: the program may not grow over 8 MiB, the instructions it sends not over 6 KiB, and a new
dependency needs a reason.

The toolchain in `rust-toolchain.toml` is installed by itself. Many tests also need Python 3, which
Windows calls `python`, and git.

```sh
cargo test -p rune-tools    # the crate you changed
cargo xtask gate            # format, lint, size, startup and all tests, before the pull request
```

`cargo xtask site` writes the documentation pages again when a command, a setting or a page in
`site/pages` changed.

A fix comes with a test that fails without it. [REFERENCE.md](REFERENCE.md) changes with the
behaviour, and [CHANGELOG.md](CHANGELOG.md) gets a line about what a user sees. One subject for each
pull request.

## Good places to start

- A provider that answers in its own way.
- A terminal that draws something wrong.
- A sentence in the documentation you had to read twice.
