# Ringo MO-3: Revised Multi-Agent, Multi-Orchestrator Architecture

**Date:** December 20, 2026  
**Target Repository:** `SkylerLK510/Ringo` (read-only audit; no repo changes or paid live calls made)  
**Supersedes:** `/workspace/ringo-architecture/multi-orchestrator-architecture.md` (Ringo MO-2)  
**Design Goal:** Define the strongest evidence-backed multi-agent, multi-orchestrator architecture for Ringo—grounded in Ringo's actual Rust/Python codebase, its own positive and negative experiment records, and late-2026 empirical multi-agent research—usable by non-technical users without flags or config files, and paired with a concrete prototype and benchmark plan.

---

## 1. Executive Summary & Honest Assessment of "100x"

No multi-agent architecture can honestly claim to be **100× better than anything on the market** today without inventing numbers. Every major 2025–2026 empirical study reinforces that blind parallelism often *hurts* coding agents:

- **Parallel subagents on random coding tasks add little at high cost:** An empirical study of repository construction ([Lyu et al., arXiv:2611.33893, Nov 2026](https://arxiv.org/abs/2611.33893)) found parallel subagents raised hidden-test pass rates by only **1–5 percentage points** at up to **3.8× the cost** of a single agent—and most of the gain on hard tasks came from three specific mechanisms: **self-checking**, **fresh-context resets**, and **modularity**.
- **Mismatched coordination degrades performance:** Across 260 configurations on six benchmarks ([Kim et al., arXiv:2512.08296, Dec 2025 / Apr 2026](https://arxiv.org/abs/2512.08296)), multi-agent coordination swung relative performance from **+80.8%** on decomposable tasks to **−70.0%** on sequential planning, with strong capability saturation once single-agent baselines are high.
- **Parallel patches suffer semantic interference:** On constructed parallel tasks using real Django helpers ([Xia et al., arXiv:2609.25396, Sep 2026](https://arxiv.org/abs/2609.25396)), patches that passed tests alone failed together in **97% of runs**—but **a single message describing the completed concurrent interface change recovered 82% of runs**.
- **Plurality voting wastes tokens; one peer revision captures almost all the gain:** Across 13 models and teams up to 30 agents ([Fortuna & Bertalanic, arXiv:2609.31563, Dec 2026](https://arxiv.org/abs/2609.31563)), plurality voting realized almost none of the 5–20 pt disjunctive potential, while multi-round revision with **1 peer** achieved nearly the same gain as **29 peers**.
- **Unconstrained agent teams invent bureaucracy:** Anthropic's Dec 15, 2026 scaling report ([Anthropic Institute, Dec 2026](https://www.anthropic.com/institute/scaling-agents)) documented an internal agent team that started requiring scripts, version numbers, and planning memos for routine commands—asking another agent for permission **61,435 times in one day** and spawning 11 paperwork agents. Yet in controlled tests on decomposable R&D tasks, teams scaled well *after* a sequential setup phase (team scaling factor **0.38–0.91**; 100 agents reached 95% of final score **10× faster at 1.14× output tokens** vs. 10 agents, whereas spawning early during setup cost **2.5× output tokens**).

### Where Realistic, Order-of-Magnitude Gains Live for Ringo MO-3
Instead of chasing an unverified 100× headline, **Ringo MO-3** targets compounding, measurable gains across four levers where evidence shows real breakthroughs:
1. **3×–15× token/cost efficiency vs. swarm/chat multi-agent systems** (building on Ringo V3's measured **14.4× fewer tokens** than standalone Codex on HumanEval+ and lean Codex call stripping's **−80.4% writer / −62.9% judge input tokens**).
2. **Large drops in silent "false-done" defects and semantic merge failures** (cross-vendor `ringo check` + deterministic Interface-Change Broadcast recovering up to ~82% of semantic interference in controlled studies).
3. **+6 to +12 percentage points on hard, long-horizon tasks** (combining fresh-context epoch restarts with Parallel-Distill-Refine from [Kim et al., arXiv:2604.16529, Apr 2026](https://arxiv.org/abs/2604.16529), which lifted Claude-4.5-Opus from **70.9% → 77.6%** on SWE-Bench Verified and **46.9% → 59.1%** on Terminal-Bench 2.0).
4. **1.5×–3× wall-clock speedup on genuinely multi-module tasks** via setup-first, contract-locked parallel git worktrees—with zero config files for non-technical users.

---

## 2. Audit of Ringo's Codebase & Existing Measured Evidence

A read-only audit of `SkylerLK510/Ringo` (`main`, 334 files) revealed concrete engineering strengths, an architectural split that MO-2 missed, and strict negative findings that MO-3 must respect.

### 2.1 What Is Already Measured vs. Unmeasured in Ringo

| Area | Status in Repo | Measured Numbers / Findings | What Is Still Missing |
|---|---|---|---|
| **Checked V3 Pipeline** (`docs/research/EXPERIMENTS.md`) | Measured live | HumanEval+ (154 tasks): V3 **147/154** vs. standalone Codex **148/154** (tie) at **3,500 vs. 50,325 tokens/task (14.4× fewer)** and **2.2× fewer credits**. MBPP+ (150 tasks): V3 **132/150** (2,631 tok/task); 4 refinements from HumanEval+ failures regressed to **126/150** (*p* = 0.031) and were rejected. | Multi-file repo-level benchmark (SWE-bench / FeatureBench / Terminal-Bench 2.0) |
| **Lean Codex Calls & Runtime** (`docs/evaluation/IMPROVEMENT-LOG.md`) | Measured & hash-pinned | PR #8: writer input **12,617 → 2,479 (−80.4%)**, judge input **16,104 → 5,969 (−62.9%)**. Local launch/wait/review-context optimizations verified with simultaneous CIs. | Full benchmark re-run verifying quality parity of lean Codex calls beyond spot check |
| **AGCL Learned Stopping** (`docs/research/AGCL.md`) | Measured offline / rejected | First stopping candidate saved **53% of tokens**, but 95% upper harm bound was **2.9% > 2.0% bar** → rejected. | A candidate that clears the <2% harm bound on a sealed study |
| **Done Bench** (`docs/evaluation/DONE-BENCH.md`, `src/donebench.py`) | Driver + prereg + unit tests built; **no live results in repo** | Preregistered bars: cross−same recall **≥ +0.10** (CI > 0), `tests_cross` false alarms **≤ 0.10**, post-fix hidden pass **≥ +0.05** at **≤ 1.5×** bare cost. (Seeded study caught 24/24 planted defects passing public tests.) | First live run on BigCodeBench-Hard with signed-in Claude & Codex CLIs |
| **Handoff Bench** (`docs/evaluation/HANDOFF-BENCH.md`, `src/handoffbench.py`) | Pilot run (2026-12-12, 25 Sonnet trials on 5 dev tasks) | With `record.md` on disk (~60 KB), **ceiling effect**: all arms scored **35/35 rule checks** (before #150: 5/5 tasks; main: 4/5; main+recall: 4/5; two misses were test-only checks). With `--no-record-file`: before #150 **14/35** (1/5 tasks) vs. main **17/35** (2/5 tasks), 1 rep only (inconclusive, no A/A noise band). | Realistic **>200 KB** records where reading the whole file is impractical; multi-rep runs; held-out split; Codex/native compaction controls; testing PR #158 MCP hydration |
| **RRSI Campaign** (`docs/evaluation/RRSI-CAMPAIGN.md`, `LIVE-RRSI-PILOT.md`) | Contained Docker broker & certifier built; **no live improvement shown yet** | Offline demos use synthetic data; full accounting and isolation rules exist. | First live bounded RRSI pilot on sealed scenarios |
| **Receipt Routing (`@auto`)** (`cli/src/receipt_routing.rs`) | Implemented (requires ≥20 receipts) | Deterministic vendor selection by task kind from `ringo check` receipts. | Empirical evidence on whether receipt routing beats fixed default vendor |

### 2.2 Critical Codebase Discovery: Two Unlinked State Stores
Inspecting `cli/src/` directly revealed a structural split that MO-2 glossed over:
1. **Task Engine (`cli/src/task.rs` 1,702 LOC, `task_assignment.rs` 2,379 LOC, `task_check.rs` 1,018 LOC, `evidence.rs` 1,311 LOC):** Atomic, **file-locked (`flock`)**, revision-checked (`expected_revision`) store with bounded assignment preparation (`DEFAULT_CONTEXT_BUDGET = 32 KiB`), `allowed_evidence`, `acknowledge`, and `invalidate_thread`. However, it has **no git worktree support** (`worktree=false`) and no parent/child HTN DAG execution.
2. **PR #158 Session Evidence & State Ledger (`cli/src/session_evidence.rs` 711 LOC, `cli/src/state_ledger.rs` 838 LOC):** Implements Tier-0 tool-output folding (`FOLD_LINE_THRESHOLD = 80`, `FOLD_BYTE_THRESHOLD = 4096`), MCP hydration (`ringo context-server`), owner-only AGM constraint supersession (G1/G2), witness-linked `RefutedHypothesis` (G3), git-blob freshness (`LIVE`/`STALE_REQUIRES_READ`), and SHA-256 signed ECC receipts. However, it is **session-scoped and unlocked (`lock=false`)**—so concurrent worktrees writing to it would race or stay blind to each other's state.
3. **Workspace Targets (`cli/src/workspace.rs` 982 LOC):** Handles local/SSH/container targets and knows about git worktree paths, but does not yet create, isolate, verify, or merge ephemeral task worktrees.

### 2.3 Hard "Do Not Build" Invariants from Ringo's Own Negative Results (`EXPERIMENTS.md` §10)
MO-3 explicitly encodes Ringo's rejected experiments as architectural prohibitions so we never re-introduce proven regressions:
- **No weak-model writers or reviewers:** Luna produced false findings on **12 of 12 runs** and caused the only loss (*"weak models may advise, never change the result"*).
- **No default multi-judge Design Council / peer voting:** Cost **~7× tokens** with zero quality gain (independently corroborated by [arXiv:2609.31563](https://arxiv.org/abs/2609.31563)).
- **No default high reasoning effort on every call:** Cost **2.38 vs. 1.49 credits** with identical quality; keep effort tiered and escalate only on failure.
- **No writer-seeded session forking for reviewers:** `codex exec fork --ephemeral` either adds ~10k tokens for a separate seed or contaminates the reviewer with the writer's transcript.
- **No default auto-generated spec tests:** Wrong generated tests drove regressions; keep opt-in with dual agreement only.
- **No unguided 2-draft parallel sampling (V2K):** Cost **1.27× credits** with no quality gain; parallel retries must be **distilled** (PDR) or **check-triggered**, never blind duplicates.

---

## 3. What Changed from MO-2 → MO-3

| Dimension | Ringo MO-2 | Ringo MO-3 (Revised) | Evidence Driving the Change |
|---|---|---|---|
| **Blackboard Implementation** | Conceptual unification of `evidence.rs` and `session_evidence.rs` | **Task-scoped, `flock`-locked Unified Blackboard** binding `state_ledger.jsonl` + `session_evidence` to `TaskStore` revision IDs, bridged into `AssignmentStore`'s 32 KiB delta delivery | Codebase audit: `session_evidence.rs` & `state_ledger.rs` are currently unlocked & session-only; `task_assignment.rs` already has atomic delta delivery |
| **Parallel Trigger & Timing** | Spawn parallel worktrees whenever Planner finds disjoint files | **Setup-First, Fan-Out-Second** + **3-Regime Gate**: run a single-agent Setup & Contract pass first; fan out *only* when ≥2 independent modules exist *after* setup; otherwise use single-agent self-check or fresh-context epoch reset | [Anthropic Dec 2026](https://www.anthropic.com/institute/scaling-agents) (early fan-out wastes 2.5× tokens; post-setup fan-out = 10× faster at 1.14× tokens); [arXiv:2611.33893](https://arxiv.org/abs/2611.33893) (parallelism helps mainly via self-check, fresh context, modularity) |
| **Semantic Merge Protection** | Declare file touch-sets + post-merge `ringo check` | **Contract-First Freezing + Deterministic Interface-Change Broadcast**: freeze public interfaces in Blackboard before fan-out; auto-extract AST/diff symbol digests when any worktree finishes and inject into sibling worktrees via `AssignmentStore` | [arXiv:2609.25396](https://arxiv.org/abs/2609.25396) (**97% semantic interference** on parallel Django helpers; **82% recovered** by a single message describing the concurrent change) |
| **Failure Recovery / Hard Tasks** | Retry up to 2× or hand off to other vendor | **Fresh-Context Epoch Restart + Bounded PDR-1 (Parallel-Distill-Refine)**: on stagnation or check failure, distill trajectory into `RefutedHypothesis` + failing check output (no raw transcript dump) and launch a fresh-context cross-vendor worker | [arXiv:2604.16529](https://arxiv.org/abs/2604.16529) (+6.7 pts SWE-Bench Verified, +12.2 pts Terminal-Bench 2.0 via compact rollout distillation + PDR); [arXiv:2611.33893](https://arxiv.org/abs/2611.33893) (fresh sessions make faster progress than resumed stalled sessions) |
| **Anti-Bureaucracy Guardrail** | Deterministic Rust root plane | **Hard Anti-Bureaucracy Invariant**: agents cannot spawn sub-orchestrators, create approval loops, or invent coordination artifacts (`RINGO_CHILD` enforced); all scheduling, gating, and budgets live in Rust | [Anthropic Dec 2026](https://www.anthropic.com/institute/scaling-agents) (61,435 permission requests/day + 11 paperwork agents); [arXiv:2611.38759](https://arxiv.org/abs/2611.38759) (SWE-Team-Bench: teams pass workflow rituals while failing actual tests) |
| **Benchmark Coverage** | Done Bench, SWE-bench, Terminal-Bench 2.0, custom parallel suite, Handoff Bench | Adds **>200 KB Handoff Bench** (to clear 60 KB ceiling), **STALE-style Semantic Interference Suite**, and **FeatureBench / SlopCodeBench erosion metrics** (matching Ringo's own `BENCHMARK-GAPS.md`) | `HANDOFF-BENCH.md` ceiling at 60 KB; `BENCHMARK-GAPS.md` (OpenAI SWE-bench Verified audit: 59.4% faulty tests in 138 hard problems; SlopCodeBench v2 erosion) |

---

## 4. Ringo MO-3 Architecture

### 4.1 Execution Tiers (Query-Dependent Escalation)

Following [MaAS (arXiv:2502.04180)](https://arxiv.org/abs/2502.04180) and [Science of Scaling Agent Systems (arXiv:2512.08296)](https://arxiv.org/abs/2512.08296), the deterministic Rust Root Control Plane allocates the *minimum* topology required:

- **Tier 0 — Lean Single Agent (Default for simple edits / Q&A):** One `@auto` receipt-routed agent with a 1-sentence self-check instruction (recovering most of the subagent self-checking benefit at 1× cost per [arXiv:2611.33893](https://arxiv.org/abs/2611.33893)), followed by `verify_gate.rs` deterministic project checks. Zero orchestration overhead.
- **Tier 1 — Checked Loop + Fresh-Context PDR-1 (Medium / hard single-module tasks):** Single worktree running Ringo's checked V3 loop (`no_regression`, `protocol_repair`, bounded rounds) + cross-vendor `ringo check`. If the agent stalls (2 consecutive edit turns without reducing failing checks) or fails cross-vendor review, the Root triggers a **Fresh-Context Epoch Restart** with a compact **Rollout Distillate** (active owner constraints from `state_ledger.rs`, witness-linked `RefutedHypothesis`, failing check output, and git diff summary) handed to the *other* vendor (bounded PDR-1).
- **Tier 2 — Setup-First Contract-Locked Parallel Worktrees (Multi-module / cross-layer features):**
  1. **Phase A (Sequential Setup & Contract — 1 Agent):** Uses `cli/src/gateway/` read-only selection to map the repo, runs baseline checks, produces a plain-language plan + **frozen Interface Contract** (shared types, function signatures, API routes, disjoint file touch-sets) + HTN dependency graph. Pauses for 1-click user approval.
  2. **Phase B (Parallel Execution — 2–3 Worktrees max):** Root spawns isolated git worktrees (`cli/src/worktree.rs`) only for leaf HTN nodes with disjoint touch-sets. Each worker receives a bounded ≤32 KiB assignment from `AssignmentStore` referencing the frozen contract and Blackboard evidence IDs.
  3. **Phase C (Interface-Change Broadcast + Boundary Verification):** When any worktree passes its local `task_check.rs` run, Orchestrator 4 deterministically computes an **Interface-Change Digest** (changed exported symbols/signatures/schemas from `git diff`) and pushes it into the Unified Blackboard. Active sibling worktrees receive this digest as a high-priority delta before finalizing—directly implementing the 82% interference-recovery mechanism from [arXiv:2609.25396](https://arxiv.org/abs/2609.25396).
  4. **Phase D (Staged Merge & Cross-Vendor Integration Gate):** Worktrees merge into a staging branch in HTN topological order. Orchestrator 4 runs full integration checks + **one** cross-vendor `ringo check` review (preserving dissenting findings as structured `GateRecord` items). If merge conflicts or integration failures occur, Root runs at most 1 bounded merge-repair turn with full contract + diff context.

### 4.2 Concrete System Diagram

```mermaid
flowchart TB
    User["User (Plain-Language Goal / 1-Click Approvals)"] --> UX["Plain-Language Shell / UI<br/>(Plan Card · Live Progress · Checked & Done Receipt · Improvement Card)"]
    UX --> Root["Tier 0: Deterministic Rust Root Control Plane<br/>Complexity Classifier · Budget/USD Cap · HTN DAG (cli/src/htn.rs) · Worktree Mgr (cli/src/worktree.rs)<br/>[Anti-Bureaucracy Invariant: Only Rust spawns/gates; RINGO_CHILD enforced]"]

    Root -->|"Tier 0: Simple"| Single["Single @auto Agent<br/>(1-line self-check + verify_gate.rs)"]
    Root -->|"Tier 1: Hard / Stalled"| PDR["Checked V3 + Fresh-Context PDR-1<br/>(Distill RefutedHypothesis → Fresh Cross-Vendor Turn)"]
    Root -->|"Tier 2: Multi-Module<br/>Phase A: Setup First"| PlanOrch["Orchestrator 1: Plan & Contract<br/>(Gateway Read-Only Explore · Frozen Interface Contract · User Gate)"]

    PlanOrch -->|"Approved Disjoint Leaves<br/>Phase B: Fan-Out (cap 2–3)"| BuildOrch["Orchestrator 2: Build & Code<br/>(Isolated Git Worktrees · V3 no_regression Loop)"]
    BuildOrch --> WT1["Worktree A (Vendor 1)"]
    BuildOrch --> WT2["Worktree B (Vendor 2 / Local)"]

    WT1 -->|"Local Checks Pass"| Digest["Deterministic Interface-Change Digest<br/>(cli/src/interface_digest.rs — Zero LLM Calls)"]
    WT2 -->|"Local Checks Pass"| Digest
    Digest -->|"Phase C: Concurrent-Diff Broadcast<br/>(82% interference recovery)"| BB

    PlanOrch <--> BB[("Task-Scoped Unified Blackboard (flock-locked)<br/>TaskStore + AssignmentStore (32 KiB deltas) + StateLedger (Owner-Only G1/G2 + RefutedHypothesis G3)<br/>+ SessionEvidence (ev:<hash> MCP Hydration) + Frozen Interface Contracts")]
    BuildOrch <--> BB
    Single <--> BB
    PDR <--> BB
    VerOrch <--> BB

    Digest -->|"Phase D: Topological Merge"| VerOrch["Orchestrator 4: Verification & Merge<br/>(Full Integration Checks + Single Cross-Vendor ringo check · Dissent Preserved)"]
    VerOrch --> Receipts[("Receipts & Traces<br/>ringo.check/2 · usage_ledger · shadow_labels")]
    Receipts --> Router["Receipt Router (@auto)<br/>(Zero-LLM-Call Vendor & Effort Selection)"]
    Router --> Root
    Receipts --> RSI["Two-Speed Regularized RSI<br/>Fast: ACE Rule Suggestions (rules.md)<br/>Slow: Offline RRSI / Meta-Harness (Held-Out Gate + releases.py Rollback)"]
    RSI -->|"One-Click Approve / Rollback"| UX
```

### 4.3 Concrete Rust & Python Module Changes Required

| Module | Action | Exact Responsibility |
|---|---|---|
| `cli/src/state_ledger.rs` & `cli/src/session_evidence.rs` | **Modify** | Add `flock` file locking and task-root binding (`tasks/<task_id>/blackboard/`) so multiple worktree processes can safely ingest `ev:<hash>` blobs, append `RefutedHypothesis`, and read owner constraints without races. |
| `cli/src/task_assignment.rs` | **Modify** | Add `InterfaceContract` and `ConcurrentDiffDigest` sections to `RequiredState` / `AssignmentManifest` so sibling worktrees automatically receive concurrent interface changes within the 32 KiB context budget. |
| `cli/src/worktree.rs` | **New** | Create/prune ephemeral git worktrees under Ringo's private state dir (`git worktree add --detach`), enforce clean teardown on cancel/crash, and block workers from editing `.ringo/checks.json` without `--trust-checks`. |
| `cli/src/htn.rs` | **New** | Deterministic Hierarchical Task Network scheduler: AND-semantics, deferred decomposition (expand Stage 2 only after Stage 1 receipts land), disjoint touch-set validator, concurrency cap (default 2–3), and stagnation detector (triggers Fresh-Context PDR-1). |
| `cli/src/interface_digest.rs` | **New** | Zero-LLM-call diff analyzer extracting added/modified public function signatures, struct/interface/type definitions, and route/schema changes from a finished worktree's diff to broadcast via the Blackboard. |
| `cli/src/verify_gate.rs` | **Modify** | Support worktree-level local checks + staging-branch integration checks; record structured dissenting findings without voting; expose plain-language `user_summary()` for the "Checked & Done" receipt. |
| `src/improve.py` & `cli/src/tui/` | **Modify** | Add repeated-correction detector → plain-language `rules.md` suggestion card (ACE-style), and wrap offline RRSI/Meta-Harness finalists in a single Approve / Rollback card backed by `src/releases.py`. |

---

## 5. Non-Technical User Experience (Progressive Disclosure)

Non-technical users never see worktrees, HTN graphs, MCP servers, or YAML configs:
1. **Plain-language goal:** *"Add CSV export to the reports page and keep existing PDF exports working."*
2. **Automatic tiering:** Small tasks run immediately at Tier 0. Multi-module tasks show a 3-line plan card after the fast Setup pass:
   > *"I'll build this in 2 isolated parts (backend CSV endpoint + reports page button), check that they agree on the data format, run your 14 tests, and have a second AI review the combined change. [Go] [Edit plan] [Keep it simple]"*
3. **One "Checked & Done" receipt with Undo:**
   > *"Done. 14/14 tests passed. Integration verified. Reviewed by Codex (separate from Claude, who wrote it): 0 issues found. Cost: $0.19. [Show changes] [Undo]"*
4. **Safe, opt-in learning:** Repeated corrections offer a 1-click project rule (`rules.md`); offline harness improvements appear only after clearing held-out regression checks, with 1-click **Try it / Roll back**.

---

## 6. Phased Prototype & Benchmark Plan (Ready for Future Live Runs)

> **Important:** No paid live model calls were executed in this research round. Every phase below is designed with preregistered bars, full token/cost accounting (including cached input, retries, planning, and failed attempts), and ≥3 repetitions per arm to measure the A/A noise band $\delta$.

### Phase 1: Establish Missing Baselines on Existing Ringo Code (Before Building New Orchestration)
1. **Run Done Bench live (`src/donebench.py` on BigCodeBench-Hard, 30–50 tasks):**
   - *Goal:* Verify whether cross-vendor `ringo check` actually clears its preregistered bars (+0.10 recall over same-vendor, ≤0.10 false alarms, ≥+0.05 post-fix hidden pass at ≤1.5× bare cost).
   - *Decision gate:* If cross-vendor fails to beat same-vendor, drop the cross-vendor requirement from MO-3 defaults and keep code-decided checks + same-vendor review.
2. **Run Large-Record Handoff Bench (`src/handoffbench.py` extended to >200 KB records, ≥2 reps + held-out split):**
   - *Goal:* Overcome the Dec 12, 2026 60 KB ceiling (where reading `record.md` whole gave 35/35 on every arm) and measure whether PR #158 `state_ledger.rs` + `ringo_hydrate` MCP beats raw `record.md` and native Claude/Codex compaction on rule survival and total tokens.

### Phase 2: Prototype Fresh-Context PDR-1 (Tier 1)
- *Build:* Stagnation detector in Rust + `RefutedHypothesis` rollout distillate handoff to fresh cross-vendor turn.
- *Benchmark:* **SWE-bench Verified (50-task stratified dev/holdout)** and **Terminal-Bench 2.0 (2.1-fixed subset)** comparing:
  - B1: Bare Claude Code | B2: Bare Codex CLI | T1-NoPDR: Ringo V3 + `ringo check` | T1-PDR: Ringo MO-3 Tier 1 (Fresh-Context PDR-1).
- *Target bar (hypothesis):* ≥+4 to +8 percentage points hidden-test pass rate on hard tasks vs. single-session bare CLI, at ≤1.4× bare cost (inspired by [arXiv:2604.16529](https://arxiv.org/abs/2604.16529)'s +6.7 to +12.2 pt gains).

### Phase 3: Prototype Unified Blackboard + Worktree Manager + Interface-Change Broadcast (Tier 2)
- *Build:* Lock `state_ledger.rs`/`session_evidence.rs` into `TaskStore`; add `cli/src/worktree.rs`, `cli/src/htn.rs`, and `cli/src/interface_digest.rs`.
- *Benchmarks:*
  1. **Semantic Interference Suite (STALE-style, 20–30 constructed parallel tasks):** Two workers edit coupled modules simultaneously. Ablate MO-3 **with vs. without** Frozen Contract + Interface-Change Broadcast. *Target:* cut combined-patch failure rate by ≥60% (benchmarking against [arXiv:2609.25396](https://arxiv.org/abs/2609.25396)'s 82% recovery).
  2. **Multi-Module Feature & Erosion Suite (FeatureBench / SlopCodeBench-style, 20–30 tasks):** Measure end-to-end pass rate, backwards compatibility, code duplication/complexity erosion (`BENCHMARK-GAPS.md`), wall-clock time, and total tokens against:
     - Bare Claude Code / Codex (sequential)
     - Claude Code Agent Teams / Codex Subagents
     - Cursor `/multitask` worktrees
     - MO-3 without Setup-First (immediate fan-out ablation)
  - *Target bars (hypotheses):* 1.5×–2.5× wall-clock speedup on ≥2 independent modules; 2×–10× fewer total tokens than peer-chat Agent Teams; ≥50% lower false-done rate.

### Phase 4: Two-Speed Regularized RSI Pilot & Non-Technical Usability Study
1. **ACE Rule-Suggestion Overfitting Test:** Measure whether user-approved `rules.md` suggestions improve precision on held-out repos without repeating Ringo's MBPP+ regression (132/150 → 126/150).
2. **Bounded Live RRSI Pilot (`src/turnrun_live.py`):** Run 1 contained campaign on sealed scenarios; adopt only if paired holdout CI > 0 with ≤0% net token increase.
3. **Blind A/B Usability Study (10–15 non-technical users):** Compare MO-3 plain-language flow vs. bare Claude Code / Cursor on task completion rate, manual interventions, and time to verified finish.

---

## 7. Sources & References

1. **Ringo Repository (Primary Code & Docs):** `SkylerLK510/Ringo` — `docs/research/EXPERIMENTS.md`, `docs/research/AGCL.md`, `docs/evaluation/DONE-BENCH.md`, `docs/evaluation/HANDOFF-BENCH.md`, `docs/evaluation/BENCHMARK-GAPS.md`, `docs/evaluation/IMPROVEMENT-LOG.md`, `docs/evaluation/RRSI-CAMPAIGN.md`, `docs/architecture/RINGO-TASK-ENGINE-PLAN.md`, `cli/src/task.rs`, `cli/src/task_assignment.rs`, `cli/src/state_ledger.rs`, `cli/src/session_evidence.rs`, `cli/src/verify_gate.rs`, PR #158.
2. **Lyu, Yin, Zhang (Nov 2026):** *When Are Parallel Subagents Effective for Coding? An Empirical Study on Repository Construction* — https://arxiv.org/abs/2611.33893
3. **Xia, Wu, Park (Sep 2026, EXPRESS 2026):** *Passes Alone, Fails Together: Benchmarking Semantic Coordination in Parallel LLM-Agent Development* — https://arxiv.org/abs/2609.25396
4. **Kim et al. (Apr 2026):** *Scaling Test-Time Compute for Agentic Coding* (RTV & PDR) — https://arxiv.org/abs/2604.16529
5. **Kim et al. (Dec 2025 / Apr 2026):** *Towards a Science of Scaling Agent Systems* — https://arxiv.org/abs/2512.08296
6. **Anthropic Institute (Dec 15, 2026):** *Evidence from scaling agents at Anthropic* — https://www.anthropic.com/institute/scaling-agents
7. **Fortuna & Bertalanic (Sep / Dec 2026):** *Multi-agent Scaling Across Disjunctive and Compensatory Tasks* — https://arxiv.org/abs/2609.31563
8. **Wang, Yuan, Jiang (Nov 2026):** *SWE-Team-Bench: Benchmarking Coding-Agent Teams over Personal Workspaces* — https://arxiv.org/abs/2611.38759
9. **Prior MO-2 Core References Retained:** HTN-Orchestrate (https://arxiv.org/abs/2610.22195), COS — Code as Orchestration (https://arxiv.org/abs/2612.03504), MaAS (https://arxiv.org/abs/2502.04180), MAST (https://arxiv.org/abs/2503.13657), Communication Failures (https://arxiv.org/abs/2610.32060), RRSI (https://arxiv.org/abs/2609.24972), Meta-Harness (https://arxiv.org/abs/2603.28052), Self-Harness (https://arxiv.org/abs/2606.09498), ACE (https://arxiv.org/abs/2510.04618), FeatureBench (https://arxiv.org/abs/2602.10975), SlopCodeBench v2 (https://arxiv.org/abs/2603.24755v2).
