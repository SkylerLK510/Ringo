# What a choice of tools costs

An agent that has its own tools and Ringo's `do` can do more than with either alone. It can also cost more. This note
says where that cost comes from, what the standard mode of
[native tools](../reference/NATIVE-TOOLS.md#beside-an-agents-own-tools) does about it, and what is still open. Checked on
2026-12-23. No live model run stands behind it: what was measured here is the size of requests and of replies.

## Where the cost is

An agent works in rounds, and each round sends everything again: tools, system text, conversation. Three things follow.

1. **Every tool is paid for in every round**, used or not.
2. **A round is dearer than a long reply.** One call that holds five steps saves four rounds.
3. **What is written to the cache is dear, and what is read from it is cheap.** On Claude Opus and Sonnet 5.6 a cached
   token costs 0.05 of an input token to read and 2 to write for an hour ([weights](../reference/TOKEN-USAGE.md#cost-weighted-usage-w-and-the-ledger)).
   Tools come first in what is cached. So a change to a tool's description writes the whole conversation again.

The third point is easy to miss, because raw token counts do not show it. Two arms with the same number of tokens can
differ in cost by how much of it was written.

## What others measured

| Study | Finding |
| --- | --- |
| [Harness design for coding agents](https://arxiv.org/abs/2609.20804), SWE-bench Verified | Which tools are best depends on the model. A 550B model solved 69.4% with only a shell ($1.11 a task) and 65.8% with predefined tools ($2.33). Another solved 45.4% with only a shell and 68.6% with predefined tools |
| [Restricting an agent to `execute_code`](https://arxiv.org/abs/2607.10569), SWE-bench | One tool alone cut Codex's cost by 19.9% (17.1 calls a run, not 22.9). For Claude it cost 14.4% more (not significant), with 39.9% more output |
| [MiniMax Code](https://arxiv.org/abs/2612.13801), 150 coding tasks | Calls written as a program: 23% fewer tokens, 28% fewer requests, score 49.1 to 51.1 (the interval includes no change). Putting 162 tools behind a search cut the estimated cost by 43.8% and took 26% more requests |
| [Fewer tools in GitHub Copilot](https://github.blog/ai-and-ml/github-copilot/how-were-making-github-copilot-smarter-with-fewer-tools/) | About 40 tools cut to 13, with a small gain in tasks solved |

Two lessons. Taking an agent's own tools away helps one model and hurts another, so that is not a good default. And what
costs is the number of tools described up front and the number of rounds, not that there is a choice.

## What the standard mode does

| Cause | Answer |
| --- | --- |
| Two sets of tools in every request | `do` is described in about 1.5 KB. Its rarer steps are behind `more` |
| Two ways to start helpers, the longest of Claude's descriptions | The agents' own subagents are off. `do` has helpers, which the owner sees and can stop |
| A choice at each step | The description says which to take: `do` first for the files here, the others for what it does not do |
| One step a call | It says that each call sends the conversation again and shows a call with several steps |
| Plugins' agents described when an MCP server is given | The owner's plugins are off in turns that would not have loaded them |
| Another description in each mode | One text in `ask`, `auto` and `full` |

The first request of a turn is 20% smaller than without the tool for Claude, and 12% for Codex
([table](../reference/NATIVE-TOOLS.md#beside-an-agents-own-tools)). Whether a task costs less depends on how many rounds
a model takes, which only a live run can show.

## Tried and dropped: sending what the shown code uses

`show` could add the declarations that the shown function calls, so that no round is spent on looking them up. It added
about 500 bytes to a median Rust function and 170 to a Python one. In a replay of recorded sessions, 7% of the rounds
that showed code were followed by one that was only such a lookup, and of the names looked up a little over half would
have been sent. To pay for itself it would have to save a round after 11% to 28% of them (an estimate). So it would cost
more on average, and it was removed.

## Languages

**What Ringo is written in does not change what a model costs.** The time spent in tools was a small part of a turn, and
tokens are decided by what a tool says, not by how fast it says it. So `do` stays in Rust. The earlier
[language note](multi-orchestrator/LANGUAGE-AND-VERIFICATION.md) covers the other reasons.

**What a model writes in does.** In [a study of coding agents in different languages](https://arxiv.org/abs/2607.22807),
runs in OCaml took 1.28 to 1.69 times the tokens of runs in Python. So steps stay plain lines: having models write OCaml
to call tools would cost more.

**What a project is written in should not matter.** `do` now finds functions, types and modules by name in OCaml and
OxCaml, and in Rattle, whose files have Rust's syntax. A name in place of a whole file is where a tool like this saves.

- [OxCaml](https://oxcaml.org/) makes no promise that its extensions stay as they are.
- [Rattle](https://github.com/anthropics/rattle) is a research preview for x86-64 Linux, not meant for production. It is
  read here, not used.

## What a live run has to show

The default stays off until it does. With `scripts/bench_live_tools.py` ([how](../reference/LIVE-TOOLS-BENCH.md)):

1. **Arms:** no tool against the standard (`--candidate choice`), for Claude and Codex, in `--mode auto`, so that both can
   run their tests. Strict is for finding out why, not for the decision.
2. **Tasks:** held out, at least twelve, of the kinds a day has: find something, change one place, change many, repair a
   failing test. Several repeats. Each arm warms the cache first.
3. **To turn it on by default, for each provider on its own:** no fewer tasks solved, no more raw tokens (the
   [adoption rule](EXPERIMENTS.md)), and a lower weighted cost with an interval that leaves out zero.
4. **To look at in any case:** steps in each call of `do`, how often `more` is asked for, and which own tool was used for
   something `do` could have done. If most calls hold one step, the description is what to change.
