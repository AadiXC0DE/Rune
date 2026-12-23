# Rune in an ACP client

`rune acp` serves the Agent Client Protocol on standard input and output. Any
client that starts an ACP agent as a subprocess runs it with the command `rune`
and the argument `acp`. Run `rune connect` once in a terminal first: the server
uses the provider and key that stored.

- [`zed-settings.json`](zed-settings.json): the `agent_servers` entry for Zed's
  `settings.json`. Merge it into the settings you have.
- [`acp-client.json`](acp-client.json): the same entry in the shape most
  terminal and editor clients that run ACP agents use: a name, a command, its
  arguments and extra environment. Field names vary between clients; the
  command and arguments do not. `--log-file` writes diagnostics to a file,
  since standard output carries the protocol.

[Apps and editors](https://rune.heyaadi.com/docs/apps.html) has the steps for T3 Code,
Paseo and Zed.

If `rune` is not on the client's `PATH`, give the full path to the binary as
the command. `examples/test_examples.py` starts each entry's command and checks
that it answers `initialize`.
