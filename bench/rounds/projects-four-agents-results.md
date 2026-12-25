# Four agents in real projects: the results

Made on 25 December 2026, UTC, by the [rules](projects-four-agents.md) committed before it. The 43
runs are in [projects-four-agents.csv](projects-four-agents.csv), one row each. All that was sent
cost 17.61 dollars. Rune was built from commit `9a8a8bf8`.

**Every run solved its task, whichever the agent.** So these tasks are too easy to tell who solves
more, and only what the work cost is left to compare.

**Where Rune was behind.** pi did the same work for about a fifth less. That is the best guess, and
anything from 2% to 36% less fits these runs; by the stricter test of the rules it could be chance.
opencode was faster in the middle, by 24 seconds.

| | Solved | Cost against Rune | 95% interval | Cost per run | Requests per run | Median time |
| --- | --- | --- | --- | --- | --- | --- |
| pi 1.11.0 | 10 of 10 | 0.80 times | 0.64 to 0.98 | $0.310 | 8.6 | 164 s |
| Claude Code 2.1.334 | 10 of 10 | 1.00 times | 0.87 to 1.11 | $0.384 | 9.7 | 185 s |
| **Rune** | 10 of 10 | | | $0.385 | 9.4 | 163 s |
| opencode 2.6.7 | 10 of 10 | 1.04 times | 0.81 to 1.32 | $0.401 | 9.8 | 138 s |

**No agent can be told from Rune by its cost here.** On small projects Rune was clearly cheaper than
[opencode and Claude Code](sonnet-four-agents-results.md): there the first request, which Rune keeps
short, is a large part of a run. In a project of 50,000 lines and more most of the money goes into
the files an agent reads, and that lead is gone.

## Read it with this in mind

- **It stopped early.** 56 runs were meant. The money ended after 43, and by the rules only whole
  blocks count, one run of each agent on the same task: ten blocks, 40 runs. Three of the seven
  tasks were done twice and four once.
- **One block is left out because a run took the machine down.** In it opencode's model wrote a
  shell script that started itself again and again, until the computer had no memory left and the
  runner was ended with it. The other three had solved the task by then. There was not enough money
  left to make the run again. Its three finished runs are in the file and not in the table.
- **The machine was not quiet.** The round was interrupted twice from outside and taken up again,
  and other work ran beside it. The times are worth less than the costs, which do not depend on it.
- Two tasks make most of the difference to pi: on them Rune cost about twice as much, on the other
  five about the same.
- Costs are from a cold start: what the first request of a run found in the provider's cache is
  counted as if the run had put it there. As charged they are up to 4% lower.
- Seven tasks, one model, one effort, everything allowed, nobody to ask. No agent was run twice as a
  check of how far equal runs differ.
- We make one of the four, chose the projects and wrote the texts of the tasks.
- The totals were not compared with the provider's invoice.

## Repeat it

```sh
python3 bench/kit/run.py --tasks bench/projects --split heldout \
  --harnesses rune,pi,opencode,claude-code --trials 2 --jobs 2 \
  --model claude-sonnet-5-6 --effort medium --upstream-anthropic https://api.anthropic.com \
  --key-env ANTHROPIC_API_KEY --max-cost 19 --max-run-cost 2 --out bench/results/round
```
