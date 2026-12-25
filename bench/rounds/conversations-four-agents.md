# Four agents in long conversations: the rules, written before the first run

This page was committed before any run of the round was paid for. The results go into a page of
their own beside it, whatever they say. We make one of the four agents, wrote the conversations and
their checks, so read it as a measurement you can repeat.

## Question

The rounds before gave an agent one message and waited. People talk to one for an afternoon: they
ask, have something changed, take a part of it back, say once what must always hold, ask about
something from an hour ago. What does such a conversation cost, and what does an agent forget when it
has to shorten it?

## Work

The three conversations marked `heldout` in [`conversations`](../conversations), of 11 and 12
messages each, on small projects in Python, JavaScript and TypeScript. In one of them the user
pastes half a megabyte of text, so that every agent has to shorten the conversation. After each
message a check looks at a copy of the project, or at the answer where a question was asked, and at
every rule the user has stated so far.

Before the round pi was run once on the other three, and Rune five times, in whole or in part. Rune
lost one of them at first, and what that showed was repaired before this round: it is the agent that
was tuned on conversations of this kind, and the other three were not. **No agent has been run on
these three**, and nobody who changed Rune has read them.

Two trials for each conversation and arm: 24 runs, 272 messages.

## Arms

pi 1.11.0, opencode 2.6.7 and Claude Code 2.1.334, and Rune as the static Linux build of the commit
the results name. Each goes on with a conversation in its own way, as
[the kit](../kit/README.md#conversations) says. All are told that the model has a window of 100,000
tokens. Left alone they would shorten at very different lengths, from 200,000 tokens to nearly a
million.

## Model

`claude-haiku-5-5` at effort `medium`, over Anthropic's own API, with the meter of the rounds before.
A request of more than 100,000 tokens costs five times as much for each token on this model, which is
why the window is where it is.

## What is measured

- The cost of a conversation from a cold start, as a ratio to Rune where both finished it, with the
  interval and the test of [the first round](haiku-four-agents.md).
- Beside it, always: messages passed, rules that hold at the end, how often the cache held from one
  message to the next, requests and time for each message. Where Rune is behind, the page of results
  says so first.

A message that the check judges wrongly for every agent, for a reason we can show, is named on the
page of results. It is not taken out.

## What it can show

With six conversations an arm it can show large differences in cost, of a third or more. It cannot
show who does the better work: a few messages more or less are chance. An agent that does nothing
keeps every rule, so the rules are read beside the messages passed.

## When it stops

At 3.50 dollars, and one conversation at 0.80 dollars or 15 to 20 minutes for a message. Whole blocks of all
arms are left out when the money ends, never single arms.
