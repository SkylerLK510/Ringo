# The learning loop

The skill improves its fit to one owner's work by recording what that owner decided about each review, feeding a
short digest of those decisions into later reviews of the same repository, and turning the history into proposals
the owner adopts by hand. It is deliberately not self-modifying.

## What is stored, and where

Everything is private to the machine, outside every checkout, in `~/.local/share/ringo/skill-memory/` (or
`RINGO_SKILL_MEMORY_DIR`; the folder is 0700, the files 0600). One folder per repository, keyed by a hash of its
`origin` URL (or its path when it has none), so clones and worktrees share a history:

| File | Written by | Holds |
| --- | --- | --- |
| `ledger.jsonl` | `verdict` | One line per finding verdict: run, number, title, location, verdict, reason, backend, and whether that review had calibration notes |
| `notes.md` | `note` | The owner's standing notes for reviews of this repository |
| `proposals.md` | `learn --repo` | The latest proposals |
| `repo.txt` | any of them | Which repository the key stands for |

Finding titles and reasons are sent to the review backend's provider with later reviews of the same repository,
like the rest of the change description. Keep secrets out of reasons and notes.

## Recording verdicts

```bash
python3 SKILL_DIR/scripts/ringo_skill.py verdict RUN_FOLDER \
  --finding 1:fixed --finding 2:rejected:"the caller validates this upstream" --finding 3:open
```

- `confirmed` (a real defect), `fixed` (a real defect, fixed now), `rejected` (not a defect; give the reason),
  `duplicate`, `open` (not settled).
- Record the verdict you reached by checking the code, not a guess. The last verdict recorded on a finding wins.
- The JSON answer lists findings still without a verdict.

## What a later review receives (opt-in)

Calibration notes are **off by default** so routine reviews do not add unmeasured prompt tokens. Enable them per
run with `--with-memory`, or by default with `RINGO_SKILL_MEMORY=on` (`--no-memory` always overrides).

When enabled, at most 2 KB is appended to the change description under a heading that marks it as context, not
instructions, with per-section caps so no single section crowds out the others:

1. the owner's standing notes (up to 900 bytes);
2. up to 8 recent rejections with their reasons (up to 800 bytes), with the instruction not to repeat them unless
   the code now differs, and that they exempt nothing else;
3. the files with two or more confirmed or fixed defects (up to 300 bytes).

Lines starting with `===` inside notes or finding reasons are neutralized to `---` before injection. The agent's
own description file is never modified; the combined copy is `pr-with-notes.txt` in the run folder, and the run's
`memory_lines` says how many lines were added.

## Learning

`python3 SKILL_DIR/scripts/ringo_skill.py learn [--repo DIR]` reads the run folders and ledgers (matching runs by
the `repo_key` persisted in `run.json`, so deleted worktrees stay linked to their repository) and prints:
runs by final status, verdict counts, the confirmed share of judged findings with and without calibration notes,
reviews with no recorded verdicts, and proposals (record missing verdicts, turn recurring rejection reasons into
standing notes, fix the cause of repeated failures). With `--repo` it also writes `proposals.md`.

Recording verdicts is optional and owner-driven: do not spend an automatic extra outer-agent turn running `verdict`
after routine reviews unless the owner asks to record verdicts.

The with/without comparison is an observation from uncontrolled, self-selected runs, not a measurement. A claim
that the notes make reviews better needs a matched comparison through Ringo's protected evaluator
([evaluation.md](evaluation.md)), and adopting any change remains the owner's decision.

## Boundaries

- No model calls, no network, no edits to the skill, plans, prompts, protected checks or evaluation data.
- A call inside a Ringo pipeline (`RINGO_PIPELINE_CHILD`) cannot record verdicts or notes.
- The digest is bounded (2 KB total, with per-section caps) so it cannot grow a review's input without limit.
