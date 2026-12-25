# Four agents in long conversations: the results

Made on 25 December 2026, UTC, by the [rules](conversations-four-agents.md) committed before it. The
272 messages of the 24 conversations are in
[conversations-four-agents.csv](conversations-four-agents.csv), one row each. All that was sent cost
2.58 dollars. Rune was built from commit `f0fb78a5`.

**Where Rune was behind.** Claude Code answered every message rightly, Rune 65 of 68. Rune needed the
most requests, six for a message where the others needed about four, wrote twice as much as opencode
and pi, and took the longest. pi and opencode did the same work for less.

| | Messages passed | Cost where both finished, against Rune | 95% interval | Cost per conversation | Requests per message | Median time per message |
| --- | --- | --- | --- | --- | --- | --- |
| pi 1.11.0 | 64 of 68 | 0.65 times | 0.60 to 0.73 | $0.098 | 3.8 | 12.4 s |
| opencode 2.6.7 | 65 of 68 | 0.75 times | 0.70 to 0.81 | $0.074 | 3.5 | 11.5 s |
| **Rune** | 65 of 68 | | | $0.111 | 6.0 | 18.5 s |
| Claude Code 2.1.334 | 68 of 68 | 1.86 times | 0.96 to 2.49 | $0.147 | 4.1 | 16.2 s |

The comparison of cost counts only conversations that both agents finished without a fault: two each
for pi and opencode, none of them the long one, and four for Claude Code. That is little.
Without a fault Claude Code finished 6 of 6 conversations, Rune 4, opencode and pi 3.

What did not differ: no agent broke a rule that was stated once and never again, in conversations of
eleven and twelve messages.

**Going on from the cache.** When the next message came, Rune and Claude Code read what was there
before from the provider's cache every time, 62 of 62, opencode and pi 58 times of 62.

**The long conversation costs most.** One of the three has five files pasted into it. There a
conversation cost 0.17 dollars with opencode, 0.24 with pi, 0.26 with Rune and 0.36 with Claude Code;
in the two others between 0.025 and 0.042. Rune shortened the most often, 23 times in all, which is
part of its many requests.

## Read it with this in mind

- **Rune was tuned on this kind of work and the others were not.** The day before it lost one of the
  practice conversations, and what that showed was repaired before this round. The three
  conversations of the round had not been run or read by anybody who changed it. The five attempts at
  the lost one are in [conversations-practice.csv](conversations-practice.csv).
- A few messages more or less are chance. With six conversations for each agent, 68 and 65 of 68
  cannot be told apart for certain, and no difference below about a third in cost could be shown over
  all six.
- The window of 100,000 tokens is not what any of them would use on this model by itself. It makes
  them shorten at the same length, and was chosen because this model costs five times as much beyond
  it. Claude Code sent 17 requests that were longer, pi 4, opencode 3 and Rune none.
- Costs are from a cold start: what the first request of a conversation found in the provider's cache
  is counted as if the conversation had put it there.
- Three projects of a few hundred lines, one model, one effort, everything allowed. The messages are
  fixed beforehand and follow each other within seconds, so nobody corrects an agent.
- We make one of the four, wrote the conversations and wrote their checks.
- The totals were not compared with the provider's invoice.

## Repeat it

```sh
python3 bench/kit/run.py --tasks bench/conversations --split heldout   --harnesses rune,pi,opencode,claude-code --trials 2 --jobs 2 --window 100000   --model claude-haiku-5-5 --effort medium --upstream-anthropic https://api.anthropic.com   --key-env ANTHROPIC_API_KEY --max-cost 3.5 --max-run-cost 0.80 --out bench/results/round
```
