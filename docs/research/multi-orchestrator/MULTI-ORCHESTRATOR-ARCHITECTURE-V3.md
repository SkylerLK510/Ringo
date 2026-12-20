# Ringo MO-3 (v3): Multi-Agent, Multi-Orchestrator Architecture, Unexplored Gain Sources & Live-Run Plan

**Date:** December 20, 2026
**Target Repository:** `SkylerLK510/Ringo` (read-only audit; zero repo edits, zero paid live model calls)
**Companion Implementation Spec:** [MO3-IMPLEMENTATION-SPEC.md](MO3-IMPLEMENTATION-SPEC.md)
**Supersedes:** [MULTI-ORCHESTRATOR-ARCHITECTURE-V2.md](MULTI-ORCHESTRATOR-ARCHITECTURE-V2.md)

---

## 1. Executive Summary & Honest Assessment of "100x"

Across three rounds of codebase auditing and 2025–2026 literature synthesis, the conclusion on **"100x better than anything on the market"** remains strictly honest: **no architecture can credibly claim a 100× overall advantage today**, because frontier single-agent models already solve a large share of single-file tasks, Amdahl's law limits parallel speedups on coupled code, and unmeasured claims violate Ringo's own evaluation discipline.

However, Round 3 uncovered **major previously missed levers**—especially **prefix-cache economics under 20× cache-read discounts**, **hollow-test detection**, **budget-aware tool scaling**, and **Discounted-UCB orchestration**—that sharpen MO-3 into an implementation-ready design (`mo3-implementation-spec.md`). Together, these target **compounding, falsifiable gains**:
- **3×–15× lower cost-weighted usage (W)** than peer-chat/swarm multi-agent tools (avoiding both the 15× multi-agent tax and the 38–116% cache-busting penalty of naive mid-thread compaction).
- **Large reductions in false-done & hollow-test shipments** (cross-vendor `ringo check` + deterministic Hollow-Test Scanner + Interface-Change Broadcast).
- **+6 to +12 percentage points on hard, long-horizon tasks** via Fresh-Context Epoch Restarts + bounded PDR-1 distillation.
- **1.5×–3× wall-clock speedup** on genuinely multi-module tasks via Setup-First, contract-locked parallel worktrees—with zero config files for non-technical users.

---

## 2. What Changed from v2 (MO-3) → v3

| Area | v2 (MO-3) | v3 (Implementation-Ready MO-3) | Why It Changed |
|---|---|---|---|
| **Prefix-Cache Rule** | Tier-0 folding + Blackboard delta delivery | **Strict Append-Only Prefix Stability Invariant:** never mutate or mask already-sent turns inside a warm thread; fold only *at ingestion* and append `ConcurrentDiffDigest` / `BudgetTracker` strictly at the tail | [arXiv:2611.22238](https://arxiv.org/abs/2611.22238) (20,000+ SWE-bench runs): mid-thread observation removal *increased* cost by **38–116%** under a 1/10th-price cache; Ringo's `TOKEN-USAGE.md` has a **1/20th-price** cache! |
| **Verification Quality** | Project checks + cross-vendor `ringo check` | Adds zero-LLM **Hollow-Test Scanner** (trivial assertions, added skips, deleted assertions) + optional diff-scoped mutation sanity check in `verify_gate.rs` | [arXiv:2612.22284](https://arxiv.org/abs/2612.22284) (Dec 2026): up to **30%** of AI-generated assertions check only presence; 100%-coverage files kill **0 mutants** |
| **Tool-Call Budget Awareness** | Hard Rust USD/turn caps (invisible to agent) | Appends 1-line **Budget Tracker Footer** (`[ringo_budget turn=2/4 remaining_usd=0.28 checks=2_failing]`) to every worker turn | [BATS, arXiv:2511.17006](https://arxiv.org/abs/2511.17006) (Google DeepMind): agents without continuous budget awareness hit a scaling ceiling; a lightweight tracker shifts the Pareto frontier |
| **Receipt Routing (`@auto`)** | Static averages over ≥20 receipts | **Discounted-UCB (D-UCB, `gamma=0.95`)** over `(task_kind, tier, vendor)` receipts in `receipt_routing.rs` | [D-MORL, arXiv:2612.24687](https://arxiv.org/abs/2612.24687) (Dec 2026): orchestration value drifts as base models improve; D-UCB adapts without LLM calls |
| **Build Readiness** | Conceptual module table | Full **implementation spec** (`mo3-implementation-spec.md`) with exact Rust structs, JSONL events, 3-lock `flock` hierarchy, and 8 offline acceptance tests (AT-1..AT-8) | Ready to implement directly on a feature branch once Phase-1 live baselines clear |

---

## 3. Deep Dive: Six Unexplored Late-2026 Sources of Gain (and Which Apply to Ringo)

| Gain Source | Key 2025–2026 Evidence | Applies to Ringo? | Concrete MO-3 Action |
|---|---|---|---|
| **1. Prefix-Cache-Aware Token Economics** | [Yang et al., arXiv:2611.22238 (Nov 2026)](https://arxiv.org/abs/2611.22238) (>20,000 SWE-bench runs): pre-injecting retrieved code cut search calls 18–34% but **raised cost 33–42%**; removing old observations **raised cost 38–116%** under a 1/10th-price cache because it broke prefix caching. | **YES — Critical.** Ringo's `TOKEN-USAGE.md` shows **0.05× (1/20th)** cached-read pricing on Claude 5.5 and Codex GPT-6.1 Sol. | Enforce **Append-Only Prefix Stability** in `task_assignment.rs`; never pre-stuff speculative code dumps into turn 1; compact only at true Fresh-Context Epoch boundaries. |
| **2. Verification Quality (Beyond Coverage)** | [Pinto, arXiv:2612.22284 (Dec 2026)](https://arxiv.org/abs/2612.22284) (8 industrial repos): up to **30%** of AI test assertions check only value presence; files with 100% line coverage killed **0 mutants**. | **YES — High.** Directly strengthens `ringo check` (`verify_gate.rs`) at zero LLM cost. | Add deterministic **Hollow-Test Scanner** on test diffs + opt-in `--mutation-check` for fast test suites. |
| **3. Adaptive Test-Time Compute & Budget Awareness** | [BATS, arXiv:2511.17006](https://arxiv.org/abs/2511.17006): injecting a lightweight Budget Tracker improves tool-agent scaling curves. [Bilal et al., arXiv:2602.01070 (ICML '26)](https://arxiv.org/abs/2602.01070): PRM-guided adaptive compute yields multi-fold gains on hard math. | **PARTIAL.** Budget Tracker applies immediately; PRM step-level search does **not** (requires a trained coding PRM). | Wire 1-line `BudgetTracker` footer from `usage_ledger.rs`/`limits.rs`. Keep reasoning effort tiered (low/medium default, high only on check failure). Defer PRMs. |
| **4. Learned Orchestration Policies** | [D-MORL, arXiv:2612.24687 (Dec 2026)](https://arxiv.org/abs/2612.24687): Discounted-UCB over diverse orchestrations gained +5.3 EM pts (+7.8 OOD). [ToolOrchestra, arXiv:2511.21689 (NVIDIA)](https://arxiv.org/abs/2511.21689): an **8B RL orchestrator** beat GPT-5 on HLE (37.1% vs 35.1%) at **2.5× efficiency** and beat GPT-5 on τ²-Bench/FRAMES at **~30% cost**. | **TWO-STAGE.** D-UCB applies **now** (pure Rust, zero training). An 8B RL orchestrator is **future** (needs ≥500–1,000 real receipts). | Implement D-UCB in `receipt_routing.rs` now; log `(task_kind, tier, vendor, W, verdict)` tuples cleanly to enable future local 8B orchestrator training. |
| **5. Hybrid Local + Frontier Models** | `docs/reference/LOCAL-WORKER.md` (`local_worker/` Ollama module built, unbenchmarked) + `cli/src/local_agent.rs` (`ringo-coder`). ToolOrchestra shows small models excel at *orchestrating/routing*, while Ringo's `EXPERIMENTS.md` proved weak models fail as writers/reviewers (Luna: 12/12 false findings). | **YES — Strictly Scoped.** | Restrict local models to **read-only repo ranking/selection** (`cli/src/gateway/`), offline log summarization, or future Tier-0 routing—**never** as final writer or merge-gating reviewer unless it passes Done Bench. |
| **6. Episodic-Procedural Solution Retrieval** | [H-EPM, arXiv:2512.07287 (Dec 2025 / Jun 2026)](https://arxiv.org/abs/2512.07287): hybrid tool-transition graph + compact episodic context gave up to **+50% inference gains** and **+40% OOD gains**. | **CONDITIONAL.** Pre-stuffing retrieved context on turn 1 wastes 33–42% cost (`2611.22238`). | Index verified fix recipes *only* from `verdict == done` receipts keyed by failing check signature; retrieve ≤2 compact recipes **only after a check fails**. |

---

## 4. Offline Quantitative Repo Findings (Zero Paid Calls)

We inspected committed evidence files in `SkylerLK510/Ringo` (`docs/evaluation/improvements/2026-10-26-lean-codex/calls.json`, `docs/reference/TOKEN-USAGE.md`, `docs/architecture/CONTEXT-COMPACTION.md`, `docs/evaluation/HANDOFF-BENCH.md`, and `docs/research/EXPERIMENTS.md`).

### 4.1 Exact Headroom Computed from Committed Data
1. **Fixed CLI Boilerplate Overhead (`lean-codex/calls.json`):**
   - `pilot-writer` (before PR #8): `12,617` input tokens (`0` cached) vs. `lean-writer`: `2,479` input tokens → **10,138 fixed boilerplate tokens removed (−80.4%)**.
   - `pilot-judge` (before PR #8): `16,104` input tokens (`3,840` cached, `12,264` uncached) vs. `lean-judge`: `5,969` input tokens (`0` cached) → **10,135 fixed tokens removed (−62.9% total; −51.3% uncached even on a cold cache)**.
   - *Headroom implication:* Every parallel subagent or review call launched without lean overrides pays ~10k wasted tokens. Ensuring **all** MO-3 worktree workers and `ringo check` reviewers use lean presets saves ~30k–50k uncached tokens on a 3-worker + review task.
2. **Reasoning-Output Dominance at High Effort (`lean-codex/calls.json` + `TOKEN-USAGE.md`):**
   - On `lean-judge` (`gpt-6.1-sol`, `effort="high"`), **974 of 1,031 output tokens (94.5%)** were `reasoning_output_tokens`.
   - At Codex's published credit weights (`TOKEN-USAGE.md`: **250 credits/M** output vs. **50 credits/M** uncached input vs. **2.5 credits/M** cached read), output tokens cost **100×** cached reads and **5×** uncached input.
   - *Headroom implication:* Keeping MO-3 workers and first-pass reviewers at `low`/`medium` effort and escalating to `high` only on PDR-1 failure avoids the 1.6× credit bloat Ringo already measured (`EXPERIMENTS.md`: RH 2.38 vs. RL 1.49 credits at equal quality).
3. **20× Cache-Read Asymmetry (`TOKEN-USAGE.md`):**
   - Both **Claude Opus/Sonnet 5.5** (`1 : 0.05 : 2.0 : 5`) and **Codex GPT-6.1 Sol** (`50 : 2.5 : 50 : 250`) price cached reads at **0.05×** uncached input (and Claude Fable/Mythos 5.1–5.2 at **0.025×**, i.e., **40× cheaper**!).
   - *Headroom implication:* A single mid-thread prefix mutation on a 60k-token warm Claude 5.5 session turns a `3,000`-weighted-token cached read into a `120,000`-weighted-token cache write (**40× spike on that turn**). Enforcing Append-Only Prefix Stability is one of the highest-ROI, zero-risk wins in MO-3.

### 4.2 Data Not Available in the Repo (Honest Gaps)
- **No private traces, receipts, or task suites are committed:** Per `AGENTS.md`, real task prompts, hidden tests, `usage_ledger` logs, and `ringo.check/2` receipts live outside git. Therefore, we **cannot** compute offline distributions of real-world cache-hit rates, stagnation frequencies, or multi-file touch-set overlap from the repo alone.
- **No live `local_worker/` or `ringo-coder` measurements exist:** `LOCAL-WORKER.md` explicitly notes *"implementation only; no model was installed, no Ollama runtime was started and no live benchmark or model comparison was performed."*

---

## 5. Strictly Required Next Live Runs (Ordered by Leverage — Not Executed)

Before investing engineering time in full Tier-2 worktree orchestration or RL routing, **four bounded live runs** are strictly required to answer the open empirical questions:

| Priority | Live Run & Exact Command / Driver | What It Needs | Estimated Cost / Budget Cap | Go / No-Go Decision Gate |
|---|---|---|---|---|
| **1 (Must-Run First)** | **Done Bench on BigCodeBench-Hard** (`python3 src/donebench.py prereg/verify/draft/check/fix/report`, 30–50 tasks) | Owner's Mac/Linux machine with signed-in `claude` and `codex` CLIs + private BigCodeBench-Hard task folder | **~$16–$25** API-equivalent (`--budget-usd 8` per author + check/fix arms, `--call-usd 0.40`) | **Go:** cross−same recall ≥ +0.10 (CI > 0), false alarms ≤ 0.10, post-fix pass ≥ +0.05 at ≤ 1.5× cost. **No-Go:** drop cross-vendor requirement from MO-3 defaults; keep checks + same-vendor review. |
| **2 (High)** | **Large-Record Handoff Bench (>200 KB)** (`python3 src/handoffbench.py` with 200 KB+ synthetic records, 2 reps + held-out split, comparing raw `record.md` vs. PR #158 `state_ledger` + MCP hydration) | Owner's machine with signed-in `claude` (and `codex` for cross-vendor arm); compiled `scenariorun` binary | **~$12–$20** (30–40 trials at ~$0.30–$0.50/trial on Sonnet 5.5) | **Go:** PR #158 Unified Blackboard beats raw `record.md` on rule survival or cuts cost-weighted usage `W` with <2% harm bound. **No-Go:** simplify Blackboard to owner-constraints-only without MCP hydration. |
| **3 (After Tier-1 Branch)** | **Tier-1 Fresh-Context PDR-1 Pilot** (30-task stratified SWE-bench Verified + Terminal-Bench 2.1 subset: bare CLI vs. V3+check vs. MO-3 Tier-1 PDR-1) | Owner's machine or Linux box with Docker + signed-in `claude` & `codex` CLIs (or API keys) | **~$35–$60** (3 arms × 30 tasks × ~$0.40–$0.65 avg) | **Go:** ≥+4–8 pts hidden-test pass rate on hard tasks at ≤1.4× bare `W`. **No-Go:** keep V3+check without PDR-1 escalation. |
| **4 (After Tier-2 Branch)** | **Tier-2 Semantic Interference (STALE-style, 20 tasks) + Multi-Module Feature Suite (15 tasks)** (ablating Setup-First and Interface-Change Broadcast vs. bare CLI & Agent Teams) | Owner's machine with git worktrees + signed-in `claude` & `codex` CLIs | **~$40–$75** | **Go:** Interface-Change Broadcast cuts combined-patch failures ≥60%; ≥1.5× wall-clock speedup on ≥2 independent modules at ≥2× lower `W` than peer-chat Agent Teams. |

*(Optional Run 5, only after Runs 1–4 succeed: 1 bounded live RRSI pilot via `src/turnrun_live.py` inside Docker containers on sealed scenarios, ~$20–$40 cap, to test automated harness search.)*

---

## 6. Sources & Verified URLs

- **Ringo Repo (Primary Code & Committed Evidence):** `SkylerLK510/Ringo` — `docs/evaluation/improvements/2026-10-26-lean-codex/calls.json`, `docs/evaluation/improvements/log.json`, `docs/reference/TOKEN-USAGE.md`, `docs/reference/LOCAL-WORKER.md`, `docs/architecture/CONTEXT-COMPACTION.md`, `docs/evaluation/DONE-BENCH.md`, `docs/evaluation/HANDOFF-BENCH.md`, `docs/research/EXPERIMENTS.md`, `cli/src/task.rs`, `cli/src/task_assignment.rs`, `cli/src/state_ledger.rs`, `cli/src/session_evidence.rs`, `cli/src/context_policy.rs`, `cli/src/verify_gate.rs`.
- **Yang et al. (Nov 2026):** *Context Has a Price: Adding and Removing Context for LLM Coding Agents under Prefix Caching* — https://arxiv.org/abs/2611.22238
- **Pinto (Dec 2026):** *Do AI-Generated Tests Verify Anything?* — https://arxiv.org/abs/2612.22284
- **Su, Diao et al. / NVIDIA (Nov 2025):** *ToolOrchestra: Elevating Intelligence via Efficient Model and Tool Orchestration* — https://arxiv.org/abs/2511.21689
- **Zhang et al. (Dec 2026):** *Breaking the Orchestration Monoculture: Training Generalizable LLM Agents via Multi-Orchestration RL (D-MORL)* — https://arxiv.org/abs/2612.24687
- **Liu et al. / Google DeepMind (Nov 2025 / Aug 2026):** *Budget-Aware Tool Use Enables Effective Agent Scaling (BATS)* — https://arxiv.org/abs/2511.17006
- **Li et al. (Dec 2025 / Jun 2026):** *Experience-Evolving Multi-Turn Tool-Use Agent with Hybrid Episodic-Procedural Memory (H-EPM)* — https://arxiv.org/abs/2512.07287
- **Bilal et al. (Feb / Jun 2026, ICML '26):** *What If We Allocate Test-Time Compute Adaptively?* — https://arxiv.org/abs/2602.01070
- **Prior MO-3 Core References Retained:** Lyu et al. (https://arxiv.org/abs/2611.33893), Xia et al. (https://arxiv.org/abs/2609.25396), Kim et al. Test-Time Scaling / PDR (https://arxiv.org/abs/2604.16529), Kim et al. Science of Scaling (https://arxiv.org/abs/2512.08296), Anthropic Institute Scaling Agents (https://www.anthropic.com/institute/scaling-agents), Fortuna & Bertalanic (https://arxiv.org/abs/2609.31563), SWE-Team-Bench (https://arxiv.org/abs/2611.38759).
