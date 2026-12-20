# Ringo MO-3 Implementation Specification

**Date:** December 20, 2026  
**Target Repository:** `SkylerLK510/Ringo` (Rust CLI `cli/src/` + Python reference `src/`)  
**Status:** Implementation-ready design specification (read-only round; not yet applied to any branch)

---

## 1. Architectural Invariants (Non-Negotiable)

1. **Deterministic Rust Root Control Plane:** Only Rust code in `cli/src/` spawns worktrees, schedules HTN nodes, enforces budgets, or gates merges. Child agents inherit `RINGO_CHILD=1` and cannot launch nested Ringo instances or invent approval loops.
2. **Append-Only Prefix Stability (`arXiv:2611.22238` + `TOKEN-USAGE.md`):** Because cached reads cost **0.05×** uncached input on Claude 5.5 and Codex GPT-6.1 Sol (20× cheaper), never mutate or mask already-sent turns inside an active warm thread. Fold large tool outputs *at ingestion* (`session_evidence.rs`), append `ConcurrentDiffDigest` and `BudgetTracker` strictly at the tail of the next turn, and compact only at a true Fresh-Context Epoch boundary.
3. **Owner-Only Constraint Trust Boundary:** Only authenticated owner turns (`state_ledger.rs` G1/G2) or explicit `TaskUpdate` commands may add, replace, or supersede constraints. Worker claims remain attributed notes until verified by `task_check.rs` or `verify_gate.rs`.
4. **Ringo Negative-Result Prohibitions (`EXPERIMENTS.md` §10):** No weak-model writers or reviewers (Luna failed 12/12 review runs); no default multi-judge voting/Council; no always-high reasoning effort; no writer-seeded `codex exec fork` for reviewers; no default auto-generated spec tests; no unguided 2-draft sampling (V2K).

---

## 2. File & Module Change Map

| Path | Action | Summary of Changes |
|---|---|---|
| `cli/src/blackboard_lock.rs` | **New** | Advisory `flock` helper enforcing strict global lock order: `task.lock` → `blackboard.lock` → `worktree.lock`. |
| `cli/src/state_ledger.rs` | **Modify** | Support task-root binding (`tasks/<task_id>/blackboard/state_ledger.jsonl`); wrap append/read with `blackboard.lock`; add `LedgerEvent::AddInterfaceContract`, `LedgerEvent::AddConcurrentDiffDigest`, and `LedgerEvent::AddRolloutDistillate`. |
| `cli/src/session_evidence.rs` | **Modify** | Support task-root binding (`tasks/<task_id>/blackboard/evidence/`); wrap `ingest` and index appends with `blackboard.lock` so concurrent worktrees safely share `ev:<hash>` blobs without races. |
| `cli/src/task.rs` | **Modify** | Bump `SCHEMA_VERSION` to `3` (backward-compatible `#[serde(default)]`); add `htn_graph_path: Option<String>` and `active_worktrees: Vec<WorktreeRef>` to `Task`. |
| `cli/src/task_assignment.rs` | **Modify** | Extend `RequiredState` with `interface_contract`, `concurrent_diff_digests`, and `rollout_distillate` (all `#[serde(default, skip_serializing_if = "Option::is_none")]`); append 1-line `BudgetTracker` footer at turn tail. |
| `cli/src/worktree.rs` | **New** | Ephemeral git worktree lifecycle (`create`, `status`, `merge_into_staging`, `cleanup`, `prune_orphans`), checks-file tampering guard (`.ringo/checks.json`), and clean teardown on `SIGINT`/cancel. |
| `cli/src/interface_digest.rs` | **New** | Zero-LLM-call diff parser extracting added/modified/removed public symbols, function signatures, structs/interfaces, and HTTP/CLI routes from `git diff --unified=0`. |
| `cli/src/htn.rs` | **New** | Deterministic Hierarchical Task Network scheduler: Tier 0/1/2 classifier, Setup-First gate, disjoint touch-set validator, concurrency cap (default 2, max 3), stagnation detector → Fresh-Context PDR-1 trigger. |
| `cli/src/verify_gate.rs` | **Modify** | Add worktree-local check mode + staging-branch integration check mode; add deterministic **Hollow-Test Scanner** (`arXiv:2612.22284`) flagging trivial assertions when tests are added/edited; preserve dissenting cross-vendor findings in `GateRecord`. |
| `cli/src/receipt_routing.rs` | **Modify** | Upgrade static receipt averaging to **Discounted-UCB (D-UCB)** (`arXiv:2612.24687`, decay `gamma = 0.95`) over `(task_kind, tier, vendor)` once `n >= 20` receipts exist. |

---

## 3. Exact Data Formats & Rust Structs

### 3.1 Task-Scoped Unified Blackboard Directory Layout
```text
<ringo_state_root>/tasks/<task_id>/
  task.json                        # Existing TaskStore atomic record (schema_version = 3)
  task.lock                        # Lock #1 in hierarchy
  blackboard/
    blackboard.lock                # Lock #2 in hierarchy
    state_ledger.jsonl             # Append-only LedgerEvent stream (G1/G2/G3 + contracts + digests)
    compaction_receipts.jsonl      # SHA-256 signed CompactionInvariantReceipt records
    evidence/
      index.jsonl                  # Append-only EvidenceEntry index
      blobs/<sha256_prefix>.txt    # Content-addressed immutable tool-output blobs (ev:<hash>)
  htn/
    graph.json                     # Atomic HTN DAG state + node statuses
    worktree.lock                  # Lock #3 in hierarchy
    worktrees/<node_id>/           # Detached git worktree checkout (outside owner checkout)
```

### 3.2 New `LedgerEvent` Variants (`cli/src/state_ledger.rs`)
```rust
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LedgerEvent {
    // Existing PR #158 variants (unchanged):
    AddConstraint { id: String, kind: ConstraintKind, text: String, turn: u32 },
    SupersedeConstraint { id: String, by_turn: u32, reason: String },
    AddRefuted { id: String, claim: String, witness_ref: String, turn: u32 },
    TrackFile { path: String, blob_sha: Option<String>, turn: u32 },

    // New MO-3 variants:
    AddInterfaceContract {
        contract_id: String,        // e.g. "ic-001"
        revision: u64,
        frozen_by_turn: u32,
        touch_sets: Vec<NodeTouchSet>,
        symbols: Vec<ContractSymbol>,
        contract_sha256: String,
    },
    AddConcurrentDiffDigest {
        digest_id: String,          // e.g. "cd-nodeA-1"
        source_node_id: String,
        base_commit: String,
        head_commit: String,
        changed_files: Vec<String>,
        symbol_changes: Vec<SymbolChange>,
        evidence_ref: String,       // "ev:<hash>" pointing to full diff in SessionEvidenceStore
        created_unix: u64,
    },
    AddRolloutDistillate {
        distillate_id: String,      // e.g. "rd-nodeA-attempt1"
        node_id: String,
        author_vendor: String,      // "claude" | "codex" | "local"
        attempt: u32,
        failing_check_cmd: String,
        failing_check_evidence: String, // "ev:<hash>"
        refuted_ids: Vec<String>,   // References to RefutedHypothesis.id (G3 witness-linked)
        diff_stat: String,          // Compact "3 files changed, +42/-11"
        created_unix: u64,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NodeTouchSet {
    pub node_id: String,
    pub allowed_globs: Vec<String>,
    pub readonly_globs: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ContractSymbol {
    pub file: String,
    pub kind: String,               // "fn" | "struct" | "trait" | "class" | "route" | "type"
    pub signature: String,          // Single-line canonical signature
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SymbolChange {
    pub file: String,
    pub change_kind: String,        // "added" | "modified" | "removed"
    pub before: Option<String>,
    pub after: Option<String>,
}
```

### 3.3 `RequiredState` Extension (`cli/src/task_assignment.rs`)
```rust
// Added to existing RequiredState (backward-compatible via serde defaults):
#[serde(default, skip_serializing_if = "Option::is_none")]
pub interface_contract: Option<String>,          // Compact rendered contract (included in initial prefix)
#[serde(default, skip_serializing_if = "Option::is_none")]
pub concurrent_diff_digests: Option<Vec<String>>, // Appended at tail as Delta before worker finalizes
#[serde(default, skip_serializing_if = "Option::is_none")]
pub rollout_distillate: Option<String>,          // Included ONLY on Fresh-Context PDR-1 restart
```

### 3.4 Append-Only Budget Tracker Footer (`arXiv:2511.17006`)
Appended as the final line of every worker prompt (never altering earlier prefix bytes):
```text
[ringo_budget turn=2/4 remaining_usd=0.28 checks=2_failing worktree=wt-backend]
```

---

## 4. Scheduling, Worktree, and Verification Rules

### 4.1 Tier Classifier & Setup-First Gate (`cli/src/htn.rs`)
1. **Tier 0 (Single `@auto` Agent):** Default when request mentions ≤1 file/area, no explicit multi-component feature, and no prior check failure. Injects a 1-sentence self-check cue (*"Before finishing, run the project's check command and inspect edge cases"*), then runs `verify_gate.rs`.
2. **Tier 1 (Checked V3 + Fresh-Context PDR-1):** Triggered when Tier 0 fails `verify_gate.rs`, or task is single-module but multi-file/complex.
   - **Stagnation Detector:** If 2 consecutive edit turns do not reduce the count of failing checks (or produce identical check error hashes), stop resuming the warm thread.
   - **PDR-1 Escalation:** Record `LedgerEvent::AddRefuted` (linked to failing check `ev:<hash>`) + `AddRolloutDistillate`, then start a **fresh-context** turn on the **alternate vendor** (Claude ↔ Codex) capped at 1 PDR-1 attempt unless the user approves more.
3. **Tier 2 (Setup-First Contract-Locked Parallel Worktrees):** Triggered *only* when the Setup Pass (1 agent using read-only `cli/src/gateway/`) emits an HTN plan with **≥2 leaf nodes whose `allowed_globs` are pairwise disjoint**, and the user clicks **[Go]** on the plain-language plan card.
   - **Concurrency Cap:** `min(disjoint_ready_leaves, config.max_parallel_worktrees)` where default `max_parallel_worktrees = 2` (hard max `3`), pre-flight checked against `/usage` rate limits.
   - **Deferred Decomposition:** Non-leaf Stage-2 nodes remain `PendingDecomposition` until all prerequisite Stage-1 nodes reach `Verified` (AND-semantics).

### 4.2 Worktree Lifecycle & Merge Rules (`cli/src/worktree.rs`)
1. **Create:** `git worktree add --detach <state>/htn/worktrees/<node_id> <base_sha>`. Record `WorktreeRef` in `Task` under `task.lock`.
2. **Touch-Set Enforcement (Post-Turn):** Before accepting a worktree's output, run `git diff --name-only <base_sha>`.
   - If `.ringo/checks.json` or any check script changed without `--trust-checks`, verdict = `Blocked`.
   - If a file outside `allowed_globs` changed, emit a warning and require Integration Gate reconciliation.
3. **Interface-Change Broadcast:** When node `A` passes local `task_check.rs`, run `interface_digest::extract(&diff)` (regex/line-based extractors for Rust `pub fn/struct/enum/trait`, Python `def/class`, TS/JS `export function/interface/type/class`). If `symbol_changes` is non-empty, append `AddConcurrentDiffDigest` to `state_ledger.jsonl`. Any sibling node `B` still running receives the digest as an append-only Delta message on its next turn (or gets 1 reconciliation turn if it already finished before `A`).
4. **Topological Merge & Cross-Vendor Gate:** Create ephemeral staging branch from `<base_sha>`, cherry-pick/merge verified worktree commits in HTN topological order, run full integration `task_check.rs` + **Hollow-Test Scanner** + **one** cross-vendor `ringo check`.
   - If merge conflict or integration test failure occurs: run at most **1 bounded merge-repair turn** with the frozen contract + both diffs. If still failing, surface exact receipt to user and leave owner's working tree untouched.
5. **Cleanup:** On completion, cancellation, or startup crash recovery, prune worktrees via `git worktree remove --force` + `git worktree prune`.

### 4.3 Hollow-Test Scanner (`cli/src/verify_gate.rs`)
When `git diff` adds or modifies test files (`*test*`, `*_spec.*`, `tests/**`):
- Deterministically flag (as `needs_attention` warning in `GateRecord`, zero LLM calls):
  1. Trivial assertions (`assert True`, `assert!(true)`, `expect(true).toBe(true)`, or test functions whose *only* assertions are `is not None` / `toBeDefined()`).
  2. Disabled/skipped tests added in the diff (`@pytest.mark.skip`, `#[ignore]`, `.skip(`).
  3. Weakened existing assertions (deleted assertion lines in existing tests without replacement).
- Optional (when project has a fast <10s test suite and user enables `--mutation-check`): run a 1-mutant sanity check on modified functions.

### 4.4 Discounted-UCB Receipt Router (`cli/src/receipt_routing.rs`)
For each `(task_kind, tier)` once total receipts `N >= 20`:
- Maintain exponentially discounted counts `N_t(a) = sum(gamma^(t-i) * 1[a_i=a])` and discounted pass rewards `R_t(a)` with `gamma = 0.95`, where reward = `1.0` if `verdict == done` else `0.0`, penalized by normalized cost `lambda * W_norm`.
- Pick `argmax_a (R_t(a)/N_t(a) + c * sqrt(ln(N_t) / N_t(a)))` with `c = 0.5`. Automatically adapts when vendor models update, with zero LLM calls.

---

## 5. Offline Acceptance Test Matrix (Zero Paid Model Calls)

Every test below runs deterministically in `cargo test` / `pytest` with stand-in agents (same pattern as `tests/test_donebench.py` and `cli/tests/gate_taskreport.rs`):

| Test ID | Module | What It Verifies | Pass Criterion |
|---|---|---|---|
| **AT-1** | `blackboard_lock.rs` + `state_ledger.rs` + `session_evidence.rs` | 4 concurrent threads/processes simultaneously ingesting `ev:<hash>` blobs and appending `LedgerEvent`s | 0 lost writes, valid JSONL on every line, identical SHA-256 blob hashes, ECC receipt passes |
| **AT-2** | `task_assignment.rs` | Prefix stability under warm thread: verify bytes `0..prefix_len` are byte-identical across Turn 1 and Turn 2 when a `ConcurrentDiffDigest` and `BudgetTracker` are appended | `turn2_prompt.starts_with(turn1_prefix)` is strictly `true` |
| **AT-3** | `htn.rs` | Disjoint touch-set validation & Setup-First gate | Overlapping globs (`src/api.rs` in both nodes) are rejected from parallel fan-out and serialized; concurrency never exceeds `max_parallel_worktrees` |
| **AT-4** | `htn.rs` | Stagnation detector → Fresh-Context PDR-1 transition | Two consecutive turns with identical failing check hash trigger `AddRefuted` + `AddRolloutDistillate` and switch vendor on fresh context |
| **AT-5** | `worktree.rs` | Isolation, `.ringo/checks.json` tamper block, and crash-recovery pruning | Owner checkout stays clean during worker runs; editing `.ringo/checks.json` returns `Blocked`; simulated crash leaves 0 orphan worktrees after `prune_orphans()` |
| **AT-6** | `interface_digest.rs` | Rust, Python, and TypeScript public signature change extraction | Renamed/changed parameter in `pub fn`, `def`, and `export function` emits exact `SymbolChange { before, after }` and broadcasts to sibling node |
| **AT-7** | `verify_gate.rs` | Hollow-Test Scanner + Dissent Preservation | Diff adding `assert True` or `#[ignore]` triggers `needs_attention` warning; cross-vendor dissenting finding is never dropped from `GateRecord` |
| **AT-8** | `receipt_routing.rs` | D-UCB adaptation under simulated vendor shift | When Vendor B improves from 50% → 95% pass rate after receipt #40, D-UCB switches to Vendor B within ≤15 receipts while static average lags |
