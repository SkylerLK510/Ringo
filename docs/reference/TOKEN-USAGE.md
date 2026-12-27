# Token usage reporting

Default reporting uses token usage rather than dollar estimates. Existing runtime
summaries already provide the required counts; this reporting preference adds no
provider calls, tokenizer dependency or normal-path processing.

| Summary field | Report label |
|---|---|
| `input` | Uncached input tokens |
| `cache_read` | Cached input tokens |
| `cache_write` | Cache-write input tokens |
| `output` | Output tokens |
| `reasoning_output` | Of `output`, the tokens spent on reasoning (Codex reports them; absent when no call did) |
| `weighted` | Cost-weighted usage (W) of the run's paid calls, per provider unit; see [Cost-weighted usage (W) and the ledger](#cost-weighted-usage-w-and-the-ledger) |

The reported total is `input + cache_read + cache_write + output`;
`reasoning_output` is already inside `output` and is never added to it. These are
Ringo's normalized fields: native Codex usage includes cached tokens within raw
input, so Ringo subtracts that subset from `input` and records it in `cache_read`.
Do not add raw input to normalized cached input and count the cache twice.
The `openai-plan` backend reads `input_tokens_details.cache_write_tokens` when the subscription payload includes it, and subtracts those writes from ordinary input. Older payloads that omit the field still record `cache_write` as 0.

Include every attempt that reports usage, including retries, malformed replies
and failed calls. Report call count and elapsed time alongside tokens. If
`untokened_calls` is nonzero, label the total **partial** and state how many
attempts lack usage. Do not estimate missing usage from text length or treat it
as zero consumption. Tokens from different model tokenizers are model-specific;
record the backend/model when comparing efficiency. Each call's trace record
names the `backend` and the `model` and `effort` Ringo asked for; `null` means the
CLI's default, which is not recorded, so pin both (`codex-chatgpt@MODEL/EFFORT`)
for runs that will be compared. `elapsed_s` covers the whole task, the findings
export included, and a failed run reports it too.

## Cost-weighted usage (W) and the ledger

Two numbers describe a task's consumption. **T** is raw tokens: `input + cache_read + cache_write + output`, with
failed attempts counted. **W** weighs the same four counts by what each kind costs the owner's plan. They can
disagree: an offline replay (see [Long conversations](#long-conversations)) found a change that cut raw input by
about 3% while raising credit-weighted cost, because cached tokens are cheap and uncached ones are not. Reporting T
alone could pass a change that costs more plan quota, so reports carry both. W adds no model call, and nothing Ringo
decides or sends depends on it.

**Weights.** One table per runtime (`harness.py`, mirrored in `cli/src/rt/harness.rs`, kept equal by the parity gate),
held as integers over a divisor so both runtimes add exactly the same numbers.

| Provider and model | Uncached input | Cached input (read) | Cache write | Output | Unit |
|---|---|---|---|---|---|
| Codex, GPT-6.2 Astra, GPT-6.3 Astra | 200 | 10 | 200 | 1,000 | credits per million tokens |
| Codex, GPT-6 Astra | 250 | 25 | 250 | 1,250 | credits per million tokens |
| Codex, GPT-6.1 Sol, GPT-6.2 Sol | 50 | 2.5 | 50 | 250 | credits per million tokens |
| Codex, GPT-6 Sol | 50 | 5 | 50 | 250 | credits per million tokens |
| Codex, GPT-6.1 Terra | 25 | 1.25 | 25 | 125 | credits per million tokens |
| Codex, GPT-6 Luna | 2.5 | 0.25 | 2.5 | 12.5 | credits per million tokens |
| Claude Opus 5.5–5.6, Sonnet 5.5–5.6 | 1 | 0.05 | 2.0 | 5 | weighted tokens: multiples of the uncached input price |
| Claude Fable 5.1–5.2, Mythos 5.1–5.2 | 1 | 0.025 | 2.0 | 5 | weighted tokens: multiples of the uncached input price |
| Claude Opus 4.5–4.8 / 5, Sonnet 4.5–4.6 / 5, Haiku 4.5 / 5.5, Fable 5, Mythos 5 | 1 | 0.10 | 2.0 | 5 | weighted tokens: multiples of the uncached input price |

- The Codex rates are the subscription credit rates OpenAI publishes on its
  [Codex pricing page](https://learn.chatgpt.com/docs/pricing), read on 2026-12-23. OpenAI API
  docs publish cache-write tiers (`1.25×` for 30m and `2.5×` for 12h on GPT-5.6+), but Codex plan credit tables publish
  no separate cache-write credit rate, so a Codex `cache_write` (normally 0) is charged at the uncached credit rate.
- The Claude weights are relative to each model's own uncached input price
  ([Claude pricing](https://platform.claude.com/docs/en/about-claude/pricing), read on 2026-12-23), with per-model cache-read multipliers
  (`0.05×` on Opus and Sonnet 5.5 and 5.6, `0.025×` on Fable / Mythos 5.1–5.2, and `0.10×` on earlier Opus/Sonnet, Haiku and
  Fable / Mythos 5 models). The cache write uses the 1-hour figure (2.0, not the 5-minute 1.25) because the code already assumes a
  1-hour cache for Claude Code subscriptions (`CLAUDE_TTL_S = 3600` in the context policy). Reasoning tokens are already
  inside `output`.
- A `review`, `design`, `work` review, or `evaluate` arm on Claude whose plan has one pass, as the default plans do,
  sends its material without writing it to the cache (`DISABLE_PROMPT_CACHING=1`), because nothing reads it again. Its
  tokens then count as `input` at 1, not as `cache_write` at 2. A pass asked a second time costs no more this way either
  (1 + 1, against a write at 2 and a read). Plans of several passes still use the cache. Set the variable yourself to
  decide: `0` keeps the cache on.
- The model is matched exactly. For Codex, in a pipeline it is the one Ringo asked for (`--model`,
  `codex-chatgpt@MODEL`); a call on the CLI default names none. A shell row's model is the one the agent itself reports,
  when it reports one (Codex and Claude both do).
- A Claude call is priced on the model Claude reports running (the keys of its `modelUsage`, kept as the usage's
  `models`), not on the name Ringo asked for, which is usually an alias (`--model sonnet`, `claude@opus`). A context
  suffix (`[1m]`) and a snapshot date (`-20251101`) are dropped before matching. When several models ran in one call (a
  subagent on Haiku, say), the call is priced on the one the asked name picks out (the same id, or the one model of the
  alias's family: `opus` picks `claude-opus-*`); otherwise it stays unknown and is listed as `"a + b"`, because Claude
  reports one total for the call. An alias with no reported model stays unknown. The ledger groups pipeline Claude calls
  by the same priced model.
- A model not in the table, or a call that names none, makes W **unknown**: it is `null` and the model is listed
  (`"(not named)"` for none). Ringo never guesses a price. A call without complete counts is unknown too.
- W is in credits (Codex) or weighted tokens (Claude), never in dollars, and never summed across providers: a run
  that used both reports `unit: "mixed"` with `value: null` and keeps each in `by_unit`.

**In a pipeline run.** Every paid attempt's `usage` in the trace names the `surface` (`cli:claude`, `cli:codex`,
`local:ollama` or `plain`), the `billing` (`subscription`, `api`, `local` or `unknown`) and `batch` (`false`: there is no
batch path yet). They are added to a copy; usage that was `null` stays `null`, and a record that names no backend is
left as it was. The run summary (state.json, summary.json, the `harness:` stderr line, `work`'s report) ends with

```json
"weighted": {"unit": "codex_credits", "value": 80.0, "unknown_models": [], "unweighted_calls": 0,
             "by_unit": {"codex_credits": 80.0}}
```

`value` is `null` when no paid call ran on a weighted surface, when any such call was unknown, or when there is more
than one unit. `unweighted_calls` counts paid attempts on surfaces without weights (plain commands, Ollama); they are a
different unit and are reported beside W, not inside it. `task-report.json` copies the block into
`consumption.weighted`.

**In the shell.** Each line of `usage.jsonl` gains these keys. Older lines lack them and every reader (`/usage`
included) reads old and new lines alike.

| Key | Written when | Meaning |
|---|---|---|
| `surface` | always | `cli:codex`, `cli:claude`, `cli:agy`, `plain` or `pipeline` |
| `billing` | always | `subscription` for the three CLIs; `api` for a job that billed a key you chose with `/billing`; `unknown` for a plain agent and a pipeline (its per-call billing is in its trace) |
| `calls` | the job's model calls were reported | Codex and Claude report each model call; a plain agent reports none, so the key is absent, never 0 |
| `ctx_base`, `ctx_fixed`, `ctx_carry`, `ctx_growth` | the agent's base is measured | the split below |
| `record_inline_bytes`, `record_whole_bytes` | the turn started fresh from Ringo's record | the whole inline handoff text sent (Ringo's text around the record included), and the size of `record.md` |
| `decision_id` | the turn's handoff decision was observed | joins the row to its [decision](#handoff-decisions) |
| `limit` | the turn ran into a usage or rate limit, or a busy provider | `{"kind": "usage" \| "rate" \| "overloaded", "resets_at": unix seconds or null}`; the row exists even when nothing was counted (its counts are then 0) |
| `cli_version` | the CLI named its version | Codex: from the `initialize` answer's `userAgent` (`codex_cli_rs/0.170.0 ...`); Claude: `claude_code_version` of `system/init`; agy's stream names none, so absent |
| `ctx_first_base` | the turn began a new conversation | what its first call read beyond the text Ringo sent (input side less sent bytes / 4): this turn's own measure of the fixed base |
| `first_call_input`, `first_call_cache_read`, `first_call_cache_write`, `first_call_hit_pct` | the turn's first model call reported cache counts | Call #1 input total, cache read, cache write, and cache-hit percentage (`0.0`–`100.0`, rounded to 1 decimal) |
| `first_call_idle_s` | the turn resumed an existing conversation and reported Call #1 cache counts | wall-clock seconds idle since the previous turn ended |
| `host_slept_s` | the computer slept more than 60 s during the turn | wall-clock seconds beyond the monotonic clock |

The context split is over each call's input side (what it read, cached or not: Codex `last.inputTokens`; Claude input
plus cache read plus cache write). With `first` the turn's first call and B the agent's fixed base: **fixed** is
`min(call, B)`, **carry** is `max(0, min(call, first) - B)` (the conversation the turn began with), **growth** is
`max(0, call - first)` (what the turn added). The parts can exceed the total when a turn's first call is below B.
B is the median of the session's last three measured bases (what a new conversation's first call read beyond the
message); it is per session and not persisted, so a shell that has not yet run a fresh read turn for the agent writes no
`ctx_` keys. The base itself is measured from input plus output, and the split uses input alone; the difference is one
call's output.

**The offline tool.** `ledger.py` reads files and makes no model call:

```
python3 ledger.py report --window 24h --window all     # by agent, surface, model and window
python3 ledger.py attribute --agent codex --base 13022  # the split, from the shell's events.jsonl
python3 ledger.py base --max-rise 5                     # fixed base per CLI version; exit 1 on a rise past 5%
```

`base` answers "did a CLI upgrade quietly add to every call?": per agent and model, the median fixed base of each
`cli_version` (versions ordered by number), and the change against the previous version. A row's base is its
`ctx_first_base`; a row from before that key falls back to `ctx_base`, the session's median of its last three
measurements (the `first_call_rows` field of `--json` says how many rows had their own). Rows without `cli_version`
group as `unknown` (listed first, never compared), and rows with no base at all (resumed turns) are counted and left out.
`--max-rise PCT` exits 1 when the newest known version's base is more than PCT percent above the previous one's.
Measured context for the alert's size: Codex 0.170.0 with the shell's flags reads 13,793 input tokens for a trivial
turn; a tool or instruction added by an upgrade shows as a rise in this number. No threshold is recommended: the
history is too short to say what an ordinary change between versions is.

`report` shows per group the jobs, calls, the four counts, T, W and the fixed/carry/growth shares. A line from before
the ledger gets its surface from the agent's name and its calls are unknown; a pipeline line is replaced by one entry per
paid attempt in its `trace/trace.jsonl` when that exists (`--no-traces` keeps the line, `--trace DIR` adds a trace).
`attribute` re-splits the shell's saved events with the shell's own call rule and lists why each report that another
counting would take for a call was not one (`before_turn`, `other_turn`, `behind_or_malformed`, `no_last`, `repeat`).
A job counts for the agent its usage row names, so an owner's own agent on the same protocol (a specialist, with its
own base) is left out and counted as such; a job without a row falls back to its protocol. `--base` is one agent's
base, so it needs `--agent`. It measures consumption; it makes no claim about what any change saves.

## Usage per verified result

From the checkout root, pass a redacted JSON file explicitly. The report has an overall summary, workload summaries,
and case details. Use `--summary-only` for a single compact JSON line with the overall summary.

```bash
python3 src/ledger.py task-usage --records redacted-task-usage.json --summary-only
```

Save this example as `redacted-task-usage.json` to reproduce the 132-token calculation.

```json
{
  "schema_version": 1,
  "cases": [{"task": "A", "workload": "repeated-read", "accepted": true, "verified": true,
             "coverage": {"calls": true, "outer": true}, "interval": [0, 10]}],
  "calls": [
    {"task": "A", "attempt": "1", "provider": "openai", "call": "a", "surface": "cli:codex",
     "model": "gpt-6.1-sol", "phase": "work", "status": "completed", "usage_complete": true,
     "interval": [0, 10], "samples": [
        {"sequence": 0, "mode": "cumulative", "counts": {"raw_input": 100, "cached_input": 60,
          "cache_write": 0, "output": 20, "reasoning_output": 5}},
        {"sequence": 1, "mode": "cumulative", "counts": {"input": 40, "cache_read": 60,
          "cache_write": 0, "output": 20}}
     ]},
    {"task": "A", "attempt": "2", "provider": "openai", "call": "b", "surface": "cli:codex",
     "model": "gpt-6.1-sol", "phase": "retry", "status": "failed", "usage_complete": true,
     "interval": [2, 8], "samples": [
        {"sequence": 0, "mode": "incremental", "counts": {"input": 10, "cache_read": 0,
          "cache_write": 0, "output": 2}}
     ]}
  ],
  "tools": []
}
```

The example has one verified outcome, two calls, 132 tokens, 72 tokens excluding cache reads, 10 seconds of active
call time after merging overlaps, and 16 seconds summed across calls. Add an unmetered call with `samples: []` and
`usage_complete: false` and `known_tokens` stays 132 while `total_tokens` and `full_tokens_per_verified_result` become `null`.

### Required inputs and counting rules

- Supply every assigned case, including failures and abandoned work. `accepted` records the acceptance decision and
  `verified` records the independent check. Both are `true` for a verified outcome. Use `null` for unobserved decisions
  or checks. Explicitly declare `coverage.calls` for a complete call inventory and `coverage.outer` for complete outer
  coordination coverage, including when the record producer can attest that none occurred. Supply known calls even
  when coverage is incomplete. Setup, retries, recovery, compaction, verification and outer calls all use the same schema.
- Identify a call by `task`, `attempt`, `provider` and `call`. Preserve those IDs across retransmission or handoff and give
  an actual retry or a new counter origin a new identity. Supply `surface`, `phase` and `status` (`completed`, `failed`,
  `interrupted` or `unknown`). `model` is optional and uses the effective model where known. Use short redacted IDs and
  labels made from ASCII letters, digits, and `_.:@+[]-`, starting with a letter or digit. Export settled call metadata,
  including `status` and `usage_complete`, consistently across rows for one identity. Include earlier counter samples
  under that settled metadata. Omission and `null` are equivalent for optional case and call fields that allow `null`.
- Use unsigned 64-bit integers for input counters, sizes, timestamps and sample `sequence` numbers. An `incremental`
  sample adds a disjoint delta after the preceding sample, starting at sequence 0. A `cumulative` sample supplies the total
  from the start of that same call and replaces the preceding subtotal, including any earlier gaps. A per-call completion
  total also uses `cumulative`. Export provider-wide cumulative counters as disjoint deltas or one explicit inclusive scope.
  `usage_complete` asserts that the supplied samples cover the end of the call. A sequence gap after the last cumulative
  sample leaves a subtotal. A repeated sequence with the same normalized counts and mode is counted once. Counter
  decreases within one scope, conflicting records and invalid fields produce exit 2 and no JSON report.
- For an inclusive counter, set `kind` to `aggregate` and link each of its breakdown records with `included_in` set to
  `[attempt, provider, call]` of the aggregate in that task. A complete aggregate contributes once and must cover its
  known child subtotals. For a partial aggregate, each counter has a lower bound equal to the larger of its own count
  and its children's summed lower bounds. The nested scopes retain known usage and the aggregate contributes any
  observed excess, as shown in `accounted_counts`. Give opaque usage a `null` model when its effective breakdown is
  unknown. Shared aggregates spanning tasks need upstream allocation or incomplete outer coverage.
- Optional case and call `interval` pairs and optional case `owner_attention` interval arrays use half-open integer second
  offsets on a shared timeline. When all case intervals are present, `elapsed_seconds` spans the supplied case and call
  intervals, including observed setup and outer work beyond the case intervals. Active and summed call time cover only
  intervals supplied for individual calls. Owner attention merges overlapping intervals across cases. Assign each
  counted `owner_interventions` event to one case. Supply `null` for
  unobserved owner measures and `[]` or `0` for observed zero.
- `tools` lists observed invocations, deduplicated by `task`, `attempt` and `invocation`. Each row supplies `phase`,
  `status`, `request_bytes` and `result`. Size a result as `{"sha256": "<64 lowercase hex digits>", "bytes": N}` using
  the exact same serialized payload for the digest and UTF-8 byte count. Use `null` for an unobserved request size or
  result. The report ranks up to ten duplicate payloads by bytes repeated after the first occurrence. Keep message
  text and raw tool content out of the records. Serialized byte measurements and provider tokens are separate metrics.

`known_*` fields report observed subtotals, including metered work from unsuccessful cases. Full token totals require
complete call and outer coverage and usage for all accounting scopes. A full per-result ratio also requires known outcome
coverage and at least one verified outcome. The report shows token counts by provider, surface and model. A mixed-model
raw sum is an inventory count across tokenizers. Weights use the ledger's existing plan rates, with Codex credits and
Claude model-relative weights kept in separate groups. Inclusive aggregate scopes leave plan usage unknown. A weighted
group's `value` and `full_per_verified_result` are `null` when full plan attribution is unavailable.

`comparison_ready` is a conservative input check. It requires complete usage and outcomes, metered work for each case,
one model group, and one fully priced weight group. Comparing two reports still requires matched workloads, models,
plan units and independent quality checks. The ledger reads the supplied file and makes zero model calls. A record
producer must collect and correlate call IDs, final counters, serialized sizes, outer work and verification results.
Existing event and trace files are not directly accepted by this command.

## Handoff decisions

When a read turn could resume an agent's conversation, the shell decides whether it does or starts fresh from Ringo's
record ([how](SHELL.md)). It also writes down that decision, in `decisions.jsonl` in the job's own folder. This is
observation only: nothing reads it back into a turn, no default, prompt, threshold or agent cap changed for it, it makes
no provider call, and a row that cannot be written is dropped without failing or changing the turn. Journal handles must be regular files; symlinks and nonregular paths are refused, with nonblocking opens on Unix. No efficiency or
quality gain is claimed for it. (`Session::observe_decisions` is a field for tests and diagnosis, on by default; it is
not an owner setting.) There are at most two small journal appends per observed boundary; local filesystem I/O
can add latency, which is separate from model token use.

A `planned` row is written before dispatch, a `final` row when the job ends, joined by `decision_id`, a hash of the
full private job-folder path. A retry is a new job with its own id. The reader derives that id from its supplied job
folder and rejects misplaced journals. Relocating a journal changes this binding; it is not a portable receipt or
proof of authenticity. Use the existing usage row's `job` reference together with `decision_id` for usage joins.

| Key (`planned`) | Meaning |
|---|---|
| `policy_revision` | the revision of the cost model's formula and assumed parameters. Never pool rows of different ones; the number is a label, not evidence |
| `repo_scope` | SHA-256 of the repository's path, to group rows of one repository without storing the path. It is local, and a guessed path can be checked against it: not anonymization |
| `agent`, `mode`, `control`, `eligible` | `control` is what decided: `pinned`, `off`, `size_only`, `static` or `adaptive` |
| `proposal` | the cost model's verdict (`saving_est` is estimated tokens saved per call). With `shadow: true`, the verdict did not control the decision |
| `selected`, `refused` | what Ringo chose, and why a wanted fresh start was not chosen (`half_size`, `no_record`) |
| `signals` | what was known when deciding. `*_est` are estimates and `cache_ttl_assumed_s` and the three `*_assumed` prices are assumptions, not measurements |
| `record_inline_bytes`, `record_whole_bytes` | on a selected fresh start, the planned inline and whole record as built; neither proves dispatch, delivery or file persistence. Unlike the usage row's key of the same name, the first leaves out Ringo's text around the record |

| Key (`final`) | Meaning |
|---|---|
| `outcome`, `process` | how the process ended (`done`, `failed`, `cancelled`); `outcome` is `never_dispatched` when none started. `done` says nothing about the reply's quality or whether the task is complete |
| `selected`, `requested` | the planned choice again, and what the launch asked the CLI for |
| `delivered` | the provider acted on the turn or counted new usage for it. Compaction alone does not prove that the current request was delivered. A process, conversation or turn that was only created is not delivery. `false` means no such evidence was seen, even for a `done` turn that reported only its end |
| `observed` | `resume` or `fresh`: whether the delivered turn ran in the conversation it could resume; `null` unless it was delivered and the provider named its root conversation |
| `conversation` | the conversation the provider named against that one (`same`, `different`, `unknown`), delivered or not |
| `usage` | whether the usage row was written, and whether its counts were `reported`, `partial` or `unknown` |
| `task` | the selected task's id and revision, when one is selected |
| `model`, `cli_version`, `native_compactions` | adapter-reported metadata, not independently verified identities. Missing, overlong (over 256 UTF-8 bytes) or control-character model/version values are `null`; `metadata_omitted` names rejected diagnostic fields. This bounds journal metadata only, without changing agent output or existing usage records. Compaction keeps the conversation; an observed action still requires delivery evidence |

`null` is unknown, never zero. A planned row without a final one is incomplete (still running, or its end was not
written): report it as missing outcome coverage, not a failure or zero usage. Exclude it only from comparisons that
require an observed outcome; keep missing cases and their known usage visible in the coverage denominator.
The reader skips a malformed row or one of another schema, and
leaves out an id that was planned or ended twice, or ended before it was planned. The journal does not copy prompts, replies, tool/error text, native conversation ids or raw job/repository paths.
Model and CLI identifiers remain provider-reported metadata, not independently verified identities.

Not covered: an ordinary new conversation (nothing to resume, so no choice), a manual `/compact`, and edit (write) jobs.
Their absence is not a decision to resume.

The offline smoke test runs fake agents through the real session with observing on, off and unwritable, and compares
the prompts, actions, replies and usage:

```
cargo test --manifest-path cli/Cargo.toml --locked --offline --all-features --lib decision_ledger
cargo test --manifest-path cli/Cargo.toml --locked --offline --all-features --test engine decision
```

Adapting the policy from these rows needs evidence they do not hold: a verified outcome for each task, and whole tasks
measured in pairs. The quality of ordinary user-facing replies still needs human labels. Ringo cannot silently rewrite
what a native CLI does inside its own turn. Protected grading and the release rules apply to any such change as they are.

## Codex call overhead

Two blocks of the stock Codex request are no use in a shell turn, and the shell turns them off: its skills list and
its question tool (codex-cli 0.170.0, 2026-11-23, one trivial `codex exec` turn, input tokens: 13,793 with the shell's
earlier flags; 13,318 without the skills list; 13,368 without the question tool; 12,893 without both, 900 fewer).
`tools.update_plan.enabled=false` changed nothing (13,793) and is not set. See `docs/reference/SHELL.md`, **Tools a Ringo turn
never needs**. One trivial turn is one measurement, not a claim about a long turn's cost.

A native Codex call carries more than Ringo's prompt. In codex-cli 0.164 the
stock request added the Codex agent prompt, code-mode and multi-agent tool
schemas, skills, permission and environment blocks to every call, about 52 KB per
request and roughly ten thousand input tokens, before Ringo's own text. A work
round with one writer and six judges paid it seven times. The `codex-chatgpt`
preset now removes it (see `docs/reference/HARNESS.md`, **Codex children**); the measured
effect is in the [improvement log](../evaluation/IMPROVEMENT-LOG.md). The remaining cost of a
Council round is Ringo's own evidence, sent whole to each judge; `work` now runs the Council only when a task
opts in, and makes one review call by default.

## Long conversations

The shell's default handoff threshold (`handoff_at`) is 160,000 reported context tokens, four fifths of a 200k
window. Between turns, a conversation is started fresh from Ringo's record only when the inline record is estimated
to be at most half the previous context. This does not interrupt or bound a long agent turn already in progress. A
turn policy's `handoff_at` is used exactly. `adaptive` (the default, chosen with `/compaction` or `RINGO_CONTEXT`)
replaces the size test with a token cost model at the start of each read turn, `static` (or a `/compaction` window)
uses the size test and logs a `ctx ... (shadow)` line when the cost model would have decided differently, and `off`
never starts an existing thread fresh. None of these adds a model call. See
[One conversation](SHELL.md#one-conversation-and-a-fresh-start).

An earlier build started Codex fresh at 48,000. An offline replay of the owner's traces (an estimate) found that cut raw input by
about 3% but raised credit-weighted cost, since a fresh start trades cached carry for an uncached record. Revision 4 of the
cost model repeated that on 2026-12-09 (Codex: 32% fewer tokens, 14% more list-price cost, 34% more plan credits);
revision 5 prices a warm fresh start before taking it (see [SHELL.md](SHELL.md#one-conversation-and-a-fresh-start)).
Its assumed prices are in each decision row (`cache_read_permille_assumed`, `rebuild_permille_assumed`,
`base_kept_percent_assumed`).

The record a fresh start sends names the files the turns read (one line of paths, no contents) and, for a conversation
that is being replaced, keeps older replies and steps in their whole form up to a byte cap of half the cost model's
saving (`4 x 3/8 x (f - B)` bytes), never past the record's 60,000 bytes. The cost model also resumes when the saving
does not cover twice the record. The effect on quality or cost is not measured.

Within a running turn, the agents' own compaction is set by the mode:

- `adaptive` and `static` (without a window): Ringo's record replaces native compaction between turns, and the agents
  keep theirs only for a single turn that nears the model's limit. Claude Code gets
  `CLAUDE_CODE_AUTO_COMPACT_WINDOW=800000` (it compacts at about 767k on a 1M model, and caps the window at the model's
  own on a smaller one); Codex gets `model_auto_compact_token_limit=1000000`, which it caps at 90% of the model's
  window. Before, Claude Code got `DISABLE_AUTO_COMPACT=1`, and such a turn stopped with a context-limit error.
- a `/compaction` window `W`: Claude Code gets `CLAUDE_CODE_AUTO_COMPACT_WINDOW=W` and Codex
  `model_auto_compact_token_limit` at 9W/10, so an agent compacts a turn that outgrows the window mid-way, and Ringo
  starts the next turn fresh at four fifths of `W`.
- `off`: Ringo sets nothing, and each agent compacts on its own.

An owner's own setting takes precedence in every mode: Codex's `model_auto_compact_token_limit` in its config, or
Claude's `CLAUDE_CODE_AUTO_COMPACT_WINDOW` or `DISABLE_AUTO_COMPACT` in the environment. agy's compaction remains
under its own control.

Whether a cache is still warm is measured by the wall clock from the end of the agent's last turn, so time the computer
slept and time across a `/restart` or `ringo --resume` count. Claude's cache is taken to last an hour, as Claude Code
asks for on a subscription, or five minutes (with a cache write at 1.25 instead of 2.0) when `FORCE_PROMPT_CACHING_5M`
or `CLAUDE_CODE_PROMPT_CACHE_TTL=5m` is set. Codex's is taken to last 20 minutes (`CODEX_TTL_S`), because
some turns resumed after 20 to 30 idle minutes missed it. Ringo does not read `promptCacheTtl` from Claude's
settings, and cannot see Claude Code drop to five minutes once a plan's limit is used up.

That life is an assumption, so Ringo corrects it from what Claude and Codex report for the first call of each resumed
turn (the conversation's part only: the fixed base can be in the cache for other reasons). Two early misses, with no
hit after as long a pause between them, shorten it to the longer of the two pauses less 30 seconds, never under five
minutes. One hit after a longer pause than the life in use lengthens it, to at most twice the assumed one. A turn on
another model than the one before, one with under 8,000 carried tokens, or one whose first call reported no cache count
teaches nothing. What was learned is shown by `/context` (`ttl 14m measured`) and dropped after five hours or when the
assumed life changes. It is a fact about the provider and not the conversation, so `/clear` keeps it, and every session
shares it through `cache_ttl.json` in Ringo's state folder; `resume.json` has a copy. This adds no model call.

These controls summarize history as the agent works, including history being re-read from
cache.

The threshold applies to context size, not the accumulated cache-read counter.
Compaction cannot erase tokens already consumed or cap total task usage. It also
has its own token and latency cost, and a large tool result can overshoot the
threshold before the next native compaction boundary. Ringo keeps provider usage
totals across compactions and clears stale context sizes when compaction completes
so a later handoff does not discard the native summary based on its old size.
The effect of these settings on savings and task quality still requires matched task measurements.

The inline **record body** has a hard 60,000 UTF-8 byte budget shared by turns,
file lists, diffs, cut notices, restart separators and saved-record pointers.
The current owner message, handoff envelope, standing instructions and native
agent overhead are outside that text budget. Bytes are not provider tokens.
Older material is omitted first; the full record is kept outside the project for
recovery. Inline changed-file lists show at most 20 names and the omitted count.
A record already supplied whole inline gets no redundant file pointer. A cut
record points at the full file with instructions to recover only needed details
(agy receives the pointer only in read mode).

These bounds add no inference calls. Offline regressions cover 200-turn
histories, large file lists and failure messages, Unicode diffs and 25 repeated
restart carries. They establish bounded prompt text and recovery availability,
not equivalent task quality or savings against standalone agents. Recovering
omitted evidence can still consume tokens; include those reads in comparisons.

## Optimization objective

The current user objective is for Ringo plus its agent to consume fewer total
tokens than the same agent working alone on matched tasks, through more efficient
execution while preserving or improving result quality. No monetary spending cap
has been set for this work. Do not invent a cap or convert tokens into dollar
estimates. If the user later supplies explicit limits, honor them.

Measure total tokens per successfully completed task, including the outer agent,
all Ringo and Council calls, retries, failed attempts and corrections. Keep failed
tasks in the evaluation denominator and report their tokens too. Ringo's internal
CLI counters alone do not measure the whole system: if outer-agent usage is
unavailable, report partial coverage and leave the full comparison unresolved.

Use the same model/version, tasks, tool access and independently fixed quality
criteria in the standalone and Ringo arms. Report task success, quality, elapsed
time and the token breakdown together. Include setup overhead or explicitly
declare how it is amortized. Reduced quality, omitted failures or work shifted
outside the measured process cannot establish an efficiency gain. A saving is
an empirical result to demonstrate, not a property already established here.

Protected evaluator/campaign dollar-based gates and existing accounting records
are unchanged by this reporting clarification. They are not an active monetary
limit for ordinary reviews. A future token-based evaluation gate requires its
own declared protocol; this objective does not start an unbounded campaign.

Example: the preceding runtime publication's two native reviews reported
269,849 uncached input + 17,920 cached input + 0 cache-write + 1,184 output =
**288,953 tokens**. That is reported usage, not a new benchmark score or an
estimate of the outer agent's entire session consumption.

## Optional admission limit and reporting

`review` and `design` accept `--max-tokens N`; `work` specs accept `"max_tokens": N`.
The nonnegative integer limits admission using recorded input, cache-read, cache-write
and output counters across all attempts. In-flight calls may exceed the limit; their
known overshoot is reported. Missing or invalid counters block subsequent calls under
a token limit. This is an admission limit, not a provider-side generation cap.

Private traces retain full failed output and bounded ledger excerpts. `task-report.json`
derives usage and coverage from that ledger, including paid attempts with unknown usage.
Python library callers can opt into feedback/material byte caps and coverage-tracked
review batches; those prompt-bounding options are not exposed by the native CLI yet.
Byte counts do not establish token savings or quality improvements.
