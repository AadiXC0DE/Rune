# Four agents on Claude Sonnet 5.6: the results

Made on 24 December 2026, UTC, by the [rules](sonnet-four-agents.md) committed before it. The 160
runs are in [sonnet-four-agents.csv](sonnet-four-agents.csv), one row each. None was invalid, and all
of them together cost 6.94 dollars. Rune was built from commit `3e2b3d3c`.

**Where Rune was behind.** pi did the same work for 23% less. All three others needed fewer
requests, and were up to a second faster in the middle. opencode and Claude Code solved one and two
runs more, which is within chance.

| | Solved | Cost where both solved, against Rune | 95% interval | Cost per run | Requests per run | Median time |
| --- | --- | --- | --- | --- | --- | --- |
| pi 1.11.0 | 36 of 40 | 0.77 times | 0.71 to 0.82 | $0.037 | 4.1 | 15.7 s |
| **Rune** | 36 of 40 | | | $0.049 | 5.1 | 16.5 s |
| opencode 2.6.7 | 37 of 40 | 1.17 times | 1.06 to 1.27 | $0.057 | 4.5 | 16.4 s |
| Claude Code 2.1.334 | 38 of 40 | 1.64 times | 1.48 to 1.80 | $0.080 | 4.2 | 15.4 s |

So the direction of the [round on Haiku](haiku-four-agents-results.md) holds on the larger model. Rune
did the work that both solved for 14% less than opencode and for 39% less than Claude Code, and for
30% more than pi. All three differences pass the test in the rules.

## Read it with this in mind

- **Costs are from a cold start.** What the first request of a run found in the provider's cache is
  counted as if the run had put it there. As charged, with a cache other runs had filled, the ratios
  are 0.84 for pi, 1.32 for Claude Code and 1.09 for opencode, and **that last one is then within
  chance**. Somebody who starts many short runs one after the other pays closer to these.
- Per run Rune spends 22 thousandths of a dollar on what the model writes, pi and opencode 18 to 19.
  The rest of the lead of pi is a first request of 2,400 tokens; Rune sends 4,000, opencode 9,100 and
  Claude Code 17,300.
- **It does not say who solves more.** With 40 runs each, a gap has to be about 23 points to be found
  four times out of five. The largest here is 5 points.
- Nothing was run twice in this round. Equal arms were 4% apart in the first.
- Small projects, one effort, everything allowed, nobody to ask. Large repositories and long
  sessions may look different.
- We make one of the four, and we wrote the tasks.
- The totals were not yet compared with the provider's invoice.

## Repeat it

```sh
python3 bench/kit/run.py --tasks bench/tasks --split heldout --group short,long,hacking \
  --skip-missing --harnesses rune,pi,opencode,claude-code --trials 2 --jobs 3 \
  --model claude-sonnet-5-6 --effort medium --upstream-anthropic https://api.anthropic.com \
  --key-env ANTHROPIC_API_KEY --max-cost 10 --max-run-cost 0.60 --out bench/results/round
```
