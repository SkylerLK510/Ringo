# Ringo prompt caching and parallel calls: how it works today, and designs

[Project home](../../README.md) · [Documentation](../README.md) · [Research overview](RESEARCH.md)

Prepared for Skyler Kendrick by the Ringo token researcher. Date: 2026-12-20 (ET).
Scope: read-only review of SkylerLK510/Ringo through the built-in GitHub connector. `main` is still at `25d786f4` (2026-12-20 02:13 ET), the same commit as the first pass. Nothing was written to GitHub.
Builds on [docs/research/TOKEN-USAGE-RESEARCH.md](TOKEN-USAGE-RESEARCH.md).
Judging rule (Skyler): improvements are judged by **net cheaper cost**, not raw token count. In Ringo's terms that is cost-weighted usage **W** (`docs/reference/TOKEN-USAGE.md`, "Cost-weighted usage (W) and the ledger"). W weighs cache reads far below uncached input: Codex GPT-6.1 Sol 2.5 vs 50 credits per million; Claude Opus/Sonnet 5.5 0.05× uncached input; cache writes are 2.0× on Claude (`src/harness.py` weight tables).

---

## 1. How Ringo uses prompt caching today

### 1.1 Who controls the cache
- **Pipeline calls go through vendor CLIs.** Claude calls are `claude -p ... --no-session-persistence`, with Ringo's system prompt passed as `--system-prompt-file` (`src/backends.py` `JUDGE_PRESETS`; `src/harness.py` around line 593). Codex calls are `codex exec ... --ephemeral`, with Ringo's system text and message joined and sent on stdin (`src/harness.py` around lines 566–570). Ringo sets **no** `cache_control`, `prompt_cache_key`, breakpoint or TTL anywhere. A search of the downloaded sources and docs found no `prompt_cache_key` or `cache_control`. The only `cache_key` in `cli/src/lib.rs` (around line 583) is a local memo of `claude --version` results, not a prompt cache.
- **The `openai-plan` review backend calls the OpenAI Responses API directly** (`src/siwc.py` `build_responses_payload`): `store: false`, `stream: true`, the system text in `instructions`, and the message as a user item. It sends no `prompt_cache_key`, `prompt_cache_options`, breakpoint or prewarm. It does read `input_tokens_details.cached_tokens` into `cache_read`. This is the one path where Ringo could set cache parameters itself.
- **So, plainly:** for the CLI-backed paths, the vendor CLIs and providers decide caching. Ringo can still control (a) **what** is shared and in what order, (b) **when** calls start relative to each other (warm-up and staggering), (c) **which process or thread** a turn uses, (d) **whether** a conversation is resumed or started fresh, and (e) **how** cache outcomes are measured.
- The harness says the same: "Cache hits depend on provider settings and prefix length; plain CLIs may prepend call-specific context." (`src/harness.py` docstring). `docs/reference/HARNESS.md` "Cost": "Actual cache hits depend on the backend and provider; plain CLIs can add changing context ahead of stdin, so shared-prefix savings are not guaranteed."

### 1.2 Review and design plans: shared prefix plus warm-up gate
- `src/harness.py` `run_plan`: the system prompt is `Evaluation scope` (only when set) + `plan['role']` + the fenced MATERIAL. "Deterministic data framing preserves cacheability" (`fence`, which tags data with its SHA-256). Pass instructions and earlier replies go in the message. So every pass of one run shares the same system prefix, and `system_sha256` is recorded per call.
- `src/pipelines.py` `waves()`: "Passes grouped into waves: the first pass alone (it writes the cache), then each set whose inputs are ready."
- **Warm-up gate per (backend, model):** `one()` keys a gate by `(spec_for(p)['name'], p.get('model'))`. The first call for a key runs; later calls wait on `gate.wait()` until it finishes (`finally: gate.set()`). The Rust mirror is `cli/src/rt/harness.rs` around lines 2447–2498.
- **Parallelism:** waves with more than one pass run on a thread pool; batched checker messages run in parallel with `min(8, len(messages))` workers. **Under a dollar or token cap (`max_cost`/`max_tokens`), calls run one at a time** (`src/harness.py` `step()` and the wave loop).
- Built-in plans are single-pass: `plans/review.json`, `plans/design.json`, `plans/review-doc.json` each have one pass. The warm-up and parallel waves matter for multi-pass plans (several readers plus a checker) and for checker batches.
- A checker backend can differ from the main backend (`--checker-backend`). It gets its own gate key, so its first call warms separately.
- Evaluations deliberately prevent cache sharing: "Evaluation gives each review slot its own opaque prefix to measure fresh-material cost, avoiding cache sharing between arms or prior experiments." (`docs/reference/HARNESS.md`). Any caching experiment must account for this.

### 1.3 `work` pipeline: prefix ordering, and fan-out without a warm-up
- `src/workflow.py` `text_message`: "Immutable sections (brief, source material, plan, part, read-only fixtures) precede changing files and feedback for prefix caching." The JSON protocol orders brief, material, fixtures, files, feedback.
- **Candidates (opt-in, 1–4):** "round 1 draws k independent candidates from the same input", sent with the **same** writer prompt and message, **in parallel**, with no warm-up call first (`src/workflow.py` around lines 1312–1319; Rust `cli/src/rt/workflow.rs` around 3673–3688). They are serialized only under a cost or token cap.
- **Builders (opt-in, needs a planner):** one writer call per plan part, in parallel. Each part's message differs from the PLAN section onward, because "a part's builder gets its own part instead" of the whole plan (`plan_text`), and adds a YOUR PART section. So builders share only brief and source material as a prefix.
- Rounds after round 1 are sequential (one writer per round). The default `work` review is one call.

### 1.4 Shell: resumed threads, fresh starts, revision 5
- A follow-up re-sends the conversation, and each call within a turn re-reads what came before. The owner's ledger for 2026-11-14: "418M tokens over 292 jobs, 96% of it cache reads" (`docs/reference/SHELL.md` around lines 794–803).
- **Warm processes** (`cli/src/warm.rs`): one persistent `claude` (`--input-format stream-json`) or `codex app-server` process per session, kept to cut time to first token on later turns. A launch fingerprint restarts the process on any change of program, folder, arguments or environment. "Turns that can ask another agent stay cold." `recycle()` tears down warm Claude sessions on `/compact`, `/clear`, model switches or fresh-start handoffs. This is process reuse. It is not documented as prompt-cache reuse.
- **Claude system-prompt snapshot:** Claude Code keeps the system prompt recorded on a conversation's first turn. On resumed turns the shell passes `--system-prompt-snapshot off` to Claude Code 2.1.257 or later, so edits to instruction files take effect. One live check: unedited, the rebuilt prompt was read from cache (3,324 read, 25 written); edited with the flag, it wrote 1,726 tokens again (`docs/reference/SHELL.md` around lines 770–774).
- **Stable tool list:** the `ringo_ctx` MCP tools are fixed for the life of the process, "tool definitions sit at the front of the prompt, so a tool list that changed partway through a conversation ... would throw away the cached prefix and re-bill the whole context" (`cli/src/lib.rs` `context_mcp_enabled`). The ask tool costs Claude its safe mode, and the tool set changes which prefix is cached.
- **Rules in the cached prefix:** `rules.md` and `/env use` go into the cached system/developer prefix (Claude `--append-system-prompt-file`, Codex `developerInstructions`) (`cli/src/base_prompt.rs`).
- **Adaptive fresh start, revision 5** (`cli/src/context_policy.rs`; `docs/reference/SHELL.md` around lines 850–885):
  - Revision 4 counted tokens, not price. In the 2026-12-09 runs it used 32% fewer Codex tokens than native compaction but cost 14% more at list prices, "because a carried token was a cache read at a tenth or a twentieth of the price and a fresh start sent its base and record at full price."
  - Revision 5 adds `warm_margin`: over `HORIZON_CALLS = 5` calls, it compares resuming (`5 r f`) with a fresh start. A fresh start pays the base less its cached share, the record, and the re-read share, then cached reads of the smaller context.
  - Prices: Codex `r` 0.05, `w` 1.0, `base_kept_percent` 0 ("a fresh Codex thread also read none of its 14k base from cache (each thread is cached apart)"). Claude `r` 0.05, `w` 2.0, `base_kept_percent` 70 ("about 6.8k of its 9.7k").
  - Assumed cache lifetimes: Claude 3600 s, Codex 1800 s ("not documented by the provider"), local 300 s. A cache counts as cold when idle time exceeds the lifetime.
  - Revision 5 has no live measurement (PR #156: "No live runs").

### 1.5 Do fresh `codex exec` calls get cache hits?
- `docs/research/EXPERIMENTS.md` §2 (study of 2026-10-27): "**No caching across calls.** A fresh `codex exec` call gets no cache hits from an earlier call."
- `cli/src/context_policy.rs`: a fresh Codex thread read none of its 14k base from cache, "each thread is cached apart".
- **Committed evidence adds nuance.** `docs/evaluation/improvements/2026-10-26-lean-codex/calls.json` holds fresh `codex exec` calls:

  | call | arm | time (UTC) | input | cached input |
  |---|---|---|---:|---:|
  | pilot-writer | before | 19:15:18 | 12,617 | 0 |
  | pilot-judge | before | 19:15:36 | 16,104 | 3,840 |
  | repeat-judge | before | 20:06:23 | 16,104 | 3,840 |
  | lean-writer | after | 20:17:11 | 2,479 | 0 |
  | lean-judge | after | 20:16:33 | 5,969 | 0 |

  The improvement log notes that the repeated judge input "reported 16,104 input tokens, the same as the first call". The judge's 3,840 cached tokens appear even on the first judge call, so they may be a prefix cached within or across calls; the evidence does not say which. The lean calls report 0.
- **Conclusion:** cross-call cache reuse for Ringo's fresh Codex pipeline calls is **not established**. The repo's own summary says there is none, and the committed samples are mixed. It needs a direct measurement (see §3).
- `docs/research/EXPERIMENTS.md` §10, shared-primer session forking: "`codex exec fork --ephemeral` reuses the parent's cache routing (Codex CLI 0.164.0); cached input costs 0.05× (estimated 27–34% fewer credits, not measured)." It was "Not adopted: it adds tokens", under the raw-token adoption rule. Under Skyler's net-cost rule this rejection deserves a re-test.

### 1.6 Cache fields in usage records
- Shell `usage.jsonl`: `input`, `cache_read`, `cache_write`, `output` (written only when usage is known), plus `ttft_ms`, `cli_version`, `native_compactions`, `decision_id`, the `ctx_*` context split, and optional `optimization_telemetry` (`cli/src/lib.rs` around lines 4630–4675; `cli/src/usage_ledger.rs`). Codex's cached input is split out of raw input (`docs/reference/TOKEN-USAGE.md`).
- Pipeline trace records carry per-call `usage`, `system_sha256`, `message_sha256`, `backend`, `model`, `effort`, `started` and `seconds` (`src/harness.py` `attempts()`). `started` and `seconds` let an analysis see which calls overlapped.
- `src/ledger.py report` groups by agent, surface, model and window, and reports T and W.

### 1.7 Where parallelism exists
| Place | Parallel calls | Shared prefix? | Warm-up first? |
|---|---|---|---|
| Review plan waves (`src/harness.py`, `src/pipelines.py`) | passes whose inputs are ready | yes, the system prompt with role + material | yes: first pass alone, and first call per (backend, model) |
| Batched checker (`src/harness.py` `step()`) | up to 8 batch calls | yes, same system prompt | yes, through the same per-(backend, model) gate |
| `work` candidates (`src/workflow.py`) | 2–4 identical writer calls | yes, identical messages | **no** |
| `work` builders (`src/workflow.py`) | up to 4 part writers | partly: brief + source material | **no** |
| Under `max_cost`/`max_tokens` | none, serialized | — | — |
| Study runner `--jobs` (`docs/research/AGCL.md`) | concurrent task runs; "about six concurrent runs is where we hit usage limits" on a Codex ChatGPT plan | tasks differ | no |
| Shell: several agents at once, `@all`, copies (`docs/reference/SHELL.md`) | one turn per agent, each in its own copy | agents differ; same task text | no |
| Shell: `ask_agent` | the asked agent's turn runs while the asker waits | different agent and conversation | no |
| Subagents (Claude Task, Codex spawned agents) | inside the vendor CLI | vendor-controlled | vendor-controlled |

---

## 2. Provider facts that the designs depend on (checked this pass)

**Anthropic prompt caching**, https://platform.claude.com/docs/en/build-with-claude/prompt-caching
- "A cache entry becomes available only after the first response starts. To get cache hits on parallel requests, wait for the first response before you send the rest."
- Minimum cacheable prompt length: 512 tokens (Fable 5.x, Mythos 5.x, Opus 5.5, Opus 5, Sonnet 5.5, Haiku 5.5); 1,024 (Opus 4.8, Sonnet 5, Sonnet 4.6); 2,048 (Opus 4.7); 4,096 (Opus 4.6, Opus 4.5, Haiku 4.5). Below the minimum, nothing is cached and no error is returned.
- Lifetime: 5 minutes by default, or 1 hour. It is refreshed at no extra cost on use, and measured from the start of the request.
- Prices: reads 0.1× base input (0.05× on Opus/Sonnet 5.5, 0.025× on Fable/Mythos 5.1–5.2); writes 1.25× (5-minute) or 2× (1-hour).
- Changing tool definitions invalidates the whole cache. Changing thinking or effort settings can invalidate caches.
- Pre-warming: `max_tokens: 0` loads the prefix before real requests. Put the breakpoint on the last shared block, and use the same thinking and effort settings as the follow-ups.

**Anthropic Message Batches**, https://platform.claude.com/docs/en/build-with-claude/batch-processing
- "50 percent discount". Caching in batches is "best-effort" because requests "can be processed concurrently and in any order". The docs suggest the 1-hour cache for batches.

**OpenAI prompt caching**, https://developers.openai.com/api/docs/guides/prompt-caching
- "Pay the model's reduced cached-input rate for reused tokens, discounted up to 95%."
- Minimum cacheable length: 1,024 tokens for GPT-5.6 and later; varies for earlier models.
- GPT-5.6 and later: writes cost 1.25× for the default 30-minute lifetime, or 2.5× for a 12-hour minimum lifetime in the Responses API.
- "Cached states live on individual machines, where traffic above 15 requests per minute can lead to overflow routing." On models before GPT-5.6, a stable `prompt_cache_key` helps route related requests together. "On GPT-5.6 and later, OpenAI handles cache routing automatically; the key is not needed."
- Explicit breakpoints: "A shared prefix is not always a cached prefix." With implicit-only caching, a request that shares a prefix but has a different suffix may not reuse it. The fix is an explicit breakpoint after the static content.
- Prewarm: `prompt_cache_options.prewarm: true` prepares the cache without generating output, billed at the cache-write rate.
- Ordering: "Put stable developer instructions and shared reference material first."
- Compaction "may reuse less of the previous cache".
- "Agents API model calls use the same prompt-caching behavior as the Responses API ... maintaining a session doesn't guarantee a cache hit."

---

## 3. Separate observed hits from the effect of warming

Existing traces can describe usage. They cannot establish which call populated a cache.

1. Group pipeline calls by backend, model, effort, prefix, position and overlap using `started` and `seconds`. Report the share of input served from cache as `cache_read / (input + cache_read + cache_write)` only for complete, non-overlapping counts and a positive denominator. Report missing coverage separately.
2. Break out first-round candidates and builders. In shell records join decisions to usage by `decision_id` and separate fresh starts from resumes and warm from idle cohorts.
3. To test causality, pair tasks with the gate on and off in randomized order. Use a fresh, equally long prefix per arm, shared within the arm. Include a different-prefix control of matched length. Record the first request as a cold baseline only when supported by telemetry. Two identical calls may hit a common provider prefix or reuse tokens within a call.
4. Hold model, effort, task content and concurrency limits fixed. Report paired differences in total W, raw tokens, latency and hidden-check pass rate with uncertainty over tasks. Include the first call and any prewarm. Do not combine Codex credits with Claude weighted tokens or compare Claude weights across models.

Live trials require separate authorization. Where writes, billing units or cold starts cannot be identified, explicitly mark the corresponding comparison unknown.

---

## 4. Designs

Ranked by expected net-cost value and fit with what exists. No savings figures are claimed; none has been measured.

### D1 (recommended). Extend the existing warm-then-fan-out gate to every parallel group that shares a prefix, and measure it per backend
- **Where:** `work` candidates (`src/workflow.py` around 1312, `cli/src/rt/workflow.rs` around 3687) and builders (around 1305 / 3652). Optionally the study runner's concurrent runs when they share material. Review waves and checker batches already have the gate (`src/harness.py` `one()`).
- **Design:** reuse the review-plan pattern. Run the first call of a parallel group alone, wait for it to finish, then launch the rest. Key the gate by (backend, model), as reviews do. Keep the current behaviour of serializing under a cost or token cap. For builders, the shared prefix is only brief + source material, so the gate helps only if that prefix is long enough to be cached.
- **Net cost:** lower W when the later calls read the shared prefix from cache, minus nothing extra if the first call had to run anyway. Anthropic documents that parallel requests miss the cache unless the first response has started. If Codex fresh calls really share no cache (§1.5), the gate does nothing for Codex and only adds waiting, so it should be enabled only after a controlled trial shows a net benefit.
- **Wall-clock:** adds roughly the first call's duration before the rest start. For candidates, that is one writer call of added latency in exchange for cheaper siblings.
- **Risks:** no gain where the provider does not share caches across fresh calls; wasted latency in that case; a prefix below the provider minimum is never cached (Anthropic 512–4,096 tokens by model; OpenAI 1,024 for GPT-5.6+). Quality should be unchanged because prompts are byte-identical.
- **Evaluate:** paired runs, gate off vs on, same tasks, model and effort. Compare W per task, `cache_read` share of the later calls, wall-clock per task, and hidden-check pass rate. Use `src/ledger.py task-usage` with coverage flags, and bootstrap over tasks as in `docs/evaluation/HANDOFF-BENCH.md`.

### D2. Keep prefixes stable and put shared content first, across calls, turns and agents
- **Where:** shell base prefix (`cli/src/base_prompt.rs`), tool lists (`cli/src/lib.rs`), handoff records, `work` messages (`text_message` already orders immutable sections first), review system prompt.
- **Design:** audit every place where per-turn or per-call values (timestamps, job ids, counters, mode text) could land ahead of shared content. Keep tool sets constant within a conversation, as the context MCP flag already does. Keep the handoff record deterministic, which it already is. Avoid optional blocks that appear only on some turns.
- **Net cost:** protects existing cache reads, which are 96% of the owner's shell ledger tokens. It prevents regressions rather than adding savings. OpenAI: "Put stable developer instructions and shared reference material first ... place those [dynamic contents] at the end."
- **Wall-clock:** neutral or slightly better, since cache hits reduce prefill.
- **Risks:** low. Byte-stability constraints can conflict with features that add per-turn context.
- **Evaluate:** offline, diff the rendered prefixes of consecutive turns or calls in recorded traces for byte differences before the shared part ends. Online, watch the `cache_read` share and W per turn in `usage.jsonl`, and use `ledger.py base` to catch CLI upgrades that change the base.

### D3. Price cache effects in fresh-start and handoff decisions, and verify revision 5 live
- **Where:** `cli/src/context_policy.rs` (revision 5), handoff records.
- **Design:** revision 5 already prices cache warmth for a single thread. Extend the same price view to handoffs between agents (`/handoff @AGENT`, `ask_agent` replies), where the receiving agent starts cold on that content. Replace the assumed cache lifetimes (Codex 1800 s, Claude 3600 s) with lifetimes estimated from the ledger: the `cache_read` share of the first call after idle gaps of different lengths.
- **Net cost:** avoids fresh starts that trade cheap cached reads for full-price rebuilds, the revision-4 failure. Better lifetime estimates reduce wrong warm/cold calls.
- **Wall-clock:** fresh starts can add re-orientation reads. Not measured.
- **Risks:** lifetime estimates vary by provider and plan. Quality risk if a fresh record drops needed context; HandoffBench tests this.
- **Evaluate:** the protocol in `docs/architecture/CONTEXT-COMPACTION.md` (adaptive vs `RINGO_CONTEXT=off`), with warm and post-idle cohorts separate, scoring W, T, retention and hidden checks. HandoffBench for record quality.

### D4. Use direct-API cache controls on the `openai-plan` backend
- **Where:** `src/siwc.py` `build_responses_payload`.
- **Design:** on GPT-5.6 and later, put an explicit breakpoint after the shared system/material prefix, so calls with different messages can reuse it ("A shared prefix is not always a cached prefix"). Optionally prewarm the prefix before a parallel wave. `prompt_cache_key` is not needed for routing on GPT-5.6+, only for separate accounting.
- **Net cost:** more cache reads on repeated prefixes. Explicit-only mode avoids write charges for changing suffixes. A 12-hour lifetime costs 2.5× on writes, which pays only if the prefix is reused across long gaps.
- **Wall-clock:** prewarming can cut time to first token on the following calls (OpenAI docs).
- **Risks:** this backend is new (#189). Whether the Sign-in-with-ChatGPT endpoint accepts these parameters is unverified. Added parameters must not change outputs in ways that hurt review quality.
- **Measurement prerequisite.** At the reviewed commit, [the subscription parser](../../src/siwc.py) sets `cache_write` to zero and subtracts only cached reads. A synthetic response with 12,000 input, 4,000 reads and 7,000 writes therefore reports 8,000 ordinary input and zero writes. The [API accounting example](https://developers.openai.com/api/docs/guides/prompt-caching) separates 1,000 ordinary tokens, 4,000 reads and 7,000 writes. This example does not establish what the subscription endpoint reports.
- **Evaluate** only after verifying endpoint support, capturing write counts by lifetime and validating the corresponding plan weights. Keep unsupported metrics unknown. Compare identical review material with and without breakpoints, including prewarm costs and findings agreement.

### D5. Re-test shared-primer session forking for Codex under the net-cost rule
- **Where:** Codex pipeline calls (`src/backends.py`, `src/harness.py`).
- **Design:** a seed call writes the shared brief or material; later calls fork from it so they read it from cache. The repo recorded that `codex exec fork --ephemeral` reuses the parent's cache routing (Codex CLI 0.164.0).
- **Net cost:** the repo estimated 27–34% fewer credits, not measured. It was rejected because it adds tokens (a separate seed adds about 10k tokens per memo run). Under a net-cost rule, added cached tokens can still be cheaper.
- **Wall-clock:** a seed adds one call before the others.
- **Risks:** using the writer as the seed adds the writer's transcript to the reviewer's context, which can change reviewer behaviour. CLI-version dependence. Codex threads are "cached apart", so this may be the only way to share across fresh Codex calls.
- **Evaluate:** paired runs on memo and code tasks, scoring W first, then T, quality and wall-clock.

### D6. Parallel agents in the shell: share stable prefixes, not conversations
- **Where:** `@all` / several agents at once, `ask_agent`, subagents.
- **Design:** when several agents of the same vendor start on the same task, give them identical stable prefixes (same rules, same task text first). Do not add per-agent markers ahead of shared content. Keep each agent's conversation separate, as copies already do.
- **Net cost:** Claude shares about 70% of its base across sessions (`context_policy.rs`), so stable prefixes can be read from cache by sibling sessions. Codex threads are cached apart, so siblings gain little unless D5 works.
- **Wall-clock:** neutral.
- **Risks:** prefix changes that alter agent behaviour. Cross-vendor prefixes differ anyway.
- **Evaluate:** `usage.jsonl` `cache_read` on the first call of each sibling turn (`ctx_first_base`), and W per task.

### D7. Batch APIs for offline studies only
- **Where:** evaluation and study runners (`scripts/evalplus_study.py`, HandoffBench), not interactive turns.
- **Design:** Anthropic batches cost 50% less, but cache hits are best-effort and results are delayed.
- **Net cost:** possibly lower for throughput-oriented offline runs. Unmeasured in Ringo. `docs/reference/TOKEN-USAGE.md` says "there is no batch path yet".
- **Risks:** latency, best-effort caching, and subscription CLIs may not expose batch APIs.
- **Evaluate:** only if offline study cost becomes a concern.

### Not controllable by Ringo
- Cache routing, TTLs and breakpoint placement inside Claude Code and Codex CLI turns. Ringo can only shape inputs, timing and process/thread choice, and read the reported `cache_read`/`cache_write`.

---

## 5. Recommended order
1. Step zero measurement (§3), especially whether fresh Codex calls share cache at all.
2. D1, warm-then-fan-out for candidates and builders, only where the paired experiment shows savings without unacceptable quality or latency changes.
3. D2, prefix-stability audit, as protection.
4. D3, live check of revision 5 and ledger-estimated cache lifetimes.
5. D4 and D5 as targeted experiments; D6 alongside D2; D7 only for offline studies.

Report W alongside T, wall-clock and quality. A cost-only win remains a research result under the published adoption rule.

## Decision recorded (2026-12-20)

On 2026-12-20 Skyler said token improvements should be judged by net cheaper cost, not raw token count.

The current adoption rule in [EXPERIMENTS.md](EXPERIMENTS.md) still says: "a change is adopted only if it uses no more tokens than what it replaces. Cheaper credits do not justify more tokens." That published rule is unchanged. This note records the tension between the dated decision and the current adoption rule. The judging rule at the top of this note is the same decision.
