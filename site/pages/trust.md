# What Rune does without asking you

What happens before you are asked, and how to turn it off. Each point below is held by tests that
run with Rune's own; a point that stops being true fails them.

## On your machine

- Rune reads files, and changes those of the project, without asking. It asks first, or in `auto`
  has the change reviewed, before it touches a private file such as those in `~/.ssh`, or a file
  that runs on its own later, such as a git hook or a CI workflow.
- In `auto`, the default, three kinds of commands run at once: those that only read, test or build,
  those whose changes undo can take back, and, where a sandbox holds them, those that only add to
  the project.
- Any other command is first read by a second model, at the provider you use. It can let the command
  run. What it does not clear is put to you, or refused where nobody can answer, as in `rune ask`.
- A command that publishes something, or destroys what undo cannot bring back, is always put to you.
- In `ask` mode every command is put to you, unless a rule you wrote allows it. `--permission-mode ask` starts in it, and Shift-Tab
  switches to it.
- What a project brings to run by itself (tool servers, hooks, tools, rules that allow something) waits
  until you approve the project.
- Rune installs no service and starts nothing at login. When you close a session, the commands it
  started are ended. Two things go on: a run you started with `rune ask --background`, and, on
  macOS and on Linux without a sandbox, a program that detaches itself from what started it.
- Rune never installs an update by itself. It names a newer version once in a session, and `rune
  upgrade` installs it. `auto_upgrade = "install"` allows it to do so when a session ends.
- "Always allow in this project" saves the first words of a command as a rule: the program and its
  subcommand, or the script it runs. What follows is not in the rule. It is in the saved session,
  like everything else in the conversation, in a file only you can read.

## Over the network

- Your messages, and the files and output the model reads, go to the model provider in use. On the
  first start none is contacted before you pick one.
- By itself Rune contacts two other places. A session in the terminal asks GitHub for the newest
  version, and not again for a day once it has an answer. `models.dev` is asked for prices and
  context windows when the saved list is missing or a day old. Both requests
  carry the version of Rune and nothing about you.
- `auto_upgrade = "off"` turns the first off, `model_catalog = false` the second, and `--offline` both.
- When the model searches the web, the search service gets the words it searches for, without a
  question. Opening a page asks first, except for an address you wrote yourself and, in `auto`, one
  that the second model clears. `web_tools = false` turns both off.
- Rune has no account and no telemetry. A tool server, a hook or a command you allow gets what it is
  given and can contact what it likes; that is not in Rune's hands.
- [Network](network.html): every address, and what is sent there.

## What you can look at

- The second model is paid for like any other request. `/cost` shows it on a line of its own.
- `rune prompt --show` prints the instructions the model gets.
- `--trace DIR` writes every request to the provider and every answer into a folder, without your key.
