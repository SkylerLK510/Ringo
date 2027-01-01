# Context compaction: current behavior and historical research

## Experimental picked record

Set `RINGO_SELECT_RECORD=1` to have a record that does not hold everything picked by what it is worth to the next agent
instead of cut by age. The selection budget includes the extra explanation of omissions and line numbers.
The shell keeps a separate command history only when this option is on. With it off, the original step summaries
and record renderer are unchanged.

- The newest turn, the first request, the owner's rules and every short message of theirs go in first. The rest is
  picked by worth per byte with fixed weights, no model call, and the same result every time.
- `[…]` marks each cut and `[lines a-b]` names a turn's lines in the whole record, which then also lists the commands.
- A conversation that fits keeps its original structure. A record that cannot be picked falls back to the one cut by age.
  With selection enabled, command steps are filtered for likely credentials in both the inline and saved records.
  The filter is heuristic. Keep records private.

On recorded sessions it held 53% of the details agents went back to in the next turn against 36%, in the same bytes,
and 12 points fewer of the ordinary words. See [Picking what a fresh agent is told](../research/SELECTED-RECORD.md) for
the method, sources and limits. It has not been compared in live use.

## Experimental command output for a fresh start

Ringo's record names the commands of a conversation and leaves out what they printed, which the conversation it replaces
held. Set `RINGO_RECORD_OUTPUTS=1` before starting Ringo to have a fresh start of Claude or Codex write that output to
`outputs.md` in the new turn's job folder and add one paragraph after the record that says where it is. With the option
off, no log is read, no file is written and the text sent is the same as before. No model call is added.

- The file is made from the raw logs of that agent's own turns in this conversation: Claude's `Bash` and `PowerShell`
  calls and Codex's shell commands. Other agents' output, subagents' output, file reads, connectors, web results and
  commands run with Ringo's own tool are not in it. Turns before a restart, `/fork` or `/clear` are not in it either.
- Only that file is opened to the turn and to the turns that go on from it, not the raw logs or the job folder. On Unix
  only you can read it. It stays with the session, as the logs it comes from do. After a restart or in a fork it is no
  longer opened.
- Lines that may hold a credential are left out. So is all output of a command that shows the environment, prints a
  variable whose name says it is a secret, names an `.env` file or a known secrets file, or is known to print a
  credential (`gh auth token`). This filter is heuristic: it can miss a secret, for one a script prints without a name,
  and it hides some harmless output. Keep the file private.
- A Codex command whose log does not say which conversation ran it is left out, as it may be a subagent's.
- At most 32 MiB of logs are read, newest turn first. The file keeps at most 32,000 bytes of one output (its start and
  end) and about 2 MB in all, and says so when something is missing.
- The output is what a command printed then. It can be out of date, and the agent is not told to trust it over the files.
- When nothing was printed, the file cannot be written, or the agent runs in a container or over SSH, the turn starts as
  it does without the option.

Compared once in live use through Ringo, with Claude Code on eight made-up tasks, twice each, one follow-up turn: all
runs passed with the option and without it. A turn cost 41% less with it than a fresh start without it (90% interval 30
to 51), and 35% less than going on in the same conversation (21 to 46). Without the option the agent often found the old
output by itself, by asking to search Ringo's session folder; with it, it asked less than half as often. These are the
tasks the option was made with, so expect less elsewhere. For Codex too few runs finished to say.

## Experimental repeated lines in Adaptive handoffs

Set `RINGO_COMPACT_REPEATS=1` when starting a build containing this experiment to try it
with Claude or Codex in Adaptive mode. Leave it unset for the original renderer.
No default, provider setting or model call is added. Use fresh, separate sessions
for comparisons. Unsetting the variable does not rewrite a previously saved record.

When an older owner turn is omitted and its excerpt would be clipped, Ringo can
show an identical run of adjacent nonblank lines once with a bracketed total.
The total includes the displayed line. The count is Ringo metadata. Read the
original record before using an excerpt as literal input. The original request
remains in the full record for that handoff.

Ringo only substitutes the counted version if the entire message fits in the
excerpt, including later instructions, and the labeled result is shorter in
bytes. It skips messages over 64 KiB and ones containing its count marker.
It reserves the ordinary excerpt size when selecting other turns, files and
diffs. This keeps a smaller excerpt from automatically funding a larger reply
in that record. Content that cannot be folded still uses the original clipping
rules. A correction near the end of unique text may still require recovery.

Run `cargo test --offline --locked --manifest-path cli/Cargo.toml --lib conversation_record::`
for the fixed-budget controls. Compare actual handoff decisions separately.
Record size can influence when Adaptive changes threads, how much earlier history
fits on restart, and how much context a later turn needs to retrieve.

## Current implementation, 2026-12-01

The shell now distinguishes a root-provider in-place compaction from a fresh-thread handoff. Claude and Codex
compaction events invalidate acknowledged task baselines on that same native conversation; required owner state is
resent in full, then later changes use deltas again. The saved conversation preserves this obligation across normal restart and invalidation failures. Owner rejections and retractions remain negative evidence. Prompt bytes are accounted for
before dispatch, with optional fail-closed host admission. See [SHELL.md](../reference/SHELL.md#context-continuity-and-prompt-admission)
and [SHARED-TASK-TOOLS.md](../reference/SHARED-TASK-TOOLS.md) for behavior, bounds and recovery.

Repository review adds explicit experimental `structured` mode, retaining enclosing Python units while reporting
fallbacks and clipping; `auto` does not choose it. Review batching helpers keep each diff with its complete file,
share related fixed evidence only within the cap, and report withheld copies. These are deterministic contracts,
not measured improvements. No new summarizer call, default adaptive policy, protected evaluator change or release
activation accompanies this implementation.

`python3 src/continuity.py --report /outside/checkout/continuity.json` runs the focused Python and Rust contracts,
including restart/failure, owner correction, Unicode/required overflow, scoped recovery and structural/batch parity.
It writes per-contract JSON, fails missing Rust tests even after exit 0, and uses Cargo `--offline --locked`; populate
the dependency cache beforehand. It makes no model calls, installs nothing, and refuses report paths inside the
checkout. Unset `RINGO_CHILD` and `RINGO_PIPELINE_CHILD` when running it. These development tests do not establish
review recall or efficiency; that requires the existing protected evaluation and a human adoption decision.

## Handoff record: research basis, 2026-12-11

### What changed

- When a fresh or resumed handoff's inline record leaves turns out, it keeps excerpts of the owner's words.
  Each excerpt is limited to 1,000 characters and the available space in the reserved budget of
  min(limit/5, 12,000) bytes. The record selects excerpts newest first and shows them oldest first after the
  omission notice. Before, only the first request was pinned in full. The left-out turns kept
  100 characters of intent in the coverage index, and that index dropped the newest left-out turns first.
- The files-read line is now built before the diff, so a large diff can no longer push it out. The diff gets what is
  left.

Both are deterministic changes with no model call. Their effect on task outcomes is not measured in Ringo. The
benchmark protocol below is how to measure it.

### Evidence

Each figure is the source's own. None was reproduced here.

| Source | Finding | Caveat |
|---|---|---|
| Kirste and Kropiunig, "What Compression Preserves: Instruction Survival in Long-Horizon LLM Agents" ([NeurIPS 2026](https://neurips.cc/virtual/2026/176246)) | Requirements whose only cue is an early user message fall from 82% and 87% without compaction to 22% and 32% with it (tau-bench retail and AppWorld, 1,175 trajectories). Compaction lowers task success by 24.7 to 33.6 points. One mid-trajectory restatement raises tau-bench adherence by 5.6 points (95% CI +0.9 to +10.1). Further restatements add nothing. | Not coding tasks. |
| OpenAI Codex CLI ([compact.rs](https://github.com/openai/codex/blob/main/codex-rs/core/src/compact.rs)) | When it compacts, it keeps earlier user messages newest first up to `COMPACT_USER_MESSAGE_MAX_TOKENS = 20_000`. It replaces assistant and tool output with the summary. | Source code, not a measured result. |
| CliffCompaction ([arXiv 2609.26779](https://arxiv.org/abs/2609.26779)) | It only truncates or drops, never rephrases, and never compacts a compaction. It keeps the system prompt and the first user message in full, plus the last K turns. It drops tool results over 500 characters and cuts agent thoughts to 300. Terminal-Bench 2.0 with Kimi K2.6: 61.42% at a 16K budget against 59.16% with full context. SWE-bench Verified: 71.87% at 16K against 73.87% with full context, so it costs about 2 points there. | Single preprint. |
| JetBrains, "The Complexity Trap" ([arXiv 2508.21433](https://arxiv.org/abs/2508.21433)) | Masking old observations (window M=10) matched LLM summaries on solve rate, and both about halved cost against the raw agent. Qwen3-Coder 480B: masking 54.8% at $0.61, summary 53.8% at $0.64, raw 53.4% at $1.29. Summaries led to longer trajectories. | Not everywhere. Gemini 2.5 Flash thinking: masking 36.4%, raw 40.4%. |
| Factory.ai, "Evaluating context compression" ([post](https://factory.ai/news/evaluating-compression)) | The "artifact trail" (which files were read or changed) is the weakest dimension for every method tested, at 2.19 to 2.45 out of 5. | Vendor benchmark scored by an LLM judge. |
| Anthropic, "Effective context engineering for AI agents" ([post](https://www.anthropic.com/engineering/effective-context-engineering-for-ai-agents)) | Calls tool-result clearing "one of the safest lightest touch forms of compaction". Recommends keeping lightweight identifiers such as file paths. | Guidance, not a measurement. |
| Manus, "Context Engineering for AI Agents" ([post](https://manus.im/blog/Context-Engineering-for-AI-Agents-Lessons-from-Building-Manus)) | Leave wrong turns in the context so the model avoids repeating them. Keep compression restorable: drop content only when its path or URL stays. | Practitioner report, no numbers. |

The first row is why the owner's words matter. The CliffCompaction and Codex rows show the same choice from two
directions: keep the user's text, drop the rest. The Factory row is why the files-read line now comes before the diff.

### Where Ringo already matches

- Steps are kept as heads only, with the full text in the job's events file. This is observation masking, or
  tool-result clearing.
- Distinct failed steps are kept (Manus).
- There is no model call, and a summary is never summarized again. CliffCompaction reports the same rule.
- The first owner request is pinned (CliffCompaction, and OpenHands `keep_first`).
- The whole record is on disk, and the handoff carries a path to it. This is restorable compression.

### Not adopted

- An LLM summarizer. It breaks the volume rule in the historical section below.
- A second restatement of constraints at the tail. One restatement is the measured gain. A selected task already
  resends its full owner state on a fresh start.

## Benchmark protocol for long Codex tasks

Compare what survives compaction, what the agent actually does with it, and how many tokens it spends to finish.
Use the same Codex model and shell integration in both arms so the comparison measures the compaction policy.

| Arm | Configuration | Verify in the trace |
|---|---|---|
| Ringo-managed | `RINGO_CONTEXT=adaptive`, with no explicit window or Codex compaction override | A between-turn fresh handoff with a Ringo record. Count any Codex native compaction as a crossover. |
| Codex-native | `RINGO_CONTEXT=off`, with Codex's default native compaction settings | A Codex native compaction on the continuing thread. Count any unplanned Ringo fresh handoff as a crossover. |

Pin the Ringo commit, Codex CLI version, requested and delivered model, effort, connectors, approval mode, tool access,
fixture revision and owner message schedule. Give each run its own workspace and fresh conversation. Alternate which arm
runs first for each task and repetition. Keep pacing the same in both arms. Include active sessions and sessions with a
planned idle period, and report these cohorts separately because cache warmth affects both token cost and Ringo's decision.
Record differences in timing, provider limits, retries and cache state. Keep standalone Codex as a separate optional
comparison since its prompts and tool setup can differ from the shell's.

### Tasks and checkpoints

Start with a private pilot to verify the workload lasts through repeated compactions in both arms and that usage is
observable. Use a separate set of fixtures for the scored runs. Include a coding task checked by tests, an investigation
with facts grounded in files or logs, and a multi-stage task with an owner correction that supersedes an earlier decision.
Predeclare the repeat count, turn schedule, idle gaps, token and wall-time budgets, and acceptable quality trade-offs
before scoring. Keep briefs, answer keys, checks, and raw traces outside the repository.

For each task, keep a private checklist of the goal, acceptance criteria, constraints, decisions, superseded instructions,
evidence references and next actions. Mark which items are critical and when each item was introduced. Include items that
exist only in the conversation as well as items recoverable from files. In the primary comparison, leave Ringo's selected
task assignment unset so an automatic owner-state refresh cannot answer a recall probe. Measure selected-task recovery or
an explicit shell restart separately if those workflows matter.

Use the same neutral prompts at fixed milestones in both arms, including before the expected compacting period, several
later milestones and final delivery. Score the first ordinary response and work after each observed compaction as a
separate event-relative view, because the policies may compact at different turns. Avoid supplying the checklist in a
prompt or repeating a missed item. Space explicit recall probes out, since each answer can refresh the conversation.
Record which details were retained, recovered through tools, omitted, contradicted or incorrectly invented. Judge the
final artifact with the same hidden checks in both arms. Use exact checks where possible and blind the arm labels for
semantic scoring.

### Measurement and reporting

| Measure | Record |
|---|---|
| Information transfer | Correct checklist items out of those applicable at each checkpoint, critical items missed, contradictions, and reappearance of a superseded instruction. Report conversational recall and tool-assisted recovery separately where the trace supports the distinction. |
| Context stability | Per-task recall at each checkpoint, lowest checkpoint score, first loss and later recovery of critical items, and whether the final artifact still satisfies the original goal and latest constraints. Report the number and timing of compactions alongside these results. |
| Token cost | Total and per-turn uncached input, cache reads, cache writes and output. Include retries, recovery reads, and any reported native compaction usage. Report total tokens both including and excluding cache reads. Report credits or dollars separately only when observed or based on a disclosed pricing model. |
| Task outcome | Hidden-check pass rate, completion and timeout rates, elapsed time, and tokens per successful task alongside the cost of failed attempts. |

Use shell `usage.jsonl` for consumption and per-job `decisions.jsonl` and event logs to identify handoffs and native
compactions. Report missing usage as unknown. If Codex reports aggregate usage without identifying native compaction's
share, keep the aggregate and mark the compaction-only cost unknown. Record inline handoff bytes and context fill as
diagnostics. Use provider usage for token totals.

Report paired results by task and repetition, with the spread across tasks and a paired confidence interval when the
sample supports it. Keep failed, crossover, and no-compaction runs in the overall policy comparison with explicit outcome
labels. Report the compaction-verified subset separately, with denominators, so a failed trigger cannot appear as
successful retention. A cost improvement needs both lower end-to-end cost and retention and task completion within the
predeclared tolerances. The offline continuity tests cover mechanics. This protocol has no live comparison results yet.

## Historical research and offline measurements

The following is the dated October/November record. Descriptions of what was absent then do not describe current
shell task assignments or the implemented windowed/structured material modes.

Status, 2026-10-29: researched and measured offline, **not adopted, not tested.** Nothing here changes Ringo. It
records the evidence so a later decision starts from it.

## The question

Frontier coding agents shrink a long conversation ("compaction") so it fits and costs less. Could Ringo do something
better, under its rule that nothing may add total token volume per task, even if it lowers cost?

## What the vendors do

A deep-research pass checked 25 published claims across 22 sources: 19 were confirmed and 6 refuted.

- **Every vendor's in-place compaction is a model call over the whole context.**
  - Anthropic's server-side compaction runs a separate, billed sampling step. Its default trigger is 150,000 input
    tokens (minimum 50,000), and the docs' own example bills 180,000 input and 3,500 output tokens for one compaction
    ([docs](https://platform.claude.com/docs/en/build-with-claude/compaction-threshold)).
  - Claude Code's automatic and `/compact` compaction is an LLM summary
    ([docs](https://code.claude.com/docs/en/context-window)).
  - OpenAI's Responses API compaction returns an encrypted item a client cannot read or audit
    ([guide](https://developers.openai.com/api/docs/guides/compaction)).
- **Two zero-token mechanisms exist.** Anthropic's context editing clears stale tool results and leaves placeholders
  ([announcement](https://www.anthropic.com/news/context-management)). After compacting, Claude Code re-reads up to
  five recent files by rule, and refers to files over 5,000 tokens by path.

## What controlled studies show

- **Masking ties the summarizer at half the cost.** JetBrains ran SWE-bench Verified (500 tasks) with SWE-agent and
  held the model constant ([arXiv 2508.21433](https://arxiv.org/html/2508.21433v2)).
  - Masking keeps the last 10 tool outputs and replaces older ones with placeholders, with no model call. It halved
    cost against the raw agent and matched the LLM summary's solve rate.
  - Summaries made Qwen3-Coder runs 13–15% longer. The authors think a summary hides the signs that a run is failing.
- **The large published gains come from training model weights.** These are context folding, SUPO and MEM1, which
  Ringo cannot use ([2510.11967](https://arxiv.org/pdf/2510.11967), [2510.06727](https://arxiv.org/abs/2510.06727),
  [2506.15841](https://arxiv.org/html/2506.15841v2)). Without training:
  - folding beat summarization by 0.4 points;
  - summarize-and-reset helped only at 3–24× the token budget.
- **ACON cut peak context by 26–54%.** Its figures leave out the compressor's own tokens, so it shows no total saving
  ([2510.00615](https://arxiv.org/abs/2510.00615v2)).
- **LongCodeZip compressed code context up to 5.6× with a small quality loss.** It needs a local language model's
  per-token scores ([2510.00446](https://arxiv.org/html/2510.00446v1)).

Caveats: most findings rest on one primary source each, and the vendor effect numbers are unaudited internal tests
outside coding. Nothing was found on Codex CLI's local compaction, Gemini CLI, Cursor, Manus or Factory internals, so
the research cannot show that any approach is unused by every vendor.

## What it means for Ringo

A summarizer call breaks the volume rule by itself, because its input is the whole context it summarizes. That rules
out every vendor approach above that calls a model.

Ringo's pipelines have no history to compact: each call is rebuilt from git objects. Two places remain.

### 1. Agent turns in the shell

A resumed turn re-sends the conversation so far. After a one-word exchange, the follow-up cost Codex 18.0k tokens
against 16.8k for the first turn, and Claude Code 16.6k against 16.5k. (This section first said 34.8k and 33.1k; those
were running totals for the conversation, not the follow-ups.) The cost grows with the conversation, so rebuilding
matters for long read conversations, not short ones.

The alternative is to rebuild instead of resume, with no model call. Start a fresh turn whose context comes from the
repository (the diff, the touched files, the current failing check output), and carry only the task and the model's
last reply as text.

- Because the context holds real check output, not a summary, it cannot hide a failing run.
- Its accuracy can be checked by re-running the checks.
- It saves tokens only while the rebuilt context stays under about 18.0k tokens (Codex) or 16.6k (Claude Code).

Not measured. The open risk is that a fresh agent spends the saving re-reading files with its tools.

### 2. Review material: measured offline, no model calls

We measured 115 distinct review materials that Ringo built in recorded runs. The median material was 283 KB, about
70k tokens per review call.

| Part of the material | Share of all bytes |
|---|---|
| Changed files, sent whole | 55.9% |
| Unchanged context (definitions, callers, subclasses, tests) | 25.1% |
| The diff | 13.7% |
| README, manifest, PR text | 5.2% |

About 70% of the changed-file text is more than 15 lines from any edit. Ringo already sends unchanged files as windows
around their matches, but sends changed files whole. Windowing the changed files as well would shrink the material:

| Lines kept around each edit | Material shrinks by |
|---|---|
| ±15 lines | 39% |
| ±40 lines | 34% |

A parser-based form would keep each enclosing function or class whole and only the signatures of the rest. It costs
a few milliseconds per file in the Rust runtime, under 0.1% of a review's time.

The cost is a risk to recall, not latency: a defect can sit in the unchanged lines of a changed file. The first check
is free. Count how many of the benchmark's labeled defect lines would survive the trimming. Only if most survive is a
preregistered, paired study worth its model calls.

#### Built: windowed changed files (2026-11-23)

`ringo.py review --repo ... --context-mode {auto,full,windowed}` now sends changed files as windows. Status: built,
**recall untested.** Nothing below says windowing keeps the defects a review finds; it says how many bytes it saves.

- `full` sends every changed file whole, as before (byte for byte). It is the control of any comparison.
- `windowed` sends a changed file over 16,000 bytes as line-numbered windows of ±25 lines (`CHANGED_WINDOW`, not tuned
  yet) around the lines the change adds or edits (a pure deletion: the line where it sat), merged, plus an
  `--- outline ---` of the definition-like lines outside the windows. Smaller files stay whole. A lock file, a
  minified or source-map file get a stat line (`+A -D lines`) instead of a file block and a diff section (a deleted
  lock file too: its diff becomes the header and a stat line); a file whose first five lines say `@generated` or
  `DO NOT EDIT` (also at the merge base, if it existed there) gets the stat line as its file block only, and keeps its
  diff, since that text is something a change can add. A diff section is cut only when its `diff --git` header
  matches one change unambiguously; the manifest lists what was kept. A windowed block is never larger than the whole
  file: a file whose windows would not be smaller goes whole, and an `auto` build that does not fit even windowed
  returns the smaller of the full and windowed builds. Lines over 1,000 characters are cut in windows,
  outlines and unchanged context blocks, never in the diff. The manifest lists the windowed files and the stat-line
  files.
- `auto` (the default) builds `full` and uses it unless the change alone (PR text, diff, changed files, README) is over
  the budget; then it builds `windowed`, places the context blocks, and spends the budget that is left re-widening the
  windows to 60 lines, then 150, then the whole file, a step taken for a file only if all the material still fits. Under
  the budget, `auto` is `full` byte for byte.

`ringo.py review --repo` (so ReviewBench and the adapter in `adapters/reviewbench`) now defaults to `auto`. It is
identical to `full` whenever the change alone fits the budget, but a comparison that needs the control, or a run that
must reproduce older material, has to pass `--context-mode full`.

Measured offline, no model calls: the change alone (no PR text) of the last 80 single-parent commits of this repository,
each against its parent. Full: 33,257,150 bytes in all, median 374,912, largest 1,412,290; 37 of the 80 are over the
400,000-byte budget. Windowed (±25): 10,937,948 bytes in all, median 91,587, largest 731,547; 3 are over the budget.
These are bytes only. Whether the review still finds the defects that sit in the lines the windows leave out is not
measured; the explicit `windowed` mode exists so a paired study can test it against `full`.

## Decision

Not now. No measured gain exists on Ringo's own tasks, and the owner's priority is the CLI.

Revisit if either:
- shell agent turns become a large, measured share of tokens; or
- the free recall check above shows the trimming keeps nearly all labeled defects.
