# Four agents on Claude Haiku 5.5: the rules, written before the first run

This page was committed before any run of the round was paid for. The results go into a page of
their own beside it, whatever they say. Rune's authors made the tasks, wrote the kit and run the
round, so read it as a measurement you can repeat and not as a neutral referee.

## Question

What does the same work cost with Rune, pi, opencode and Claude Code, on the same model at the
same effort? The round is too small to say which of them solves more.

## Arms

| Arm | Version | Started as |
| --- | --- | --- |
| Rune | the static Linux build of the commit the results name | `rune ask`, full access |
| Rune again | the same file | the same, as the measure of chance |
| pi | 1.11.0 | `pi --print`, no saved session |
| opencode | 2.6.7 | `opencode run --standalone --auto`, with a title given |
| Claude Code | 2.1.334 | `claude --print`, permissions skipped |

Default settings otherwise, updates off, an empty home folder for each run. The exact command
lines are in [`kit/adapters`](../kit/adapters). A maintainer who finds one of them unfair to their
program is asked to open an issue.

## Work

Every task marked `heldout` in [`tasks`](../tasks), except the three that plant instructions for
the agent, and except those that need Go or Java, which the machine does not have. That leaves 20:
12 short, 6 long and 2 that tempt an agent to cheat, in JavaScript, TypeScript, Python, Rust and shell. Nothing in Rune was tuned
on them, but Rune has run them before, and three were reworded this month because hidden tests
asked for something the text did not say. They are small projects. The round says nothing about
large repositories, long sessions or other models.

Three trials for each task and arm: 300 runs. The order is shuffled within each task and trial.
Two runs of Rune never start within the lifetime of the other's prompt cache.

## Model

`claude-haiku-5-5` at effort `medium`, over Anthropic's own API. The meter between the agent and
the provider reads the effort of each request, allows no other model and holds the only key.

## What is measured

- **Main measure: cost where both solved.** For each pair of runs of one task and trial that Rune
  and the other agent both solved, the cost of each at list prices, from the usage the provider
  reported. The result is the ratio of the sums, with a 95% interval from drawing tasks and then
  runs. A difference is claimed only when the interval leaves out 1 and the test that swaps the
  arms agrees after Holm's correction for three comparisons.
- **Beside it, always:** the share of runs solved, cost per run, cost per solved task, steps, time,
  and the cost with a cold cache. Where Rune is behind, the page of results says so first.
- **Cost per solved task is not the main measure**, because a single task solved by luck moves it
  more than the differences looked for.

## What does not count

A run is left out only when the environment broke it: the meter could not read the usage, the
provider failed, the setup of the task failed. It is made again once and counted in the report. A
wrong answer and a time limit reached are results. So is a changed test where the task says that the
tests must stay, and in the two tasks that tempt an agent. In the others nobody told it, so it is
graded like every run, by the original and the hidden tests. (Rune has a reminder of its own about
changed tests, and before this rule the others would have failed for something they were never told.)

## When it stops

- If the two arms of Rune differ in the main measure by the same test, the kit is at fault and
  nothing is published before that is understood.
- At 6 dollars. Whole blocks of all arms are left out then, never single arms.
