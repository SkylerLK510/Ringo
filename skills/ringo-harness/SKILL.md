---
name: ringo-harness
description: "Offload token-heavy, multi-turn work to Ringo's bounded single-turn harness: one independent code review of a finished non-trivial change (instead of multi-turn self-review), cited web research (keeping raw web pages out of your context), check-driven file revision loops, or an architecture proposal. Skip for questions, small edits, and whenever RINGO_PIPELINE_CHILD is set."
---

# Ringo harness

Ringo runs a task as isolated, single-turn model calls assembled in code, preferring the native `ringo` binary when installed. Use it to **offload context-bloating loops** out of your session—never paste Ringo prompts yourself, and keep outer-agent turns to a minimum. `SKILL_DIR` is the folder holding this file.

## Hard stops

- **`RINGO_PIPELINE_CHILD` is set:** never start Ringo; do the task directly.
- **Only `RINGO_CHILD` is set:** `review`, `design`, and `wait` only.
- One bounded run per task. Never prepopulate review, grade, or evidence files, and never substitute your own review or a fake backend for Ringo's.

## When to offload

| Situation | Command | Why it saves outer-session tokens |
| --- | --- | --- |
| Finished non-trivial code change, or asked to review a diff/branch/PR | `review` | Replaces multi-turn self-review with 1 isolated call (at most 2); auto-windows changed files >48 KB |
| Question needing cited, verified web sources | `research` ([research.md](references/research.md)) | Keeps bulky web search results out of your conversation (at most 2 calls) |
| Generate/revise declared text files against executable checks | `work` ([work.md](references/work.md)) | Keeps failing test/check loops out of your context (at most `max_rounds + 2`) |
| Architecture/design decision with hard constraints | `design` | 1 isolated proposal call (at most 2) |
| Questions, typos, small edits, renames | nothing | 0 calls |

## Routine review (minimum turns)

1. Finish the change and run the project's tests first.
2. Run in one command using `--description` (skip writing a separate file):

   ```bash
   python3 SKILL_DIR/scripts/ringo_skill.py review --description "What changed, what must not break, open risks"
   ```

   Includes committed branch work (from merge-base with default branch) plus uncommitted/untracked files via a non-destructive snapshot commit. Defaults to `codex-chatgpt` (180 s soft timeout) and `windowed` context above 48 KB of changed files. Pass `--base`/`--head`, `--context-mode`, or extra `ringo` flags after `--`.
3. Read the `result` file once. Hand the review over as written, then verify every finding against the code separately: fix confirmed defects, explain rejected ones, and settle open questions (promoting confirmed ones, dropping refuted ones, reporting the rest as open).
4. Do not run a second review after fixes unless asked. Do not run `verdict` automatically (it adds an extra outer turn); use the opt-in learning loop only when the owner asks ([learning.md](references/learning.md)).

## Design

```bash
python3 SKILL_DIR/scripts/ringo_skill.py design --description "Decision, hard constraints, and numbers"
```

Hand the proposal over as written, keeping your own assessment separate.

## Waiting without polling

Every turn spent checking a run re-sends your whole conversation. Run in the foreground when your tool timeout covers it; otherwise pass `--detach` and block in one call:

```bash
python3 SKILL_DIR/scripts/ringo_skill.py wait RUN_FOLDER     # exit 3: still running, call wait again
```

## Report

From the helper's JSON line, report: `command`, `runtime`, `backend` (and `checker_backend` if any), `context_mode` (for reviews), `result` and `trace` paths, `calls` (with `incidents`/probes), and `tokens` (uncached input, cache read, cache write, output, total—mark partial if `tokens.partial` or `untokened_calls > 0`). Lead with tokens, not dollars, and never claim savings without a matched comparison ([accounting.md](references/accounting.md)). If auth, quota, or permissions stop a run, report the `log_tail` plainly.

## References

- Flags, context modes, backends, exit codes, running without the helper, and install: [running.md](references/running.md)
- Check-driven `work` runs and opt-in Design Council (7x tokens; only when asked): [work.md](references/work.md)
- Web-verified `research` runs: [research.md](references/research.md)
- Token accounting rules: [accounting.md](references/accounting.md)
- Opt-in verdict/note learning loop (`verdict`, `note`, `learn`): [learning.md](references/learning.md)
- Protected evaluation, campaigns, and releases (owner-requested only): [evaluation.md](references/evaluation.md)
