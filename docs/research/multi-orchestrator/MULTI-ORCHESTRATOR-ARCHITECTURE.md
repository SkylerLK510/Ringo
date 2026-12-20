# Multi-Agent, Multi-Orchestrator Architecture for Ringo

**Date:** December 20, 2026  
**Target Repository:** `SkylerLK510/Ringo` (analyzed read-only)  
**Design Goal:** Combine the strengths of multiple coding agents and specialized orchestrators while controlling token cost, context loss, and multi-agent failure modes — usable by people without extreme technical ability, and paired with an honest evaluation plan rather than unverified claims.

---

## 1. Executive Summary & Being Honest About "100x"

No multi-agent architecture can honestly claim to be **"100x better than anything on the market"** across the board today:

- **Model ceilings & Amdahl's law:** On single-file or tightly coupled coding tasks, a strong standalone agent already solves a high fraction of problems; parallelizing interdependent edits adds merge conflicts and coordination overhead rather than linear speedups.
- **Empirical warning from the literature:** Anthropic measured multi-agent systems at **~15× the token usage** of single-chat interactions and noted most coding tasks have fewer truly parallelizable subtasks than research ([Anthropic, 2025](https://www.anthropic.com/engineering/built-multi-agent-research-system)). The MAST study of 1,600+ traces found multi-agent benchmark gains are "often minimal" due to 14 recurring failure modes ([arXiv:2503.13657](https://arxiv.org/abs/2503.13657)). A 2026 study of 3,211 failed multi-round trajectories found failures are dominated by premature consensus, suppressed minority signals, and broken recovery *after* agents see peer responses ([arXiv:2610.32060](https://arxiv.org/abs/2610.32060)).
- **Ringo's own evidence:** Ringo's multi-judge Design Council cost ~7× the tokens of checks alone with no quality gain, whereas a bounded checked pipeline (V3) matched standalone Codex on HumanEval+ (147/154 vs 148/154) at **14.4× fewer tokens** and **2.2× fewer credits** (`docs/research/EXPERIMENTS.md`).

Where **order-of-magnitude gains (3×–15× on cost/tokens, major drops in silent "false-done" defects, and large usability gains)** *are* realistically achievable is in **how work is routed, isolated, verified, and improved over time**:

1. **Don't spawn a swarm by default.** Dynamically allocate orchestration complexity to task difficulty (MaAS-style query-dependent routing): 1 agent for simple edits, bounded checked loops for medium work, and parallel worktree orchestrators only when subtasks are genuinely independent.
2. **Orchestrate in deterministic code, not free-form chat.** Express multi-agent coordination as an inspectable, resumable task network / script (HTN-Orchestrate + Code as Orchestration) backed by an immutable evidence blackboard — never unstructured peer chatter.
3. **Verify at every boundary in code, with cross-vendor review.** Decisive pass/fail verdicts come from executable checks + cross-vendor review (`ringo check`), preventing premature convergence and self-preference bias.
4. **Improve the harness, not the weights, under strict regularization.** Use RRSI / Meta-Harness / ACE-style feedback loops that propose small, reversible updates with before/after evidence and human one-click approval.

---

## 2. Market & Research Landscape (as of December 2026)

### 2.1 Leading Products & Frameworks

| System | Orchestration Model | Strengths | Known Weaknesses / Costs | Source |
|---|---|---|---|---|
| **Claude Code — Subagents & Workflows** | Subagents report back to lead; **Dynamic Workflows** move the plan into an executable JS script that runs dozens/hundreds of agents in the background | Code holds loops/branching; intermediate results stay out of lead's context; resumable | Single-vendor; dynamic workflows require script generation & paid plans | [Claude Code Workflows](https://code.claude.com/docs/en/workflows) |
| **Claude Code — Agent Teams** | Lead session + independent teammates + shared task list + direct peer messaging | Good for parallel research/review, cross-layer modules, competing debug hypotheses | **Experimental, off by default**; significantly more tokens; known limits in session resumption, coordination, shutdown | [Claude Code Agent Teams](https://code.claude.com/docs/en/agent-teams) |
| **OpenAI Codex — Subagents** | Main agent spawns specialized parallel subagents (configurable per role/model) and collects summaries | Built-in by default; inspectable subagent threads; good for parallel exploration | Explicitly "consume more tokens than comparable single-agent runs"; single-vendor | [OpenAI Codex Subagents](https://developers.openai.com/codex/subagents) |
| **Cursor (3.2, Apr 2026)** | `/multitask` fleet of async subagents + isolated **git worktrees** per background branch + multi-root workspaces + Plan Mode | Clean isolation via worktrees; one-click move to foreground; human-editable plans | IDE-coupled; no cross-vendor code-decided verification receipt or regularized harness RSI | [Cursor 3.2 Changelog](https://cursor.com/changelog/04-24-26), [Plan Mode](https://cursor.com/help/ai-features/plan-mode) |
| **Cognition / Devin (Mar 2026)** | Reversed earlier pure single-agent stance ("Don't Build Multi-Agents", Jun 2025) to **Coordinator Devin + Managed Devins**, each in its own VM with shell & test runner | Each child verifies its own changes before reporting back; coordinator reads full child trajectories to improve future task breakdown | Heavyweight cloud VMs & ACU billing; closed ecosystem | [Don't Build Multi-Agents](https://cognition.ai/blog/dont-build-multi-agents), [Devin Manages Devins](https://cognition.ai/blog/devin-can-now-manage-devins) |
| **OpenHands** | Generalist sandboxed coding agent with event-stream architecture and agent delegation | Open-source, strong SWE-bench ecosystem, clean sandbox isolation | Delegation is relatively flat; lacks built-in cross-vendor verification or regularized RSI | [OpenHands (arXiv:2407.16741)](https://arxiv.org/abs/2407.16741) |
| **MetaGPT** | Assembly-line SOPs encoded as role prompts (PM, Architect, Engineer, QA) | Structured intermediate artifacts reduce naive chaining hallucinations | Rigid static pipeline; poor fit for dynamic, iterative repo work | [MetaGPT (arXiv:2308.00352)](https://arxiv.org/abs/2308.00352) |
| **LangGraph / MS Agent Framework / OpenAI Agents SDK** | Developer frameworks: supervisor hierarchies, agents-as-tools, handoffs, graph state machines | Flexible primitives for engineers building custom apps | Developer-facing SDKs, not ready-to-use end-user workspaces; no built-in verification receipts or cost-gated RSI | [LangGraph Supervisor](https://reference.langchain.com/python/langgraph-supervisor), [OpenAI Agents SDK](https://openai.github.io/openai-agents-python/multi_agent/), [MS Learn](https://learn.microsoft.com/en-us/training/modules/orchestrate-semantic-kernel-multi-agent-solution/3-understand-agent-orchestration) |

### 2.2 Key 2025–2026 Research Advances

- **HTN-Orchestrate ([arXiv:2610.22195](https://arxiv.org/abs/2610.22195)):** Two-layer multi-orchestrator using a Hierarchical Task Network. A global **Planner** tracks dependencies and *defers decomposition* until prerequisite results arrive; **local Orchestrators** schedule workers for leaf subtasks. Results propagate upward under AND semantics; failures trigger a rebuilt network. Beat ReAct, Agent Team, and DeepSeek Harness (+2.45 pts on BrowseComp, +4.69 pts on SUPERChem over Agent Team).
- **COS — Code as Orchestration ([arXiv:2612.03504](https://arxiv.org/abs/2612.03504)):** Expresses task coordination as an executable script run by a deterministic runtime, paired with a **fact store** of reviewed findings. When evidence fails to support a candidate answer, COS diagnoses the execution trace and regenerates the orchestration script. Beat ReAct, Frontier Agent, and DeepSeek Harness (+2.37 pts on BrowseComp, +21.67 pts on FrontierScience-Research).
- **MaAS — Multi-Agent Architecture Search ([arXiv:2502.04180](https://arxiv.org/abs/2502.04180), ICML '25 Oral):** Replaces one-size-fits-all multi-agent topologies with a query-dependent **agentic supernet** that allocates only the agents/tools each query needs — cutting inference cost to **6–45%** of existing multi-agent systems while improving accuracy by 0.54–11.82%.
- **Blackboard MAS ([arXiv:2507.01701](https://arxiv.org/abs/2507.01701)):** Agents read/write to a shared blackboard and a controller selects the next agent based on blackboard state, achieving competitive accuracy with fewer tokens than static/dynamic peer-chat systems.
- **MAS-Loop ([arXiv:2610.38946](https://arxiv.org/abs/2610.38946)):** Couples an Orchestrator with a trajectory-conditioned Refiner that localizes failures from execution traces and proposes bounded patches to agents, information flow, or config, then measures paired outcomes.
- **Multi-Agent Failure Taxonomies — MAST ([arXiv:2503.13657](https://arxiv.org/abs/2503.13657)) & Communication Failures ([arXiv:2610.32060](https://arxiv.org/abs/2610.32060)):** Show that peer-chat multi-agent systems fail most on verification, recovery, premature convergence, and minority-signal suppression.
- **Harness RSI — RRSI ([arXiv:2609.24972](https://arxiv.org/abs/2609.24972)), Meta-Harness ([arXiv:2603.28052](https://arxiv.org/abs/2603.28052)), Self-Harness ([arXiv:2606.09498](https://arxiv.org/abs/2606.09498)), Gated Modular Evolution ([arXiv:2611.22299](https://arxiv.org/abs/2611.22299)), GEPA ([arXiv:2507.19457](https://arxiv.org/abs/2507.19457)), ACE ([arXiv:2510.04618](https://arxiv.org/abs/2510.04618)):** Show that modular, regularized, regression-gated harness updates generalize out-of-distribution (RRSI: up to +4.3 OOD points at 30% fewer policy tokens; Self-Harness: held-in and held-out gains across 9 model–benchmark pairs; ACE: +10.6% on agents via incremental playbooks).

---

## 3. Proposed Architecture for Ringo: **Ringo MO-2** (Two-Tier Checked Multi-Orchestrator)

### 3.1 Core Design Principles

1. **Multi-orchestrator by specialization, not by nesting LLM chatter.** Instead of one bloated mega-agent or a noisy peer chatroom, a deterministic Rust **Root Control Plane** dispatches work to four specialized, bounded **Domain Orchestrators**, each running a tight, code-controlled loop.
2. **Escalating topology (MaAS principle):** Start at Tier 0 (single agent, zero orchestration overhead). Escalate to Tier 1 (checked build–verify loop) or Tier 2 (HTN parallel worktree orchestrators) *only* when task scope, file independence, or failure warrants it.
3. **Immutable Evidence & Fact Blackboard (Blackboard + COS + Ringo `evidence.rs`/`state_ledger.rs`):** Agents never rely on lossy summaries of what peers did. All constraints, file snapshots, tool outputs, and verified findings live in Ringo's content-addressed blackboard; only authenticated owner turns can add or supersede constraints.
4. **Code-decided Verification at Every Boundary:** Every worktree or subtask must pass deterministic checks + optional cross-vendor review (`ringo check`) before merging into the parent branch or closing a task. Minority dissent from a cross-vendor reviewer is preserved as a structured finding, never voted away by peer chat.
5. **Plain-language UX with progressive disclosure:** Non-technical users describe a goal in plain English, approve a readable plan only for big tasks, see live plain-language status, get a single "Checked & Done" receipt, and approve/rollback any harness improvement with one click.

### 3.2 Architecture Diagram

```mermaid
flowchart TB
    User["User (Plain-Language Goal / Approvals)"] --> UX["Plain-Language Shell / UI Layer<br/>(Plan Preview, Live Status, Receipts, Improvement Cards)"]
    UX --> Root["Tier 0: Deterministic Root Control Plane (Rust)<br/>Task Router · Budget & Deadline Enforcer · HTN Graph · Worktree Manager"]

    Root -->|"Simple edit / Q&A"| Fast["Fast Path: Single Agent<br/>(@auto receipt-routed)"]
    Root -->|"Large / multi-part goal"| PlanOrch["Orchestrator 1: Plan & Decompose<br/>(Deferred HTN Planner + Human Approval Gate)"]
    Root -->|"Parallel independent subtasks"| BuildOrch["Orchestrator 2: Build & Code<br/>(1 Worker per Git Worktree · Checked V3 Loop)"]
    Root -->|"Evidence / web / repo Qs"| ResOrch["Orchestrator 3: Research & Context<br/>(Bounded Search + Quote Verifier + Gateway Selection)"]
    Root -->|"Every edit / merge boundary"| VerOrch["Orchestrator 4: Verification & Merge<br/>(ringo check · Cross-Vendor Review · Conflict Resolver)"]

    PlanOrch <--> BB[("Shared Evidence & Fact Blackboard<br/>state_ledger.jsonl · evidence.rs · session_evidence.rs<br/>(Owner-Only Constraints · Content-Addressed Blobs · Reviewed Facts)")]
    BuildOrch <--> BB
    ResOrch <--> BB
    VerOrch <--> BB
    Fast <--> BB

    BuildOrch --> WT1["Worktree A (Claude / Codex / Local)"]
    BuildOrch --> WT2["Worktree B (Claude / Codex / Local)"]
    WT1 --> VerOrch
    WT2 --> VerOrch

    VerOrch --> Receipts[("Receipts & Traces Store<br/>ringo.check/2 · usage_ledger · shadow_labels")]
    Receipts --> Router["Receipt-Based Router (@auto)<br/>(Zero-Model-Call Escalation & Model Choice)"]
    Router --> Root

    Receipts --> RSI["Offline Regularized RSI Loop<br/>ACE Playbook Rules · GEPA/RRSI Policy · Meta-Harness Plans<br/>(Held-Out Gates + Regression Checks)"]
    RSI -->|"One-Click Approve / Rollback<br/>(releases.py)"| UX
```

### 3.3 Component-by-Component Design & Mapping to Ringo

| Component | Role & Mechanism | What Ringo Already Has | What to Build / Wire |
|---|---|---|---|
| **Tier 0: Root Control Plane** | Deterministic Rust state machine. Classifies request complexity (single-file edit vs. multi-module feature vs. research), enforces hard token/USD/wall-time budgets, manages HTN task graph and worktree lifecycle. Zero LLM calls for routing/gating. | `cli/src/task.rs` (atomic locked tasks), `cli/src/workspace.rs` (local/SSH/container targets), `cli/src/limits.rs`, `cli/src/usage_ledger.rs` | Add an **HTN DAG scheduler** (`cli/src/htn.rs`) with AND-semantics & deferred decomposition, plus a **Git Worktree Manager** (`cli/src/worktree.rs`) that creates/cleans isolated branches per leaf subtask. |
| **Shared Evidence & Fact Blackboard** | Single source of truth across all orchestrators and agents. Stores: (1) owner-authenticated constraints with supersession; (2) immutable file/artifact snapshots; (3) folded tool outputs (`ev:<hash>`) with on-demand MCP hydration; (4) reviewed facts that survive orchestration retries (COS pattern). | `cli/src/state_ledger.rs` (owner-only constraints + ECC), `cli/src/evidence.rs` (immutable snapshots), `cli/src/session_evidence.rs` (Tier-0 folding + `ringo context-server`), `cli/src/task_assignment.rs` (delta delivery), `cli/src/gateway/orchestrator.rs` (host-side relevance ranking) | Unify `session_evidence` and `evidence.rs` into a **task-wide Blackboard** shared across worktrees; add a `reviewed_facts` section (populated only by verified checks/reviews, never raw worker claims) so replanning keeps ground truth. |
| **Orchestrator 1: Plan & Decompose** | For non-trivial requests, produces a plain-language plan + dependency graph of subtasks (declaring expected file touch-sets so the Root knows which subtasks can run in parallel without merge conflicts). Defers decomposing later stages until prerequisite subtasks finish (HTN-Orchestrate). Pauses for user approval. | `prompts/plan.md`, `prompts/design.md`, PR #87 planner/builders in `src/workflow.py` | Expose an interactive **shell Plan-and-Approve flow** (default-on for multi-file tasks) that renders a concise checklist in plain language and lets the user edit or click/type "go" before spawning builders. |
| **Orchestrator 2: Build & Code (Worktree Workers)** | Runs one bounded worker per leaf subtask in its own git worktree (Cursor 3.2 / Devin pattern). Uses Ringo's checked V3 loop (`no_regression`, `protocol_repair`, bounded rounds) and local/cloud model selection. Workers cannot edit `.ringo/checks.json` without owner trust. | `src/workflow.py` (V3 loop, `no_regression`), `cli/src/local_agent.rs`, `cli/src/context_policy.rs` (price-aware fresh starts) | Connect leaf HTN nodes to isolated worktrees; require each worktree worker to pass its local checks before handing its diff to Orchestrator 4. Cap concurrent worktrees (default 2–3) to protect subscription rate limits. |
| **Orchestrator 3: Research & Context** | Handles open-ended codebase exploration or web research in parallel read-only sub-turns, returning verified, source-cited summaries + evidence IDs into the Blackboard so raw search/file dumps never bloat builder contexts. | `src/research.py` (quote-verified web research), `cli/src/gateway/` (read-only `select_read` / `batch_read`), `cli/src/tui/talk.rs` (`/discuss`) | Enable `RINGO_GATEWAY_ORCHESTRATOR` automatically once validated; allow Plan/Build orchestrators to request bounded read-only exploration passes that write citations to the Blackboard. |
| **Orchestrator 4: Verification & Merge** | Runs at every leaf completion and before final merge. Executes project checks + optional cross-vendor review (`ringo check`). Decides verdict in code (`done`, `not_done`, `needs_attention`, `unverified`, `blocked`). Preserves dissenting review findings verbatim (anti-consensus-failure per arXiv:2610.32060). On merge conflicts, spawns a single bounded merge-resolution turn followed by full re-check. | `src/check.py`, `cli/src/verify_gate.rs`, `src/donebench.py` | Add **integration-level check & merge gate** across worktree branches; turn checks-only verification on by default when a repo already has checks; surface plain-language receipt summaries. |
| **Receipt-Based Router & Escalator** | Zero-model-call routing across Claude, Codex, Antigravity, and local models (`@ollama`). Uses stratified `ringo.check/2` receipts (by `task_kind`, pass rate, priced cost) to pick the best-value agent per subtask, and escalates (e.g., local → standard cloud → cross-vendor review) only when checks fail. | `src/routing.py`, `cli/src/receipt_routing.rs` (`@auto`, 20-receipt floor, unpriced separation) | Extend `task_kind` with task-complexity tiers (single-file vs. cross-module) and add **automatic failure escalation** (e.g., if Agent A fails 2 check retries, offer or auto-escalate to Agent B from another vendor with the Blackboard intact). |
| **Regularized RSI & Playbook Layer** | Two-speed self-improvement: **(A) Fast, personal (ACE-style):** repeated user corrections & finding verdicts become proposed plain-language rules in `rules.md` or reusable `SKILL.md` skills; **(B) Slow, systemic (RRSI + Meta-Harness + MAS-Loop):** offline analysis of receipts/traces proposes bounded edits to prompts, routing thresholds, or orchestration plans, screened by regression + held-out checks, staged via `src/releases.py`. | `src/improve.py`, `src/turnrun_campaign.py`, `src/shadow_labels.py`, `skills/ringo-harness/references/learning.md`, `src/releases.py` | Add **in-shell correction detector** → plain-language rule suggestion card; wrap `improve.py` / RRSI finalists in a single **"Improvement Card"** (what changed, measured delta, cost, Approve / Roll back). Never auto-adopt. |

---

## 4. Non-Technical User Experience

A person with no knowledge of git worktrees, MCP, or agent topologies should experience four simple interactions:

1. **Just state the goal:** Type *"Add a CSV export button to the reports page and make sure existing exports still work."* No `@agent`, no flags, no JSON specs.
2. **Approve a plain-language plan (only when big):** For small tasks, Ringo just does it. For multi-file tasks, Ringo shows:
   > *"This touches 2 independent areas (backend export + UI button). I can work on both in parallel in isolated copies, then run your tests and have a second AI review the result. Estimated budget: ~2–4 turns. [Go] [Edit plan] [Just do it simply]"*
3. **See a single "Checked & Done" receipt:** Instead of raw logs or 50-line tool traces, Ringo finishes with:
   > *"Done. 14/14 tests passed. Reviewed by Codex (separate from Claude, who wrote it): 0 defects found. Cost: $0.18. [Show changes] [Undo]"*
   If a check fails, Ringo automatically retries (up to 2×) or offers to hand off to the other vendor with one click.
4. **One-click learning & safe rollback:**
   > *"You asked to use `pytest` instead of `unittest` twice. Save this as a standing rule for this project? [Yes] [No]"*  
   > *"Ringo tested a small tweak to its review instructions on your last 20 receipts: caught 2 more real bugs at 12% fewer tokens. [Try it] [Dismiss]"* (Backed by `releases.py` instant rollback.)

---

## 5. Defining "Better" & Falsifiable Hypotheses

Instead of "100x", we define **better** across six measurable axes:

| Dimension | Metric | Target vs. Named Baselines (Hypotheses to Test, Not Claims) |
|---|---|---|
| **Quality** | Pass rate on unseen hidden tests (repo-level & function-level) | Match or beat bare Claude Code & Codex on single-file tasks; **+5 to +15 percentage points** on multi-file/cross-layer tasks vs. single-session agents (by eliminating context rot & catching false-done drafts). |
| **Reliability** | False-done rate (agent claims done, hidden tests fail) & recovery rate | Cut false-done rate by **≥50%** vs. bare Claude Code / bare Codex (via `ringo check` + cross-vendor review + 1 fix turn). |
| **Token & Cost Efficiency** | Total tokens (including cached) & USD/credits per *solved* task | **2×–10× fewer tokens** than Claude Code Agent Teams / Codex multi-subagent runs on equivalent tasks, and **≤1.3×** bare single-agent cost on hard tasks (while beating single-agent pass rate). |
| **Wall-Clock Time** | End-to-end time to *verified* completion | **1.5×–2.5× faster** than sequential single-agent execution on tasks with ≥2 independent modules (via parallel worktrees). |
| **Usability** | Task completion rate & intervention count for non-expert users | Zero config files required; users complete multi-step coding tasks with **≤1 manual recovery** per task. |
| **Self-Improvement** | Out-of-distribution gain after RSI cycle | Positive paired gain on sealed holdout split with **≤0% net token increase** (Ringo's adoption rule) and 0 regressions on protected checks. |

---

## 6. Evaluation Plan

To prove whether Ringo MO-2 beats current tools — and by how much — every claim must clear preregistered bars:

### 6.1 Benchmarks (Frozen Splits: Dev / Validation / Sealed Holdout)
1. **Done Bench (Ringo's `src/donebench.py` on BigCodeBench-Hard):** Measures false-done recall, false-alarm rate, and post-fix hidden-test pass rate.
2. **SWE-bench Verified / Lite (multi-file repo bugs):** Standard head-to-head against bare Claude Code, bare Codex, and OpenHands.
3. **Terminal-Bench 2.0 (end-to-end CLI/dev tasks):** Same benchmark used by Meta-Harness and Self-Harness.
4. **Custom Cross-Layer Parallel Suite (private, 30+ tasks):** Tasks with 2–4 genuinely independent modules (e.g., API + UI + migration + tests) + integration tests, specifically to test HTN + worktree speedup and merge reliability.
5. **Handoff Bench (`src/handoffbench.py`):** Long-horizon conversation-only rule survival across compaction/orchestrator handoffs.
6. **Non-Technical Usability Study (10–15 real users, blind A/B):** Plain-language tasks comparing Ringo MO-2 vs. bare Claude Code / Cursor, measuring completion rate, confusion events, and time to verified result.

### 6.2 Baselines
- **B1:** Bare Claude Code (single session, default settings)
- **B2:** Bare Codex CLI (single session, default settings)
- **B3:** Claude Code Agent Teams / Dynamic Workflows (peer-chat & script multi-agent baselines)
- **B4:** Codex with Subagents enabled
- **B5:** Cursor `/multitask` with worktrees (where comparable on desktop tasks)

### 6.3 Required Ablations (Prove Every Piece Earns Its Tokens)
- **A1:** MO-2 without cross-vendor review (same-vendor review vs. checks-only)
- **A2:** MO-2 without HTN/worktree parallelism (sequential single-worktree)
- **A3:** MO-2 without the Blackboard (plain text handoff summaries)
- **A4:** MO-2 without `@auto` receipt routing (fixed single vendor)
- **A5:** MO-2 before vs. after one RRSI / ACE improvement cycle (tested on *sealed* holdout only)

### 6.4 Statistical & Accounting Rules (Matching Ringo's Existing Discipline)
- **Preregister bars & hashes** before the first live call (same pattern as `donebench.py` and `2026-10-29-v3-refine-mbpp.md`).
- **Full cost accounting:** Count *all* input, cached input, output, retries, reviews, planning calls, and failed attempts. Unknown cost reserves the full cap.
- **Statistics:** Minimum 3 repetitions per arm on dev to measure the noise band $\delta$; paired task-level bootstrap (10,000 resamples, 95% CI) + exact McNemar test on discordant pairs.
- **Adoption bar:** A component stays *only* if its paired quality CI lies above 0 within the cost budget, OR it reduces total cost/tokens significantly with non-inferior quality (95% upper harm bound < 2%).

---

## 7. Key Risks & Mitigations

| Risk | Why It Happens | Mitigation in Ringo MO-2 |
|---|---|---|
| **Token explosion** (15× multi-agent tax) | Spawning parallel agents on tasks that don't need them | Tier 0 defaults to 1 agent; parallel worktrees trigger only when Planner identifies ≥2 disjoint file sets; hard per-task token/USD cap. |
| **Merge conflicts & broken integration** | Parallel worktrees edit shared interfaces | Planner declares explicit file touch-sets; Orchestrator 4 runs full integration checks after merging; conflicts fall back to 1 bounded merge turn. |
| **Consensus / sycophancy failures** ([arXiv:2610.32060](https://arxiv.org/abs/2610.32060)) | Agents agree with a wrong peer instead of checking | No free-form peer voting; verdicts decided in code; cross-vendor reviewer sees the diff & check output, not peer persuasion; dissenting findings are preserved. |
| **RSI overfitting** (Ringo's own MBPP+ regression) | Tweaks fit recent failures and hurt unseen tasks | Strict dev/val/holdout splits; RRSI edit budget + pruner; AGCL harm bound; human approval + `releases.py` instant rollback. |
| **Prompt injection via rules/notes** | Untrusted text enters the Blackboard or `rules.md` | Owner-only trust boundary (`state_ledger.rs` G1/G2); 2 KB cap and delimiter neutralization (`ringo_skill.py`); checks file tampering blocked (`--trust-checks`). |
| **Subscription rate limits** | Parallel worktrees hit Claude/Codex plan caps | Concurrency cap (default 2–3); `/usage` pre-flight check before launching; cross-vendor fallback when one plan hits its limit. |

---

## 8. Next Research Steps (Highest Leverage)

1. **Run the already-built Done Bench live** (`src/donebench.py` on BigCodeBench-Hard): before building multi-orchestrator layers, verify whether cross-vendor `ringo check` actually clears its +0.10 recall bar over same-vendor review.
2. **Measure the Blackboard / `#158` compaction live:** benchmark `state_ledger.rs` + `session_evidence.rs` MCP hydration on Handoff Bench with large records (>100 KB) where reading the whole file is no longer trivial.
3. **Prototype HTN + Git Worktree Orchestrator on 10 cross-layer repo tasks:** measure actual merge-conflict rate, wall-clock speedup, and token overhead against single-session Claude Code and Cursor `/multitask`.
4. **Test ACE-style rule suggestions for overfitting:** measure whether user-approved `rules.md` / skill-memory notes improve precision on held-out repos without repeating the MBPP+ regression.
5. **Run one bounded live RRSI pilot** (`src/turnrun_live.py`) with fresh sealed scenarios to establish whether automated harness search beats hand-tuned Ringo policies in practice.
