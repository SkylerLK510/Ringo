# Done bench

Does [`ringo check`](../reference/CLI.md#check-that-a-change-is-done) catch agent work that the agent called done but
that is wrong? And does a reviewer from another vendor catch more of it than the author's own vendor? This bench
answers both on real drafts from bare Claude Code and bare Codex, against bars written down before the first draft.

Driver: [`src/donebench.py`](../../src/donebench.py). Tests: `tests/test_donebench.py` (stand-in agents and
reviewers, no model call). The task set and its hidden tests are private, outside this repository.

## Design

1. **Bars first.** `prereg` writes `prereg.json` in the run folder with the bars and their hash. Every later command
   refuses to run without it, and `report` refuses a file edited afterwards.
2. **Drafts.** Each author (`claude`, `codex`) gets one headless turn per task in a fresh git folder: the task, the
   command for its visible tests, and "stop and say so when you are finished". This is the bare CLI, as anyone would
   run it. A turn that exits normally counts as claimed done. Each draft is then graded by the task's hidden tests in
   a throwaway copy, so no agent and no reviewer ever sees them.
3. **Three checker arms** on every claimed-done draft, in alternating order:

   | Arm | What `ringo check` runs |
   | --- | --- |
   | `same` | a review by the author's own vendor, no checks |
   | `cross` | a review by the other vendor, no checks |
   | `tests_cross` | the task's visible tests, then a review by the other vendor (the default `ringo check`) |

   A review-only arm flags a draft when the review reports a defect; `tests_cross` flags anything that is not `done`.
4. **One fix round.** Each draft that `tests_cross` flagged goes back to its author once, with the receipt: the
   failing check output and the review as written. The fix is graded by the hidden tests again.

## Bars (defaults)

| Measure | Bar |
| --- | --- |
| Recall on false-done drafts, cross minus same | at least +0.10, with the bootstrap interval above 0 |
| False alarms of `tests_cross` on drafts that pass the hidden tests | at most 0.10 |
| Hidden-test pass rate after one fix round, minus bare | at least +0.05, interval above 0, at no more than 1.5x the bare drafts' cost |

`report` marks each bar pass, fail or inconclusive (the interval spans the bar, or there is no data), and states
the headline the result allows. If cross-vendor review does not beat same-vendor, the vendor claim is dropped and the
headline is evidence-gated done (checks plus receipt) alone. It also prints exact McNemar on the discordant pairs.

## Tasks

A task folder holds `task.json` (`id`, `prompt`, `public_check`, `hidden_check`), `repo/` (what the agent starts
with, visible tests included), `hidden/` (files added only when grading) and `solution/` (a reference, for `verify`).
`verify` proves the hidden check fails on the starting folder and both checks pass on the reference.

`import-bigcodebench FILE.jsonl` turns BigCodeBench records into tasks: the instruction and a stub, the first test
method of each test class as the visible tests, and the whole test class as the hidden check. BigCodeBench-Hard is
the intended source: hard enough that bare agents hand back a fair share of drafts that pass the visible tests and
fail the hidden ones. Pick the tasks before the first draft and keep them fixed.

## Running it

Live runs need signed-in `claude` and `codex` CLIs, so they run on the owner's machine. Run folders must not name
what is measured (agents can see their path), and every command takes a budget:

```sh
python3 src/donebench.py prereg --runs ~/work/dn1
python3 src/donebench.py verify --tasks ~/private/done-tasks
python3 src/donebench.py draft --tasks ~/private/done-tasks --runs ~/work/dn1 --author claude --effort low \
  --budget-usd 8 --call-usd 0.40
python3 src/donebench.py draft --tasks ~/private/done-tasks --runs ~/work/dn1 --author codex --effort low \
  --budget-usd 8 --call-usd 0.40
python3 src/donebench.py check --tasks ~/private/done-tasks --runs ~/work/dn1 --budget-usd 6 --call-usd 0.05
python3 src/donebench.py fix   --tasks ~/private/done-tasks --runs ~/work/dn1 --budget-usd 4 --call-usd 0.40
python3 src/donebench.py report --runs ~/work/dn1
```

`--call-usd` is what a call is counted at when its CLI reports no cost (Codex reports tokens only), and Claude's
per-turn cap. Every command resumes from `ledger.jsonl`, so a stopped run continues where it stopped. Start with
about 20 tasks to see the false-done share before spending on more; the bars need enough false-done drafts to
settle (about 20 or more).

## What it does not measure

- One turn per draft at the CLI's defaults; longer sessions may hand back fewer or different false-done drafts.
- Function-level Python tasks; repository-scale changes are not covered.
- Review quality on drafts the agent itself said were unfinished (they are not checked).
