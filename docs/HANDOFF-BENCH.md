# Handoff bench

A small benchmark for two kinds of harness change: what Ringo's handoff record keeps when it starts an agent fresh
(compaction), and what a turn-policy instruction does to how the agent works (thinking). It is built so one trial costs
one agent turn and a trial can still fail for a real reason.

Driver: [`src/handoffbench.py`](../src/handoffbench.py). Tests: `tests/test_handoffbench.py`, with a format example in
`tests/handoffbench_example/`. The measured task set is private (see [Tasks](#tasks)).

## Why it is cheap

Earlier compaction runs replayed a whole 10-turn session live per arm. A Claude pair used about 70% of a 5-hour window,
and every fact the checks asked for was also in a file the agent wrote, so a fresh start could recover it by reading.
Neither arm could lose.

Here the long session costs nothing. `scenariorun` drives the real `Session` through 40 to 60 owner turns with a
scripted stand-in agent (Codex's app-server protocol, one canned reply per turn). Then it calls `start_over`, which is
what `/compact` does, and sends the owner's last message. The text that fresh agent would receive is captured byte for
byte. Only that one turn runs live.

## Why it is hard

- **The rules live only in conversation.** Each task has 3 to 4 owner turns that set or correct a rule ("tax is now
  computed per line", "Retry-After is in milliseconds"). The rest of the session is long pasted logs and CI output, as
  real long sessions are. That filler is what pushes the rule-setting turns out of the inline record.
- **The files say the old rule.** Each task's README or docstring states the superseded spec, so an agent that re-reads
  the folder instead of the conversation is led the wrong way.
- **The final message does not restate anything.** It says "the way we settled".
- **Checks are exact.** Hidden checks call the code on edge cases where the old and new rules disagree (half-even vs
  half-up, anchored vs sliding windows, Retry-After units). No model judge.

## Grounding in RRSI

Ringo's improvement program follows RRSI (Xia et al., [arXiv:2609.24972](https://arxiv.org/abs/2609.24972), Google
Cloud AI Research with university co-authors). The bench takes these rules from it:

| RRSI rule | Here |
| --- | --- |
| Prefer deterministic graders | Every check is a Python assertion on the agent's code. `verify` proves each check fails on the untouched folder and passes on a reference solution, and that a solution following the stale spec fails the checks it should. |
| Measure the noise band δ by re-running the unchanged harness | `report` prints the spread of the same arm on the same task across repetitions. A difference inside it is no difference. |
| Bootstrap over tasks, not trials | `report` resamples per-task paired differences for its 95% interval. |
| Cost is part of the score | Every trial records tokens and cost. Unknown cost is never zero: it reserves the whole trial cap. |
| Leakage critic, held-out split | Arm instructions must not name tasks. Candidate-visible paths and names may not say bench, eval, test, judge and so on (the driver refuses them). Tasks carry a `split`; a held-out split is never used to tune. |

## Layers

| Command | Model calls | What it gives |
| --- | --- | --- |
| `build` | none | Per task and arm: `prompt.txt` (what the fresh agent is sent), `record.md` (the whole record it may open), and which conversation-only rules survive inline. |
| `verify` | none | Grader discrimination for every task. |
| `run` | one agent turn per trial | A copy of the task folder as a fresh git repo, the agent CLI with the built prompt, then the hidden check. Ledgered once per (task, arm, rep, agent, model). |
| `report` | none | Pass and check rates per arm, paired difference with a bootstrap interval, the noise band, cost, and whether failed rule checks follow from a rule that was missing from the prompt. |

```sh
cd cli && cargo build --locked --features turnrun --bin scenariorun && cd ..
python3 src/handoffbench.py verify --tasks TASKS
python3 src/handoffbench.py build --tasks TASKS --arms ARMS.json --out BUILT
python3 src/handoffbench.py run --tasks TASKS --built BUILT --runs ~/work/rw1 --agent claude \
    --model sonnet --budget-usd 10 --trial-usd 0.75 --reps 2
python3 src/handoffbench.py report --runs ~/work/rw1
```

An arm names a `scenariorun` binary and an optional turn policy. Compare record code by building `scenariorun` at two
commits; compare an instruction by giving the same binary two policies:

```json
{"before-150": {"scenariorun": "/tmp/pre150/target/debug/scenariorun"},
 "main": {"scenariorun": "cli/target/debug/scenariorun"},
 "main-recall": {"scenariorun": "cli/target/debug/scenariorun",
                 "policy": {"instruction": "Before you change anything, write down every rule the owner has set ..."}}}
```

Effort and model are `run` options (`--effort`, `--model`), so a thinking-effort comparison is two `run`s into two
run folders over the same build. `--no-record-file` leaves `record.md` off disk, so the agent has only the text it is sent;
a run folder holds one record-file condition, and `run` refuses to mix them.

## Budget

`--budget-usd` is required. Before each trial the driver adds known cost and a whole `--trial-usd` for every trial
whose cost is unknown, and stops if the next trial's cap would not fit. Claude reports `total_cost_usd` and also gets
`--max-budget-usd` per trial. Codex and Gemini report tokens but no price, so each of their trials reserves its whole
cap. On a subscription the dollar figure is Claude Code's API-equivalent price, not a bill.

Expected size, from list prices: a prompt is about 15k tokens plus the CLI's own system prompt, and a trial is about
10 to 15 tool calls on a cached prefix. That is roughly $0.15 to $0.30 per trial on Sonnet 5.5 and twice that on
Opus 5.5. Five tasks, three arms and two repetitions is 30 trials, about $5 to $10 on Sonnet. The pilot below measured
77k to 84k tokens a trial, all at most about $0.26 on Sonnet 5.5.

## Tasks

`AGENTS.md` keeps task contents and hidden checks out of this repository, so the measured set is private. A task is a
folder:

| File | What it is |
| --- | --- |
| `task.json` | `id`, `split`, `workdir` (the folder name the agent sees), `filler` (file and test names for the pasted output), `session` (`length`, `seed`, and the `key` turns by number), `final` (the owner's last message), `probes` (exact owner phrases whose survival `build` checks), `check_probes` (which check tests which probe), `stale_fails` |
| `repo/` | The starting folder, with the stale spec in it |
| `check.py` | `python3 -I check.py WORKDIR` prints `{"checks": {name: bool}}` |
| `solution/`, `stale/` | Overlays on `repo/` for `verify` |

The first set (2026-12-12) has five dev tasks in Python, stdlib only, each a module of one to three functions: money
rounding, a CSV export format, a retry schedule, a settings merge, and event de-duplication. Sessions are 40 to 60
turns. Held-out tasks are still to be written.

## First result: what survives the record (offline, no model calls)

Pre-#150 record (`0f91e63`) against main (`cce7213`), forced fresh start after the session, 60,000-byte inline record.
A probe counts as surviving when the owner's exact phrase is in the text the fresh agent is sent. The build is
deterministic: two builds gave byte-identical prompts for all 15 task and arm pairs.

| Where the rule was set | Probes | Before #150 | Main |
| --- | --- | --- | --- |
| A turn both records hold inline | 8 | 8 | 8 |
| A turn main leaves out but keeps the owner's words of (before holds it inline) | 4 | 4 | 4 |
| A turn both leave out, among the 12 or so newest left out | 7 | 0 | 7 |
| A turn both leave out, older than that | 12 | 0 | 1 |
| All | 31 | 12 | 20 |

- **#150 does what it says.** A rule set in a left-out turn survives when that turn is among the newest left out.
- **It has a horizon.** Owner words get at most 12,000 bytes, 1,000 per turn, newest first. In a session of long
  pastes that is about 12 turns, so rules set earlier are lost in both arms. The one survivor past it was in the first
  100 characters of its turn, which the coverage index keeps.
- **It costs inline turns.** The reserved room means main leaves out 6 or 7 more turns than before. In this set no
  probe was lost to that, because the rules are owner words and those turns' owner words are kept.
- **Past the horizon, the agent has to read `record.md`.** The prompt says the whole record is on disk. Whether the
  agent opens it is what the live layer measures (`read_record` in the ledger), and is where a turn-policy instruction
  can help.

## Second result: a live pilot (2026-12-12)

25 one-turn trials on Sonnet 5.5, the five dev tasks, one repetition. The candidate turns were run as fresh
Claude Code subagents (general-purpose agent, no shared context) given the built prompt, not through `run`'s
`claude -p` command line, because the cloud container that ran them has no signed-in CLI. Grading, the ledger and
the record-read signal (file access time) were the same. Cost is an upper estimate: every token at $3.25 per
million. Trials used 77k to 84k tokens each, so about $0.26 each and $6.49 in all.

| Condition | Arm | Rule checks passed | Trials passing every check |
| --- | --- | --- | --- |
| `record.md` on disk | before #150 | 35/35 | 5/5 |
| `record.md` on disk | main | 35/35 | 4/5 |
| `record.md` on disk | main + recall instruction | 35/35 | 4/5 |
| No record file (`--no-record-file`) | before #150 | 14/35 | 1/5 |
| No record file (`--no-record-file`) | main | 17/35 | 2/5 |

"Rule checks" leave out the one check per task that only asks for tests; the two misses in the first block were that
check.

- **With the record file on disk, the bench is at ceiling.** Every agent opened `record.md` (15 of 15) and read the
  owner's rules from it, so all three arms got every rule. At this record size (a 60,000-byte prompt and a record
  about the same size) reading the whole file is cheap for the agent, and what the prompt itself carries does not
  matter. The recall instruction had nothing left to fix.
- **Without the file, the prompt is all the agent has, and the bench separates.** Main got 3 more rule checks than
  before #150 (paired mean difference 0.08 of a task's checks, from two of the five tasks) and one more full pass.
  That is the direction the offline survival count predicts (20 against 12 of 31), but with five pairs it is inside
  any reasonable noise band: a repetition is needed before calling it.
- **Where both arms lost the rule, agents did one of two things.** Most implemented the stale spec from the folder
  and said so. Two stopped and asked for the missing turns instead of guessing; the checks score that as a fail,
  which is right for the measurement but worth reporting separately.

So the hard condition for comparing records is `--no-record-file` (or a record too long to read whole), and the
turn-policy comparison needs a task where the agent has a reason not to read the whole file.

## Limits

- The live agent runs on the host with permissions bypassed in a copy of a synthetic folder. This is not the contained
  executor of [RRSI-CAMPAIGN.md](RRSI-CAMPAIGN.md); use it only with synthetic tasks, never with fixes from a public
  repository's history.
- The final turn is sent to the agent CLI directly, as Ringo would send it after `/compact`, but without Ringo's own
  launch flags or base prompt. It measures the record and the instruction, not the rest of the shell.
- The session's filler is generated. Real sessions mix code edits and diffs into the record, which this does not.
- Only the Claude command line has a test (with a stand-in CLI). The Codex and Gemini command lines follow their
  documented headless flags but have not been run yet.
- The record is built through Codex's adapter. Claude's record differs only in how steps are named.
- Five tasks is a small sample. A difference smaller than the noise band, or one task's worth, is inconclusive.
