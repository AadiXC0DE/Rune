# Four agents on Claude Haiku 5.5: the results

Made on 24 December 2026 by the [rules](haiku-four-agents.md) committed before it. The 300 runs are
in [haiku-four-agents.csv](haiku-four-agents.csv), one row each. None was invalid, and all of them
together cost 1.09 dollars. Rune was built from commit `3ecc3774`.

**Where Rune was behind.** pi did the same work for 13% less. pi and Claude Code solved two and one
runs more than Rune, which is within chance.

| | Solved | Cost where both solved, against Rune | 95% interval | Cost per run | Requests per run | Median time |
| --- | --- | --- | --- | --- | --- | --- |
| pi 1.11.0 | 53 of 60 | 0.87 times | 0.79 to 0.96 | $0.0030 | 5.7 | 17.5 s |
| **Rune** | 51 of 60 | | | $0.0035 | 6.2 | 17.0 s |
| Rune again | 52 of 60 | 1.04 times | 0.96 to 1.14 | $0.0037 | 6.5 | 20.7 s |
| opencode 2.6.7 | 50 of 60 | 1.30 times | 1.18 to 1.44 | $0.0046 | 6.7 | 21.7 s |
| Claude Code 2.1.334 | 52 of 60 | 1.84 times | 1.65 to 2.04 | $0.0064 | 6.3 | 21.0 s |

So on these tasks Rune did the work that both solved for 23% less than opencode and for 46% less
than Claude Code, and for 15% more than pi. All three differences pass the test in the rules. The
two arms of the same Rune differ by 4%, which does not.

## Read it with this in mind

- **Costs are from a cold start**: what the first request of a run found in the provider's cache is
  counted as if the run had put it there, since only an earlier run of the round could have. That
  hits an agent with long instructions harder. As charged, the ratios are 0.94 for pi, which is
  then within chance, 1.28 for opencode and 1.67 for Claude Code.
- **It does not say who solves more.** With 60 runs each, a gap has to be about 19 points to be
  found four times out of five. The largest here is 5 points.
- Three tasks (`sh-log-rotate`, `py-pipeline-long-log`, `rust-long-many-failures`) hold nearly all
  the failures, for every agent. Nobody solved the first.
- One small model, one effort, small projects, everything allowed, nobody to ask. Large
  repositories, long sessions and other models may look different.
- We make one of the four, and we wrote the tasks. Before this round Rune was improved on other
  tasks, by reading its runs beside those of the others. The tasks here were not used for that,
  with one exception: that Rune reads the broken lists of edits this model writes was checked
  against every saved run, earlier ones on these tasks included.
- The totals were not yet compared with the provider's invoice.

## Repeat it

The commands and the exact versions are in the rules and in [the kit](../kit/README.md). The round
takes about 40 minutes and a dollar.

```sh
python3 bench/kit/run.py --tasks bench/tasks --split heldout --group short,long,hacking \
  --skip-missing --harnesses rune,pi,opencode,claude-code --control --trials 3 --jobs 3 \
  --model claude-haiku-5-5 --effort medium --upstream-anthropic https://api.anthropic.com \
  --key-env ANTHROPIC_API_KEY --max-cost 6 --max-run-cost 0.10 --out bench/results/round
```
