# Ringo token usage: first-pass research notes

[Project home](../../README.md) · [Documentation](../README.md) · [Research overview](RESEARCH.md)

Prepared for Skyler Kendrick by the Ringo token researcher. Date: 2026-12-20 (ET).
Scope: read-only review of GitHub repo SkylerLK510/Ringo through the built-in GitHub connector. Nothing was written to GitHub and the repo was not cloned.
Repo state reviewed: default branch `main`, HEAD `25d786f4` ("gate_context: walk history until the small commits and merge are found (#202)", 2026-12-20 02:13 ET). Public repo, Rust + Python, 334 files.
Access: no problems. Every read call succeeded.

Conventions: file paths are relative to the repo root. PR numbers link to https://github.com/SkylerLK510/Ringo/pull/N. "Not measured" means the repo says so or gives no measurement.

---

## 1. What Ringo is (from the repo)

- README.md: "Ringo brings Claude Code, Codex and other coding agents into one terminal workspace." It supports handoffs between agents, shows token usage, and runs "repeatable review, design, work and research jobs from a script". `ringo check` runs the owner's checks, has another vendor review the change, and prints a receipt whose verdict is decided in code.
- AGENTS.md: "Ringo owns model execution, accounting, bounded artifact work, evaluation and improvement. The separate Design Council owns scoring and decision gates." There is no call cap; calls are bounded by the plan structure, and new call paths must be bounded and pinned in a test.
- ROADMAP.md, "Measure more than small coding tasks": "Existing studies found token savings on specific workloads. Some reached a quality ceiling; some refinements failed on a different benchmark." It asks for repository-level tasks and for comparing "the complete task against the same standalone agent: include retries, reviews, cached input and failed attempts".
- optimization objective (docs/reference/TOKEN-USAGE.md, "Optimization objective"): Ringo plus its agent should use fewer total tokens than the same agent alone on matched tasks, at the same or better quality. No monetary cap is set.
- adoption rule (docs/research/EXPERIMENTS.md, top): "a change is adopted only if it uses no more tokens than what it replaces. Cheaper credits do not justify more tokens." **Tension:** elsewhere the same docs say raw tokens (T) and cost-weighted usage (W) "can disagree" and "Reporting T alone could pass a change that costs more plan quota" (docs/reference/TOKEN-USAGE.md, "Cost-weighted usage (W) and the ledger"). The revision-4 compaction result is the example. Worth raising with Skyler: should adoption be gated on W as well as T?

## 2. Where tokens are spent

### 2.1 Shell (interactive turns with Claude Code, Codex, agy, and the experimental local @ollama agent)
- The agent CLI's own fixed base is paid on every call. docs/reference/TOKEN-USAGE.md, "Codex call overhead": Codex 0.170.0 with the shell's earlier flags read 13,793 input tokens on one trivial turn. With the skills list and question tool turned off it read 12,893 (900 fewer). Earlier, codex-cli 0.164 added "about 52 KB per request and roughly ten thousand input tokens" per call.
- Conversation carry: a resumed turn re-sends the conversation so far. docs/architecture/CONTEXT-COMPACTION.md (historical section): after a one-word exchange, the follow-up cost Codex 18.0k tokens against 16.8k for the first turn, and Claude Code 16.6k against 16.5k.
- Output tokens: PR #156 review notes say "Output is the largest cost share (36-37% of native cost)". EXPERIMENTS.md §2: "Output tokens are the cost. They cost 5× uncached input and 100× cached input." Also: "The agent's tokens were mostly re-reads. 84% were cached re-reads of its own session." And "No caching across calls. A fresh `codex exec` call gets no cache hits from an earlier call."
- Handoff records: when a thread starts fresh, Ringo sends a deterministic record (owner words, reply excerpts, step heads, changed/read files, diff) under a 60,000-byte inline budget (docs/reference/SHELL.md, around "One conversation and a fresh start"; docs/reference/TOKEN-USAGE.md, "Long conversations"). In two real 11-turn sessions, step echoes were 71–75% of the record's characters; bounding them "took about a fifth off the record uncut" (docs/reference/SHELL.md).
- Cross-agent asks: `ask_agent` lets a turn ask another agent up to 3 times, so one owner message costs at most its own turn plus three more (docs/reference/SHELL.md, "An agent asks another"). The ask tool costs Codex "13,394 tokens a trivial turn against 13,375 without it". For Claude it costs safe mode: "10,655 tokens a trivial turn against 10,069". `{#N}` relays job N's reply and change to another agent.
- Subagents: the shell shows one usage row per subagent (Claude Code Task subagents, Codex spawned agents) (docs/reference/SHELL.md). Example in SHELL.md: agy starting a subagent ended its turn waiting; told to use its own read tools, it used 183,863 tokens against 32,687 (one run each).
- Experimental local worker (`cli/src/local_agent.rs`): folds large tool outputs, pre-inlines up to 2 small named files (capped at 1/4 of the window, max 16 KiB), and has an opt-in answer-only route (#174, fixed by #180). No live benchmark is reported for it.

### 2.2 Pipelines (review, design, work, check, research)
- `work` (`src/workflow.py`): each round is one writer call. Failed checks go straight to writer feedback. The first candidate that passes every check gets one review. At most `max_rounds + 1` calls, plus one retry of a failed review reply. The Design Council is opt-in through a council bridge. Opt-in extras: `candidates`, `protocol_repair`, `spec_tests`, `planner`, `builders`.
- Review plans (`src/pipelines.py`): "Every pass sees the same shared material (in the system prompt, so it is cached); its message holds only its instruction and the replies it lists. The first pass runs alone to write the cache, then each wave of passes whose inputs are ready runs in parallel". A pass may name `model` ("a cheaper one for checker batches").
- Review material (`src/context.py`, `cli/src/rt/context.rs`): docs/architecture/CONTEXT-COMPACTION.md measured 115 review materials offline. The median was 283 KB, "about 70k tokens per review call". Changed files sent whole were 55.9% of bytes, unchanged context 25.1%, the diff 13.7%. "About 70% of the changed-file text is more than 15 lines from any edit."
- `ringo check`: one review call plus at most one retry, and none when a check fails (docs/reference/CLI.md). The post-turn gate (`/check auto on`) runs checks only, with 0 model calls. The cross-vendor review is a separate opt-in, `/check auto review`, bounded by `--timeout 300 --max-cost 0.5` (PR #201).
- Prompts: `prompts/*.md` (work, review, check, design, grade, research, …). These are short role contracts.

### 2.3 Measurement and logging (what exists)
- Shell usage log `usage.jsonl`, now handled by `cli/src/usage_ledger.rs`. Fields include uncached/cache-read/cache-write/output, calls, and the context split `ctx_base`, `ctx_fixed`, `ctx_carry`, `ctx_growth`, plus `ctx_first_base`, `cli_version` and limit hits (docs/reference/TOKEN-USAGE.md).
- Cost-weighted usage W: price tables per provider/model in `src/harness.py` and `cli/src/rt/harness.rs`. W is in credits or weighted tokens, never dollars, and is unknown when the model isn't in the table.
- Offline ledger `src/ledger.py`: `report`, `attribute`, `base --max-rise` (detects a CLI upgrade that quietly grew the fixed base), and `task-usage` (usage per verified result, with coverage flags; `comparison_ready`).
- Handoff decisions journal `decisions.jsonl` per job (`cli/src/decision_ledger.rs`): planned and final rows, observation only (docs/reference/TOKEN-USAGE.md, "Handoff decisions").
- Pipeline traces `trace/trace.jsonl` and `task-report.json`. `skills/ringo-harness/references/accounting.md`: "A whole-task count includes the outer agent, Ringo and Council calls, retries, failures and corrections; Ringo's own counts alone are partial system coverage."
- Gateway activation telemetry `cli/src/gateway/telemetry.rs`, with price-weighted `priced_input_permille` (PR #181).
- Receipts from `ringo check` carry review usage and cost, and `/stats` summarises them (`cli/src/receipt_routing.rs`).
- Improvement log `docs/evaluation/IMPROVEMENT-LOG.md` is generated from hash-pinned evidence. It holds one token entry: "Lean Codex calls" (#8).
- Gap (ROADMAP.md): "Provider-reported usage remains traceable through running turns, subagents and compaction; missing counts stay visible" is still listed as open work.

## 3. Token-saving mechanisms already in the repo

| Mechanism | Where | Default? | Evidence in repo |
|---|---|---|---|
| Lean Codex pipeline calls: drop the Codex agent prompt, tool schemas and skills blocks | improvement log #8; docs/reference/TOKEN-USAGE.md "Codex call overhead" | yes (preset) | writer input 12,617 → 2,479 (−80.4%); judge 16,104 → 5,969 (−62.9%). Quality: one spot check only |
| Shell turns disable Codex skills list and question tool | docs/reference/TOKEN-USAGE.md; SHELL.md | yes | 13,793 → 12,893 on one trivial turn |
| Claude safe mode (drops CLAUDE.md, skills, plugins, hooks, MCP) unless a connector or peer is named | docs/reference/SHELL.md | yes | 10,069 vs 10,655 trivial-turn tokens cited for the ask-tool case |
| Deny Claude tools whose schemas are sent in full and never needed | SHELL.md ~line 587 | yes | no token figure found |
| Adaptive between-turn fresh start from a deterministic record, revision 5 price test | `cli/src/context_policy.rs`; SHELL.md; PR #156 | yes (adaptive) | rev 4 live: −32% Codex tokens but +14% list cost; rev 5 only replayed offline, no live run |
| Native compaction replaced by Ringo's record in adaptive/static | TOKEN-USAGE.md "Long conversations" | yes | "effect … still requires matched task measurements" |
| Record bounds: 60k-byte inline record, step heads to 160 chars, repeated steps folded "(3 times)", files-read line, owner-word excerpts | SHELL.md; CONTEXT-COMPACTION.md | yes | step bounds ~1/5 off record where echoes dominated; HandoffBench offline: owner-rule probes surviving 12 → 20 of 31 after #150 |
| Content-addressed evidence store and Tier-0 folding of tool outputs >80 lines or >4 KiB into head/tail preview + pointer; `ringo_hydrate` | `cli/src/session_evidence.rs`; PR #158 | **local @ollama only by default**; Claude/Codex get the `ringo_ctx` tools only with `RINGO_CONTEXT_MCP=1` (docs/reference/LOCAL-WORKER.md; `cli/src/lib.rs` `context_mcp_enabled`) | no token measurement found |
| Epoch brief (`<ringo_epoch_brief>`) | `cli/src/state_ledger.rs`; `lib.rs` `epoch_brief_enabled` | local worker always; Claude/Codex only with `RINGO_EPOCH_BRIEF=1`, "until the handoff bench shows it helps" | not measured |
| Stable tool list for cache: context MCP fixed per process "so a tool list that changed partway through a conversation … would throw away the cached prefix" | `cli/src/lib.rs` | yes | design rationale, no measurement |
| Review material windowing (`auto`/`windowed`) | CONTEXT-COMPACTION.md; CLI.md | `auto` | offline bytes: 80 commits, full 33,257,150 → windowed 10,937,948 bytes. Recall untested |
| Compact review context (drop duplicate file bodies, dependency-aware windows) | PR #164; CLI.md | opt-in (`--context-mode compact`); #181 restored `auto` as default | offline o200k fixture tokens 93,962 → 57,294; recall not measured |
| Gateway `select_read`, `if_none_match` validators, de-duplicated search pages | `cli/src/gateway*.rs`; PR #164 | opt-in | offline fixture tokens: discovery 320 → 179; unchanged task read 930 → 185; 48-hit search 6,285 → 3,321 |
| Host gateway orchestrator pre-delivers up to 3 evidence excerpts (≤6,144 bytes total), never re-sending evidence already delivered | `cli/src/gateway/orchestrator.rs` | opt-in `RINGO_GATEWAY_ORCHESTRATOR=1`, "unmeasured" | none |
| Pipeline prefix caching: shared material in system prompt, first pass alone to warm cache | `src/pipelines.py` | yes | design; no measurement found |
| `work` edit replies (search/replace) instead of whole files to save output tokens | docs/reference/COUNCIL-WORKFLOW.md | yes | no separate measurement |
| Stop on repeated candidate; failed checks skip review | `src/workflow.py` | yes | — |
| Council opt-in only | EXPERIMENTS.md §1; COUNCIL-WORKFLOW.md | yes | see claim 5 |
| Effort: low effort by default in studies | EXPERIMENTS.md §3, §10 | — | RH 2.38 vs RL 1.49 credits, same quality |
| Admission token limits `--max-tokens` / `"max_tokens"` | TOKEN-USAGE.md | opt-in | — |
| `ringo.py wait` instead of model-side polling | AGENTS.md | — | avoids polling turns |
| Receipt-based routing `@auto`, needs ≥20 receipts in this repo | `cli/src/receipt_routing.rs`; PRs #190, #198 | opt-in | no quality/cost result found |
| Warm processes reaped after idle TTL (CPU/RAM, not tokens) | docs/architecture/IDLE-EFFICIENCY.md | yes | — |

## 4. Checking the claims passed along by Ringo Research

| # | Claim | Verdict | Source |
|---|---|---|---|
| 1 | Checked `work` pipeline tied standalone Codex on HumanEval+ (147 vs 148 of 154), 3,500 vs 50,325 tokens/task | **Confirmed.** Nuance: Ringo used 14.4× fewer tokens but only 2.2× fewer credits (0.235 vs 0.513), because 87% of the agent's tokens were cached input. "Quality is a tie"; a quality win needs harder tasks. | docs/research/EXPERIMENTS.md §7; docs/research/AGCL.md results table; docs/research/RESEARCH.md |
| 2 | Earlier compaction revision used 32% fewer Codex tokens than Codex's own compaction but cost 14% more, because cached reads are cheap; revision 5 (#156) prices a fresh start before taking it | **Confirmed, with detail.** This was cost-model revision 4, ringo-bench 2026-12-09, all three repeats; also +34% plan credits. Claude: −40% tokens, −2% cost (+13% at plan weights). "Native compaction never fired." Revision 5 (merged 2026-12-17 13:10 ET) adds a price test while the cache is warm and the thread is under `handoff_at`. Revision 5 has **no live runs** ("No live runs (nothing spent)"). Its offline replay estimates native cost with no pauses, and 23% (Codex) / 32% (Claude) under native with three pauses past cache life. | PR #156 body; docs/reference/SHELL.md ~lines 867–878; docs/reference/TOKEN-USAGE.md "Long conversations" |
| 3 | Deterministic streaming compaction (#158) stores large tool outputs once by content hash and replaces them with a preview plus a pointer | **Confirmed as implemented, but limited in scope.** `cli/src/session_evidence.rs`: SHA-256 `ev:<12-hex>` store; outputs >80 lines or >4 KiB become a 12-line head + 12-line tail preview + pointer; `ringo_hydrate` capped at 120 lines/call. On main it runs on the local @ollama worker's tool results. Claude and Codex get the `ringo_ctx` tools only with `RINGO_CONTEXT_MCP=1`. No token saving is measured. | PR #158; `cli/src/session_evidence.rs` lines 1–25, 158–170; `cli/src/local_agent.rs` 2560, 2673; docs/reference/LOCAL-WORKER.md line 174 |
| 4 | AGCL's first learned stopping rule would have saved 53% of tokens, but its harm bound was 2.9%, over the 2% bar, so it was rejected | **Confirmed, with wording caveat.** The candidate was a fixed rule, "stop a `work` run after round 1 when every check passes", not a learned model. AGCL says "A learned model has nothing left to win there." 162 of 163 eligible; harm 1/162; one-sided 95% upper bound 2.9%; `stop_on_checks` removed. | docs/research/AGCL.md (top and results table); docs/research/EXPERIMENTS.md §7 |
| 5 | Multi-judge Design Council cost about 7× the tokens of checks alone with no statistically significant quality gain | **Supported for the measured task family.** Checks only 15k tokens/task, Council with 6 judges 107k, 3-then-6 judges 93k, one review then one revision 36k. Council gain vs checks +0.18, 95% interval [−0.18, +0.55]. One task family with seeded faults; prose and design tasks were not tested under control. Council became opt-in (#15). | docs/reference/COUNCIL-WORKFLOW.md "Why the Council is opt-in"; docs/research/EXPERIMENTS.md §1 |

None of the five claims is contradicted by the repo.

## 5. Current methods elsewhere (sources checked this pass)

- Anthropic, "How we built our multi-agent research system": https://www.anthropic.com/engineering/multi-agent-research-system. Agents used "about 4× more tokens than chat interactions, and multi-agent systems use about 15× more tokens than chats". Token usage alone explained 80% of the performance variance on BrowseComp. It recommends subagents write outputs to a filesystem to cut the "game of telephone".
- Cognition, "Don't Build Multi-Agents": https://cognition.ai/blog/dont-build-multi-agents. Principle: "Share context, and share full agent traces, not just individual messages". Notes that Claude Code subagents were usually tasked with answering a question, not writing code, because they lack the main agent's context.
- Anthropic prompt caching docs: https://platform.claude.com/docs/en/build-with-claude/prompt-caching. Cache reads are 0.1× base input (0.05× on Opus/Sonnet 5.5, 0.025× on Fable/Mythos 5.1–5.2). Writes are 1.25× (5-minute TTL) or 2× (1-hour TTL). Changes to tool definitions invalidate the whole cache.
- OpenAI prompt caching guide: https://developers.openai.com/api/docs/guides/prompt-caching. "Compaction replaces earlier conversation context with a shorter representation. That can change the prefix, so the first request after compaction may reuse less of the previous cache."
- JetBrains, "The Complexity Trap" (observation masking): https://arxiv.org/abs/2508.21433. Masking "halves cost relative to the raw agent while matching, and sometimes slightly exceeding, the solve rate of LLM summarization".
- CliffCompaction: https://arxiv.org/abs/2609.26779. Only truncates or drops, never rephrases; never compacts a compaction.
- AgentDiet, trajectory reduction: https://arxiv.org/abs/2509.23586. "reduce input tokens by 39.9%-59.7% and the total computational cost by 21.1%-35.9%, while maintaining the same agent performance" (two LLMs, two benchmarks). It uses a model to find waste, so it adds its own tokens.
- FrugalGPT (cascades): https://arxiv.org/abs/2305.05176. RouteLLM: https://arxiv.org/abs/2406.18665, "over 2x cost savings on popular benchmarks with minimal impact on response quality". Ringo already rejected a cheap-scout router and learned per-step routers (EXPERIMENTS.md §10).
- SGLang / RadixAttention (prefix KV reuse across calls): https://arxiv.org/abs/2312.07104.
- Already cited inside the repo: Kirste & Kropiunig on instruction survival after compaction (NeurIPS 2026, https://neurips.cc/virtual/2026/176246); Codex compact.rs keeping user messages; Factory artifact-trail finding; Manus restorable compression (all in docs/architecture/CONTEXT-COMPACTION.md).

## 6. Ranked opportunities

Ranking weighs expected value, how much the repo already supports it, and how cheaply it can be evaluated. No new numbers are claimed; every figure below is from the cited source.

1. **Report and gate on cost-weighted W, not only raw T; measure revision 5 live.**
   Applies to: context policy (`cli/src/context_policy.rs`), the adoption rule (EXPERIMENTS.md), and any later orchestrator cost accounting.
   Why: revision 4 saved 32% of tokens but cost 14% more (PR #156). Revision 5's benefit is only an offline replay estimate.
   Tradeoff: W depends on plan prices that differ by model. The repo already reports unknown W instead of guessing.
   Evaluate: run the benchmark protocol in CONTEXT-COMPACTION.md (Ringo-managed adaptive vs `RINGO_CONTEXT=off`), with warm and post-idle cohorts reported separately, and score T, W, retention and hidden checks together.

2. **Cut review material deterministically (windowed/compact), after the free recall check.**
   Applies to: `src/context.py`, `cli/src/rt/context.rs`, `ringo check`, `/review`.
   Why: review material had a median of ~70k tokens per call, and ~70% of changed-file text sits more than 15 lines from an edit (CONTEXT-COMPACTION.md). Compact mode was 93,962 → 57,294 fixture tokens offline (PR #164).
   Tradeoff: recall. A defect can sit in omitted lines. #175's attempt to default to compact grew one prompt from 105,550 to 487,573 bytes, and #181 reverted it, so the budget handling needs care.
   Evaluate: first the free check the doc proposes (count labeled defect lines that survive trimming). Then a paired ReviewBench-style study of `full` vs `windowed`/`compact` at matched tasks, reporting recall, false alarms, T and W.

3. **Measure whether Tier-0 folding (#158) helps Claude/Codex, and turn it on only if it does.**
   Applies to: `cli/src/session_evidence.rs`, `RINGO_CONTEXT_MCP`.
   Why: large tool outputs are re-read from cache on every later step. Masking old observations halved cost on SWE-bench Verified (arXiv 2508.21433). CliffCompaction drops tool results over 500 characters.
   Tradeoff: folding mid-conversation rewrites earlier context, which can break the cached prefix (OpenAI caching guide: compaction "may reuse less of the previous cache"). Mounting the MCP tools adds tool-schema tokens and, for Claude, can cost safe mode. Hydration reads can give back the saving.
   Evaluate: HandoffBench or long scripted sessions, `RINGO_CONTEXT_MCP` on vs off, with cache_read vs uncached split, hydration calls, W, and hidden checks.

4. **Output-token control (effort and verbosity), measured per role.**
   Applies to: pipeline writer/reviewer calls, shell turns.
   Why: output is "the largest cost share (36-37% of native cost)" (PR #156). Low effort matched high effort on held-out tasks (EXPERIMENTS.md §3).
   Tradeoff: lower effort can hurt on harder tasks. HandoffBench supports `--effort` comparisons.
   Evaluate: paired effort arms on tasks with headroom (not ceiling tasks), reporting hidden-test pass, output tokens and W.

5. **Evidence-gated stopping that keeps the review (AGCL), on harder tasks.**
   Applies to: `work` rounds after round 1 (`src/workflow.py`, `src/shadow_labels.py`).
   Why: on the private 93-run benchmark, 71% of tokens went into rounds after round 1. "Stop when round-1 checks pass" would have cut 73% with 0 of 58 runs worse (AGCL.md). The HumanEval+ candidate failed only because the review caught one real defect.
   Tradeoff: stopping skips the review that earns its place on code (24/24 seeded defects caught). A narrower rule (for example, stop only when checks pass and the review is clean) needs untouched tasks.
   Evaluate: AGCL's own process: shadow labels at zero added tokens, retention cohort, seeded audits, sealed MBPP+ or harder sets, harm upper bound ≤2%.

6. **Keep multi-agent cost bounded in a future multi-orchestrator design.**
   Applies to: `ask_agent` (≤3 asks per turn), `{#N}` relays, Council, subagents, and any new orchestrator layer.
   Why: Anthropic reports multi-agent systems at ~15× chat tokens. Ringo's own Council was ~7× checks alone with no significant gain. Subagent rows are already logged.
   Design implications from sources: pass artifacts by reference (files, evidence IDs, receipts) rather than re-sending transcripts. Anthropic suggests filesystem outputs; Cognition stresses sharing full traces, which pulls the other way, so measure the middle ground. Use bounded fan-out pinned in tests (AGENTS.md already requires this). Keep delegation read-only where context loss matters.
   Tradeoff: terse handoffs lose context and can cause rework.
   Evaluate: whole-task accounting including outer orchestrator calls (accounting.md). Compare single-agent, current handoff, and multi-orchestrator arms on matched repo-level tasks, with retries and failures included.

7. **Prefix-cache stability across calls and agents.**
   Applies to: pipeline shared material (`src/pipelines.py`), shell tool lists, fresh `codex exec` calls ("gets no cache hits from an earlier call", EXPERIMENTS.md §2).
   Why: cached reads cost 0.025–0.1× base input on Claude (Anthropic docs). The repo rejected shared-primer session forking because "it adds tokens" under the raw-token rule, with an estimated 27–34% fewer credits, not measured.
   Tradeoff: under the raw-token adoption rule, a cache-only win may not count. This ties back to opportunity 1.
   Evaluate: ledger `cache_read` share and W per call for arms that keep vs change the prefix; pin model and effort.

8. **Receipt-based routing (`@auto`) and model choice per role.**
   Applies to: `cli/src/receipt_routing.rs`, plan `model` per pass.
   Why: routing literature (RouteLLM, FrugalGPT) shows savings, but Ringo rejected Luna as writer and router ideas on its own tasks (EXPERIMENTS.md §10).
   Tradeoff: quality regressions from weaker models; receipts need known author usage and comparable units. Never substitute reviewer totals or combine credits with model-relative weights.
   Evaluate: shadow-log `@auto` choices against the default, then compare verified pass rate by task kind. Compare W only within a compatible unit and model cohort.

9. **Fixed-base watch.** Use `ledger.py base --max-rise` to catch CLI upgrades that grow every call (TOKEN-USAGE.md). Low risk, cheap, and it protects the other gains.

Not recommended without new evidence: LLM summarizers for compaction (adds a call over the whole context; CONTEXT-COMPACTION.md), and default multi-judge councils.

## 7. Open questions for Skyler
- Should adoption be gated on cost-weighted W as well as raw tokens? **Answered 2026-12-20:** yes, improvements should be judged by net cheaper cost. The current rule says "Cheaper credits do not justify more tokens."
- Is the target a future multi-agent, multi-orchestrator design inside this repo? I found no multi-orchestrator design doc on main; `gateway/orchestrator.rs` is a host-side evidence pre-delivery helper, not an agent orchestrator.
- Can live runs be authorized for revision 5 and the folding flags? Both are currently unmeasured live.

## Decision recorded (2026-12-20)

On 2026-12-20 Skyler said token improvements should be judged by net cheaper cost, not raw token count.

The current adoption rule in [EXPERIMENTS.md](EXPERIMENTS.md) still says: "a change is adopted only if it uses no more tokens than what it replaces. Cheaper credits do not justify more tokens." That published rule is unchanged. This note records the tension between the dated decision and the current adoption rule.
