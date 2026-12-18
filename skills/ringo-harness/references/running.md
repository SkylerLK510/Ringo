# Running review and design: material, backends, limits, outputs

Paths below such as `docs/reference/HARNESS.md` are in the Ringo checkout (`ringo_skill.py doctor` prints it).

## The material

The material is the text the harness supplies, and everything in it is sent to the chosen backend's provider.
Leave secrets out. Codex and custom commands may also read local files, whose contents can then reach the
provider too: an empty working folder is not filesystem isolation.

- **Review with `--repo` (preferred).** `--repo PATH --base SHA --head SHA`, plus `--pr-text FILE` with the change
  description. Ringo reads git objects at those commits, read-only and offline: uncommitted and untracked files
  are not included unless they are in the head commit (the skill helper snapshots them into one for you). After the
  diff it adds the changed files, the README, and the unchanged definitions, subclasses, callers and tests of the
  changed symbols as `=== path (unchanged, at head) ===` blocks, then a `=== context manifest ===` of what it added
  and what the budget left out.
  - `--context-budget` (default 400000 bytes): the change itself is never dropped, only unchanged context.
  - `--context-mode auto|full|windowed|structured|compact` (default `auto`, or the mode `RINGO_REVIEW_CONTEXT_MODE`
    names): `full` sends every changed file whole; `windowed` sends a file over 16000 bytes as line windows around
    its changes plus an outline; `auto` is `full` unless the change alone is over the budget. `structured` and
    `compact` are opt-in. To keep routine skill reviews lean, `ringo_skill.py review` automatically selects
    `windowed` when changed files at head exceed 48,000 bytes unless `--context-mode` or
    `RINGO_REVIEW_CONTEXT_MODE` chooses a mode.
  - `--description TEXT` (on `ringo_skill.py review`, `design`, and `research`) writes the brief straight into the
    private run folder so the outer agent avoids spending an extra tool turn creating a file first.
  - It never fetches: a partial clone missing objects is refused, so fetch them first.
- **Review with `--input`:** only when there is no repository. Give the change description, the unified diff
  (`=== change.diff ===`), the full text of every changed file after the change (`=== path (after the change)
  ===`) and the README. Give whole changed files, not only the hunks: half the real defects sit outside the diff.
- **Design:** the decision brief with its hard constraints and every number it has.

## Backends

`--backend` (and `--checker-backend`) take:

| Form | What it is |
| --- | --- |
| `codex-chatgpt` | The skill's default when Claude (or an unknown agent) wrote the change. Forces ChatGPT login, removes API-key and endpoint overrides, disables the shell, records reported token usage. Uses subscription allowance; dollar cost is unknown. |
| `codex-chatgpt@MODEL/EFFORT`, `@MODEL`, `@/EFFORT` | The same preset with a model and effort the owner asked for |
| `claude`, `claude@MODEL` | The skill's default when Codex wrote the change. The Claude CLI (the CLI's own default): caches the material across passes and reports cost |
| `codex` | Codex with its normal authentication |
| `ollama:MODEL` | A local model |
| `claude:<command>` | Another Claude-style command |
| `codex:<command>` | Your own Codex command line; it must pass `--json`, and gets web search only if it passes `--search` |
| any other command | Reads the material on stdin, prints the reply |

Every Codex backend runs with a private `CODEX_HOME` and `HOME`, so the owner's global Codex instructions and
skills do not load in the child. Use a backend other than `codex-chatgpt` only within the owner's authentication
and spending preferences.

## Other flags

- `--findings-json FILE` (review): also write the findings as ReviewBench agent-contract JSON, anchors checked at
  head with `--repo`. `adapters/reviewbench/` has the benchmark image.
- `--checker-backend SPEC`: runs the plan's verdicts pass and its repair on another backend, so a different model
  or provider checks the findings. The plan must have a verdicts pass; the default plans do not, so the flag is
  refused with them. Plan files cannot name backends.
- `--pipeline PLAN.json`: another plan, of the same kind as the task. The default is one strong call. Multi-pass
  plans are for experiments; use one only if an evaluation showed it pays ([evaluation.md](evaluation.md)).
- `--trace DIR`: a new or empty folder outside the repository, created 0700.
- `--max-tokens N`: stop new calls at this recorded token total; unknown usage blocks admission. A budget stop
  never kills a running call and is an incomplete outcome.
- `--max-cost USD`: stop new calls once spent. Calls then run one at a time and `--unpriced-call-usd USD` is
  required for every backend, including attempts that time out without reporting cost. Choose a conservative
  fallback; the final call may exceed the remainder.

## Calls

Calls are set by the plan, not by a cap: one per pass (one per batch of findings for a batched checker, whose
readers may list at most 50 findings each), a failed or wrong-shaped call tried once more, and at most one checker
repair. The default review and design plans make one call, at most two, plus at most one soft-limit probe per
attempt and one retry of a call the person stopped. `--max-calls` was removed.

## Time limits

`--timeout` (review/design, default 900; the skill passes 180) and `timeout_s` (work, default 120) are soft: a
call past it is not killed. Ringo checks it for free, sends one tiny probe call to the same backend (none under a
cost cap or a token cap), writes
`incidents/<step>.<attempt>.json` in the trace and prints one line, recommending a stop only when the evidence
suggests a stall: the backend still answers and comparable calls in the run finished in a third of the time, or
the output shows reconnects. Writing `stop` to the printed decision file stops the call and retries it once;
nothing decides for you. Every call is stopped at twice its soft limit, never under 900 seconds (and, in `work`, at
the run deadline), and is not retried after that. An agent running Ringo in the foreground sees that line only afterwards, so the limiter decides.
Report incidents and probe calls with the call count.

## Outputs and exit codes

- The review or proposal is written to `--out`, assembled verbatim from the model's reply. With
  `--findings-json`, a review with no numbered finding and no "No defects found" line leaves the findings file
  empty and says so on stderr.
- The last stderr line is `harness: ` followed by the JSON summary (with `--summary-format json`, or whenever
  stderr is not a terminal). The trace also holds `summary.json`, `state.json` and `task-report.json` (the
  whole-task report: measurement only, never sent to a model).
- Exit 0 is finished; exit 2 is failure. A late output-write failure prints the completed result and usage as
  recovery output.
- `ringo.py wait DIR` exits 0 when done, 1 when a `work` run finished without a ready result, 2 when the run
  failed or its process is gone, 3 while still running. With `--detach`, exit 0 from the launch command only means
  *started*; the run's outcome is `wait`'s exit code. `refused` in the JSON line means the helper stopped before
  any model call.

## Native binary, without the helper, and install

- **Runtime:** `ringo_skill.py` prefers the native `ringo` binary (on `PATH` or `~/.cargo/bin/ringo`, with
  `RINGO_HOME` pinned to the resolved checkout) and falls back to `python3 ringo.py`. Set
  `RINGO_SKILL_RUNTIME=python` to force `ringo.py`. `doctor` reports which runtime is active.
- **Without the helper:** the checkout is `RINGO_HOME`, else two folders above this skill's real (symlink-resolved)
  path. Equivalent review:

  ```bash
  python3 "$RINGO/ringo.py" review --repo REPO --base BASE_SHA --head HEAD_SHA --pr-text CHANGE.txt \
    --backend codex-chatgpt --timeout 180 --trace NEW_PRIVATE_DIR --out REVIEW.md --summary-format json
  ```

  `--repo` reads git objects only: commit the change first, or uncommitted edits are not reviewed.
- **Install & doctor:**
  - `python3 SKILL_DIR/scripts/ringo_skill.py install` links this folder into `~/.claude/skills` (Claude Code),
    `~/.agents/skills` (Codex, Antigravity app and CLI, other Agent Skills tools), and `~/.gemini/config/skills`
    and `~/.cursor/skills` when present. Real folders are reported, never replaced.
  - `python3 SKILL_DIR/scripts/ringo_skill.py doctor` checks Python, git, runtime, checkout, backends, and links.
