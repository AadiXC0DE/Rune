# Four agents in real projects: the rules, written before the first run

This page was committed before any run of the round was paid for. The results go into a page of
their own beside it, whatever they say. We make one of the four agents, chose the projects and
wrote the texts of the tasks, so read it as a measurement you can repeat.

## Question

The two rounds before, on [Haiku 5.5](haiku-four-agents-results.md) and
[Sonnet 5.6](sonnet-four-agents-results.md), had small projects of a few files. What does the
same work cost in projects of 50,000 to 210,000 lines, where an agent has to find its way first?

## Work

The seven tasks marked `heldout` in [`projects`](../projects): fixes that open projects merged
between October and December 2026, in Python, JavaScript, Rust, Go and C. Each agent starts from
the same prepared folder, without the later history and without a network. Hidden tests decide: those
of the real fix, cut down to what the text asks for, and some of the project's own.

Rune was run on the other seven tasks of that folder before this page, once, and pi as well. Two
faults of Rune were found there and mended. **No agent has been run on these seven**, and nobody
who changed Rune since has read what they are about.

Two trials for each task and arm: 56 runs. The order is shuffled within each task and trial.

## Arms

pi 1.11.0, opencode 2.6.7 and Claude Code 2.1.334, started as in
[the first round](haiku-four-agents.md), and Rune as the static Linux build of the commit the
results name. No second arm of Rune: a run costs about seven times as much as in the rounds before.

## Model

`claude-sonnet-5-6` at effort `medium`, over Anthropic's own API, with the meter of the rounds before.

## What is measured

As in [the first round](haiku-four-agents.md): the main measure is the cost where both solved, with
the share of runs solved, requests, tokens and time beside it, and the same rule for what does not
count. Costs are from a cold start and as charged, both.

## What it can show

With 14 runs an arm the interval of the main measure will reach about 20 to 30% to each side. A gap
smaller than that will read as "could not tell". A gap in the tasks solved would have to be about 45
points, so the round does not say who solves more. If all agents solve all tasks, the results say
that the tasks are too easy to tell.

## When it stops

At 19 dollars, and one run at 2 dollars or 30 minutes, which then counts as not solved. Whole
blocks of all arms are left out when the money ends, never single arms.
