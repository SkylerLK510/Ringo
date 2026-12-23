# Picking what a fresh agent is told

[Research overview](RESEARCH.md) · [Context compaction](../architecture/CONTEXT-COMPACTION.md) · [Documentation](../README.md)

Date: 2026-12-22. Status: built, off by default (`RINGO_SELECT_RECORD=1`), measured offline only. No live agent has
been compared with and without it.

When a conversation is cheaper to restart than to continue, Ringo starts a fresh agent from its own record of the
turns, made without a model call. A record that does not fit was cut by age: the newest turns whole, each older turn
to the same short form. This change picks what goes in by what it is worth to the next agent, in the same number of
bytes.

## Result

These measurements predate review fixes to the selection budget, fenced text, failure retention and command filtering.
The replay now charges the selection notice and computes each variant's ceiling from its own archive. The original
private sessions have not been rerun with these changes.

Both records at the default limit (60,000 bytes), each at most as long as the one it stands in for. "Went back to" is
the share of the paths, identifiers and numbers that the recorded agent took from earlier turns and that the record
would have held. Difference in points, with a 95% interval over independent sessions.

| Held-out half: 17 sessions, 12 independent | By age (today) | Picked | Difference | Sessions better / worse |
|---|---|---|---|---|
| Details the agent went back to in the next turn | 35.9% | 53.4% | +17.5 [+6.5, +26.5] | 10 / 1 |
| Details it went back to in any later turn | 22.1% | 39.4% | +17.3 [+12.6, +21.8] | 10 / 0 |
| Ordinary words its next reply took from earlier turns | 99.8% | 87.8% | **−12.0 [−27.3, −2.2]** | 0 / 8 |
| Sentences the owner typed, held word for word | 100% | 100% | 0 | 0 / 0 |
| Record size, mean bytes | 16,145 | 15,967 | | |

| Development half: 15 sessions, 12 independent | By age (today) | Picked | Difference | Sessions better / worse |
|---|---|---|---|---|
| Details, next turn | 38.5% | 53.8% | +15.3 [+7.6, +22.1] | 10 / 1 |
| Details, any later turn | 22.8% | 43.5% | +20.6 [+15.6, +25.9] | 9 / 0 |
| Ordinary words | 90.3% | 92.2% | +1.9 [−4.2, +9.4] | 5 / 2 |
| Sentences the owner typed | 100% | 100% | 0 | 0 / 0 |

What this does and does not say:

- **It costs some explanation.** More exact detail in the same bytes leaves less of the replies' wording. On the
  held-out half one short session, with eight such words to find in two replies, makes up 7.8 of the 12 points; the
  others that lost any lost 1 to 18.
- **Most of the gain is the commands.** Without separately captured commands (ordinary step summaries remain), picking alone gives +2.1 [+0.1, +5.7]
  for the next turn and +3.2 [+0.1, +9.0] later on the held-out half (+4.2 [−1.0, +8.8] and +8.3 [+2.6, +15.9] on the
  development half). With the commands but newest first instead of weighed, the held-out gains are +9.2 [−1.2, +18.8]
  and +5.9 [−4.1, +14.1], and ordinary words fall by 18.6. It takes both.
- **It holds at tighter limits, by less.** At 16,000 bytes the held-out gains are +15.7 and +14.8 points, at 8,000
  +11.9 and +16.6 (development half: +10.3 and +14.4, +3.2 [−1.3, +6.8] and +8.6). There the owner's sentences no
  longer all fit, and the picked record holds 1 to 4 points fewer of them than today's. The shell's limit is 60,000.
- **It is not a task result.** Holding a detail is not the same as using it, and an agent can often find a missing one
  again by looking. The measure is also close to what the picking aims at; the last two rows are there because it does
  not aim at them.

## What was wrong with cutting by age

The replay below shows where the details an agent went back to had first stood (all 32 sessions):

| Said or run in | Next turn (12,913 details) | Later turns (61,808) | In today's whole record? |
|---|---|---|---|
| The text of commands | 36.2% | 34.6% | no: a step tells a described command by its description |
| Tool output only | 17.6% | 23.6% | no |
| One-line steps and file names | 16.0% | 15.4% | yes |
| Agents' final replies | 14.2% | 6.0% | yes |
| Bodies of edits | 10.5% | 17.1% | in part, by the diff |
| The owner's messages | 3.6% | 2.3% | yes |
| What agents said on the way | 1.9% | 0.9% | no |

About a third of them were in commands the record does not keep, and only 5% to 32% of any row came from the newest
turn, which is the one part cutting by age protects.

## How it picks

`cli/src/record_select.rs`. It runs only when the ordinary record leaves something out.

1. **Take the turns apart** into sentences, lines and commands. A unit is a slice of the original; nothing is
   rephrased.
2. **Set the floor.** The newest turn, the owner's first request, their rules and corrections, and every message short
   enough to have been typed go in before anything competes, in up to half the space. A long message is mostly paste,
   so only its prose does.
3. **Weigh the rest.** Each detail in a unit is worth the chance that an agent goes back to it, given what is known
   when the record is made: how many turns used it, whether the newest did, whether it stood in a command, a reply or
   a file list. A detail already in the record is worth nothing more, so nothing is told twice.
4. **Pick by worth per byte** until the space is used. A line comes with the heading it is read under.
5. **Show the cuts.** `[…]` marks each place something was left out. Each turn names its lines in the whole record
   (`[lines 120-164]`), so an agent can open just those.

The weights are 22 fixed integers from a logistic regression on the development half. All arithmetic is on integers
and ties break by position, so a conversation gives the same record on every platform and every run. The slowest
record in the replay took 53 ms.

With selection enabled, Ringo keeps successful commands for this (200 a turn, 2,000 bytes each, marked where cut). Lines that may hold a
credential are replaced before they are stored, and in the steps a picked record shows; the check is a list of
patterns and can miss one.

## What the research says

Each figure is the source's own. None was reproduced here.

| Source | Finding | What it changed here |
|---|---|---|
| Woolford, transparent compaction ([arXiv 2610.20116](https://arxiv.org/abs/2610.20116)) | Keeping user messages and visible prose word for word and dropping tool output recalled 94–100% of planted facts, against 64–84% for a model's summary. 58 of 61 commitments came from user messages. | The owner's words are a floor and do not compete. |
| AGORA ([arXiv 2605.26596](https://arxiv.org/abs/2605.26596)) | Choosing whole steps with a scorer that calls no model; the structural floor is "the dominant quality lever". | Same: without the floor, owner sentences held fall from 100% to 11%. |
| ReCAP, Persistent Context Graphs ([arXiv 2609.40118](https://arxiv.org/abs/2609.40118)) | The closest earlier work. Selects past context by overlap with the next request, attention and dependencies, with no model call. Lost in Conversation accuracy 85.4 against 65.6 with full context (Qwen3-Coder). | Tried the next-request signal; see below. |
| Questions that come later ([arXiv 2610.27301](https://arxiv.org/abs/2610.27301)) | Selecting for a known question gains 11.4 points on it and nothing on average on later hidden ones (−0.4 [−1.5, +0.6]). | "Any later turn" is measured beside "next turn". |
| Task continuity after compaction ([arXiv 2611.38421](https://arxiv.org/abs/2611.38421)) | Verbatim compaction kept the direction of work in 24 of 35 cases against 12 and 13 for the alternatives. Cuts that were not marked made agents stop and ask. | Every cut is marked. |
| Systematic study of compaction ([arXiv 2609.32961](https://arxiv.org/abs/2609.32961)) | Fewer tokens did not mean lower cost or time. | No cost claim is made here. |
| Lin and Bilmes ([NAACL 2010](https://aclanthology.org/N10-1134/)); Tang et al. ([arXiv 2008.05391](https://arxiv.org/abs/2008.05391)) | Greedy choice by gain per cost for text under a length budget. The often quoted 1−1/√e bound had a flawed proof; about 0.405 is proved for a modified greedy. | The method. No bound is claimed: the floor and the headings fall outside the theorem. |

## Tried and dropped

- **Weighing up what the owner's next message names.** Ringo has that message when it makes the record, so this looked
  like the strongest signal. On the development half, before the last fit, taking it out changed the next turn by −0.8
  points [−2, 0] and later turns by +2.9 [0, +8]. In no group of turns was it worth more than 1.2 points, including
  those whose message named three or more things last mentioned over two turns before (0.1). What the message names is
  already in the prompt.
- **Weighing identifiers only.** It holds the most detail (+23.8 next turn, held out) and loses 40 points of ordinary
  words.
- **Carrying what agents said on the way.** Under 2% of what was gone back to.

Taking out the reuse signal costs under a point on the development half and gains 1.4 on the held-out half: it is not
shown to help. Recency adds 0.5 to 3.4 points. Where a term stood gives up at most 5 points of detail to keep 15 to 23
of ordinary words. The weights keep all three as fitted.

## How it was measured

`scripts/record_replay.py`, with no model call. A recorded session shows what its agent needed: a detail it used in a
turn before that turn's owner message or any tool result had shown it can only have come from earlier turns. At every
turn from the fourth on, the script asks the real record builder (`recordrun`, built with `--features turnrun`) for
the record a fresh agent would have been sent, and counts those details in it.

- The sessions are 32 of one person's Claude Code and Codex conversations of four or more turns, from this machine.
  They stay private; only totals are published.
- Sessions that share an owner message (a scenario run twice, a conversation resumed) count as one. That makes 24
  independent ones, split in half by a hash. Intervals resample those, 2,000 times.
- Weights, shares and the word weight were set on the development half. The table of where details came from, which
  led to carrying commands, was made from all 32 sessions, so that choice had seen the held-out half.
- **The held-out half was run three times.** The first run was blind: +16.9 and +17.2 points of detail, −10.9 of
  ordinary words. It also showed a fault: in one session a short owner message inside markup was taken for paste and
  dropped, so owner sentences fell to 90.9%. The floor now keeps every short message whole, and a second run gave the
  same gains with 100%. A review then found that the list of common words had been counted over both halves and that a
  unit could be passed over after its turn had been opened. Both were fixed, the weights fitted again on the
  development half alone, and the third run is the table above. Apart from that one rule, nothing was changed in
  answer to a held-out result.

To repeat it on your own transcripts, keeping them outside the checkout:

```sh
cargo build --release --manifest-path cli/Cargo.toml --features turnrun --bin recordrun
python3 scripts/record_replay.py convert ~/.claude/projects ~/.codex/sessions --out /outside/sessions
python3 scripts/record_replay.py score --sessions /outside/sessions --binary cli/target/release/recordrun --split test
```

## Limits

- One person's sessions, 24 independent, many of them short. The held-out half is all Claude Code; the Codex sessions
  fell in the development half.
- The recorded agents had their whole conversation. A fresh one might ask for different things.
- The replay has no git diff in either record, and rebuilds steps from transcripts, which is close to what the shell
  lists but not the same.
- What stood only in tool output is still not carried. That is 18% to 24% of what agents went back to, and the next
  thing to try.
- The record a `/restart` carries over is still cut by age.

## What would settle it

The [benchmark protocol](../architecture/CONTEXT-COMPACTION.md#benchmark-protocol-for-long-codex-tasks) with
`RINGO_SELECT_RECORD` as the only difference between the arms: task checks passed, owner rules kept, repeated lookups
and tokens to finish. It needs paid model calls, so it waits for the owner's go-ahead, and so does making this the
default.