# Four agents on Claude Sonnet 5.6: the rules, written before the first run

This page was committed before any run of the round was paid for. The results go into a page of
their own beside it, whatever they say.

## Question

The [round on Claude Haiku 5.5](haiku-four-agents-results.md) found that the same work costs less
with Rune than with opencode and Claude Code, and more than with pi. Does the direction hold on a
larger model, which people use for daily work? One model answers that for one model.

## What is as in the first round

[Its rules](haiku-four-agents.md) hold here word for word where this page says nothing else: the
versions of pi, opencode and Claude Code, how each is started, the 20 tasks kept back, the measures,
what does not count, and the wall with the only key in the meter.

## What differs

- **Model:** `claude-sonnet-5-6` at effort `medium`, over Anthropic's own API.
- **Rune:** the static Linux build of commit `3e2b3d3c`, which is newer than the one of the first
  round. Between them lie the fixes of a review and nothing that was measured on these tasks.
- **Two trials** for each task and arm, 160 runs, and no second arm of Rune. A run costs about ten
  times as much here. The first round found equal arms 4% apart.
- **It stops at 10 dollars**, and one run at 0.60 dollars.

## What it can show

With 40 runs an arm, the interval of the main measure reaches about 15% to each side, so a gap
smaller than about 20% will most likely read as "could not tell". A gap in the tasks solved would
have to be about 23 points. A direction that differs from the first round is reported first.
