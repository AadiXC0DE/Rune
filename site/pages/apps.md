# Apps and editors

Rune can be the agent inside another application: `rune acp` speaks the Agent Client Protocol on
standard input and output, and the application shows the conversation, the approvals and the
changes. T3 Code and Paseo run on your computer and have apps for the phone, so a session that
works at your desk can be answered from the sofa. Zed shows it beside the code.

## On your phone

Rune works on the computer that holds your code, and the phone shows it. There are three ways,
from the most comfortable to the one that needs the least.

### An app

Set up T3 Code or Paseo as described below, then pair the phone as its documentation says. You
read answers and changes there, approve, and write the next message.

### A terminal over SSH

Any terminal app that speaks SSH will do. On the computer, install `tmux`. From the phone, run
this in your project's folder:

```sh
tmux new -A -s rune rune
```

It opens the session, or goes back to the one that is open. When the phone loses its connection
the work goes on, and the same line brings you back to it, with the message you had begun. The
first `rune` is only a name: give each project one of its own.

We tried this with a screen of 44 columns: approvals, tables and `/diff` fit. To reach a computer
at home, use a private network between your devices rather than an open port.

### Only a notice

A hook sends a push message when Rune needs you or has finished, and you answer at the computer.
Add it to `config.toml`:

```toml
[[hooks]]
event = "notification"
name = "phone"
argv = ["python3", "/path/to/rune/examples/hooks/notify.py", "--ntfy", "a-long-random-topic"]
```

Install the ntfy app and subscribe to the same topic. Whoever knows the topic can read the
notices, which may name the command that waits, so choose a name nobody guesses. With a server of
your own, add `"--ntfy-server"` and its address.

## What has been tried

Nobody has run Rune in any of the three applications yet. The parts of T3 Code, Paseo and Zed that talk to an
agent were read in their public source on 24 December 2026, and Rune's tests send the messages
found there: a whole T3 Code conversation, with a question, an approval, a stop and a restart, and
what Paseo and Zed do differently. The steps inside each application come from its own
documentation. If one of them does not work for you, please
[open an issue](https://github.com/AadiXC0DE/Rune/issues).

## Before you start

On the computer that holds your code:

1. Install Rune and connect a provider in a terminal: `rune connect`.
2. Check that it answers: `rune ask "say hello"`.
3. Find out where it is, for an application that does not find it by its name: `which rune`, or
   `where.exe rune` on Windows. Give the application that path as the command.

An application starts Rune in your project's folder, with the settings, rules, skills and MCP
servers a session in the terminal has there.

## T3 Code

1. Open Settings, then Providers, then Add provider, and choose Show more.
2. Under Local ACP command enter `rune` as the executable and `acp` as its one argument, and a
   name such as Rune.
3. Start a thread and choose a model of Rune. The mode and the reasoning effort are among the
   options of the model.

T3 Code answers some approvals by itself, by the permission mode of the thread: in Auto and Full
access all of them, in Auto-accept edits the changes inside the folder. Rune's own rules and its
reviewer decide first what is asked at all. For the phone, follow
[Remote access](https://github.com/pingdotgg/t3code/blob/main/docs/user/remote-access.md) in T3
Code's documentation.

## Paseo

1. Add Rune to `~/.paseo/config.json`:

```json
{
  "agents": {
    "providers": {
      "rune": {
        "extends": "acp",
        "label": "Rune",
        "command": ["rune", "acp"]
      }
    }
  }
}
```

2. Run `paseo reload`.
3. Start an agent and choose Rune.

To pair a phone, open Settings, then your host, then Pair Device.

## Zed

1. Open Agent Settings, External Agents, Add Agent, Add Custom Agent. Zed opens your settings.
2. Add Rune:

```json
{
  "agent_servers": {
    "Rune": {
      "type": "custom",
      "command": "rune",
      "args": ["acp"],
      "env": {}
    }
  }
}
```

3. Start a thread with Rune in the agent panel.

Without a connected provider Zed offers to connect one: the list of `rune connect` opens in a
terminal, and the thread goes on when you have chosen.

## What each of them shows

| | T3 Code | Paseo | Zed |
|---|---|---|---|
| Answer, reasoning, commands, changes, plan | yes | yes | yes |
| Model, effort and mode | yes | yes | yes |
| Approvals, for as long as you need | yes | yes | yes |
| Questions with choices | yes | no | yes |
| Tokens of each turn | yes | yes | yes |
| Cost of the session | yes | no | yes |
| Notices apart from the conversation | yes | no | yes |
| Sessions started elsewhere | yes | yes | yes |

This is what their source does with what Rune sends. Where a client cannot show a question, the
model is not offered the tool to ask one, and a notice comes with the reasoning.

## Good to know

- An approval waits as long as the application is connected. `rune sessions` in a terminal lists
  the session as waiting, with its question. Set `acp_permission_timeout_ms` in `[limits]` if you
  would rather have it refused after a time.
- The computer has to stay awake: the phone shows the session, it does not run it.
- A session belongs to its folder. `rune resume` in that folder opens it in the terminal after the
  application has closed it, and the application lists the sessions of the terminal.
- When something goes wrong, start Rune with `acp --log-file rune-acp.log` and look there. Standard
  output carries the protocol, so nothing else is written to it.
