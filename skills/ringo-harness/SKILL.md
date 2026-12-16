---
name: ringo-harness
description: "Run Ringo, the owner's bounded review and design harness, on substantive work: one independent model review of a finished code change before you call it done (committed or not), a proposal for an architecture decision, a checked revision of declared text files, or a cited research report. Use when finishing a non-trivial code change, when asked to review a diff, branch or PR, or when a design decision needs weighing. Skip for questions, trivial edits, and inside a Ringo pipeline call (RINGO_PIPELINE_CHILD set)."
---

# Ringo harness

Ringo is a CLI that runs a task as a plan of isolated, single-turn model calls, assembled in code, with a trace of
every call's token usage. You run it; you never paste its prompts yourself. Reading this file is not a run.

`SKILL_DIR` below is the folder holding this file. Its helper does the error-prone parts for you: it finds the
Ringo checkout, makes a private run folder outside every checkout, snapshots uncommitted work, picks the default
backend and prints one JSON line with everything you must report.

```bash
python3 SKILL_DIR/scripts/ringo_skill.py doctor        # once per session if anything looks wrong
```

## When to run it

| Situation | Run | Model calls by the plan |
| --- | --- | --- |
| You finished a non-trivial code change, or were asked to review a diff, branch or PR | `review` | 1, at most 2 |
| A substantial architecture or design decision with real constraints | `design` | 1, at most 2 |
| Generate or revise a declared set of text files against executable checks | `work` ([work.md](references/work.md)) | at most `max_rounds + 2` |
| A question that needs cited, verified web sources | `research` ([research.md](references/research.md)) | at most 2 |
| A question, a trivial edit, a typo, a rename | nothing | 0 |

A call past its soft time limit can add one tiny probe call, and a stopped call is retried once; both are
counted and reported ([running.md](references/running.md)).

Hard stops, before anything else:

- **`RINGO_PIPELINE_CHILD` is set:** you are a call inside a Ringo pipeline. Never start Ringo; do the task.
- **Only `RINGO_CHILD` is set:** you are an agent inside the Ringo shell. `review`, `design` and `wait` only.
- One bounded run per task. Being selected is not a reason to start improvement campaigns, extra rounds or a
  second review. Never prepopulate review, grade or evidence files, and never describe offline fixtures or a fake
  backend as a model's assessment.

## Review a code change (the routine path)

1. Implement the change and run the project's own checks first. Ringo reviews; it does not replace tests.
2. Write a short change description to a file outside the repository: what the change is for, what it must not
   break, what you are unsure about. The helper generates a thin one from commit subjects if you skip this, but a
   real description finds more.
3. Run, from the repository (or pass `--repo DIR`):

   ```bash
   python3 SKILL_DIR/scripts/ringo_skill.py review --pr-text /PRIVATE/change.txt
   ```

   - The change runs from the merge-base with the default branch (`origin/HEAD`, `origin/main`, `main`, ...) to
     your working tree. Uncommitted edits and new untracked files are included through a snapshot commit object;
     your branch, index and files are not touched. Override with `--base REF` and `--head REF`.
   - The backend is `codex-chatgpt` with a 180 s soft timeout unless you pass `--backend` or the owner set
     `RINGO_BACKEND`. Pass any other `ringo.py review` flag after `--`, for example `-- --context-mode windowed`.
4. Read the review file named in the printed `result`. Give the owner the review as written: it is assembled
   verbatim from the model's findings. **Verify every finding against the code** before acting, and keep your
   verification separate from the review text:
   fix confirmed defects, and say why you rejected the rest. Settle each open question yourself (you can read what
   the review call could not): promote a confirmed one to a finding and say it was promoted, drop a refuted one
   and say why, and report the rest as still open, separate from the findings.
5. Record your verdict on every finding, so later reviews of this repository are calibrated to it (see
   [Learning loop](#learning-loop)):

   ```bash
   python3 SKILL_DIR/scripts/ringo_skill.py verdict RUN_FOLDER --finding 1:fixed --finding 2:rejected:"why not"
   ```

6. Do not run a second review after the fixes unless the owner asks. Report (below).

The material is sent to the backend's provider: leave secrets out of the description. Details on how Ringo
builds the material, the context budget and the other flags: [running.md](references/running.md).

## Design

Write the decision brief to a private file: the decision, hard constraints, and every number you have (today's
load, the load that is coming, limits, deadlines). Then:

```bash
python3 SKILL_DIR/scripts/ringo_skill.py design --brief /PRIVATE/brief.md
```

Hand the proposal over as written, with your own assessment kept separate.

## Long runs: wait, do not poll

Every model turn you spend checking a run re-sends your whole conversation. Run in the foreground when your tool's
time limit covers the run. Otherwise add `--detach`, then block on one call:

```bash
python3 SKILL_DIR/scripts/ringo_skill.py wait RUN_FOLDER     # exit 3: still running, call it again
```

Never sleep-and-poll, tail traces or reread logs to watch progress. When it finishes, read the result file once
and cite trace paths instead of pasting logs.

## Report

From the helper's JSON line, always give the owner:

- the `command` that ran, the `backend` (and `checker_backend` if any) and the plan (default unless you passed
  `--pipeline`);
- the `result` path and the `trace` folder (private: it holds the material);
- `calls`, and tokens by kind: uncached input, cache read, cache write, output and total. If `tokens.partial` is
  true or `untokened_calls > 0`, say the total is partial: unknown is not zero. Report `incidents` and probe calls
  with the call count;
- for a review: the verified findings, rejected findings with reasons, and open questions as above.

Tokens are the efficiency measure. Do not estimate or lead with dollars unless the owner asks or set a monetary
budget; the owner has set no monetary cap. Never claim savings without a matched comparison. Accounting rules and
whole-task comparisons: [accounting.md](references/accounting.md).

If login, quota, budget or permissions stop a run, say so plainly with the `log_tail`; do not switch to a backend
outside the owner's authentication and spending preferences, and do not substitute your own review for Ringo's.

## Learning loop

The skill learns this owner's code and standards from evidence, without changing itself:

- **Record** a verdict on each finding after you verify it: `confirmed`, `fixed`, `rejected` (the reason is
  required), `duplicate` or `open`. When the owner states a standing rule for a repository ("we allow X here",
  "always check Y"), save it with `ringo_skill.py note "..."`.
- **Calibrate:** every later `review` of the same repository (any clone or worktree with the same origin) receives
  a digest, capped at 2 KB, of the owner's notes, recent rejections with their reasons, and files with repeated
  confirmed defects. It is labelled as context, never as an exemption. `--no-memory` or `RINGO_SKILL_MEMORY=off`
  leaves it out.
- **Learn:** `ringo_skill.py learn [--repo DIR]` reports verdict counts, confirmed share with and without notes,
  failed runs and unjudged reviews, and writes proposals for the owner. No model call.

Proposals are adopted by the owner by hand. Never edit this skill, a plan, a prompt or a protected check on your
own because of them, and never call an observation an improvement: only the protected evaluator shows that.
Details: [learning.md](references/learning.md).

## Rules that always hold

- Exit codes: `review`, `design`, `research` and `work` in the foreground exit 0 when finished and 2 on failure
  (`work` follows `ringo.py work`). With `--detach`, exit 0 only means *started*: the outcome is `wait`'s exit code,
  0 done or ready, 1 a work run that finished without a ready result, 2 failed or gone, 3 still running (call
  `wait` again). `refused` in the JSON line means the helper stopped before any model call.
- Calls are set by the plan, not by a cap. The default plans make one call, and a failed or wrong-shaped reply is
  tried once more. There is no `--max-calls`. Honor any limit the owner gives (`-- --max-tokens N`, `--max-cost`).
- A child call never starts Ringo again: Codex children get a private `CODEX_HOME` and `HOME`, so global
  instructions and this skill do not load there, and a turn that uses an undeclared tool is rejected. A rejected
  or timed-out turn names its reason; its raw events are in `TRACE/steps/*.raw.txt`.
- Run folders live outside every checkout (default `~/.local/share/ringo/skill-runs`, or `RINGO_RUNS`).
- Use the checkout's `ringo.py` (the helper does), so an activated local release is selected and the run records
  its release identity. Activating a release, accepting uncertain latency, and adopting any evaluated change are
  the owner's decisions, never yours: [evaluation.md](references/evaluation.md).
- Name a Design Council bridge only when the owner asks for a Council decision: it measured at 7x the tokens of
  checks alone with no significant quality gain on code ([work.md](references/work.md)).

## Without the helper

The helper is a convenience, not a requirement. The checkout is `RINGO_HOME`, else two folders above this skill's
real (symlink-resolved) path. The equivalent review is:

```bash
python3 "$RINGO/ringo.py" review --repo REPO --base BASE_SHA --head HEAD_SHA --pr-text CHANGE.txt \
  --backend codex-chatgpt --timeout 180 --trace NEW_PRIVATE_DIR --out REVIEW.md --summary-format json
```

`--repo` reads git objects only: commit the change first, or the uncommitted part is not reviewed. The last stderr
line is `harness: ` followed by the JSON summary. Wait with `python3 "$RINGO/ringo.py" wait TRACE_DIR --timeout 540`.

## Install

`python3 SKILL_DIR/scripts/ringo_skill.py install` links this folder into `~/.claude/skills` (Claude Code),
`~/.agents/skills` (Codex, Antigravity app and CLI, other Agent Skills tools), and `~/.gemini/config/skills` and
`~/.cursor/skills` when those tools are present. A real folder already at one of those paths is reported, never
replaced. Start a new agent session afterwards.
