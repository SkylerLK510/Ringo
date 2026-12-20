# Ringo MO-3 (v4): Refined Multi-Agent, Multi-Orchestrator Architecture

**Date:** December 20, 2026
**Target Repository:** `SkylerLK510/Ringo` (read-only audit; zero repo edits, zero API credits / paid model calls)
**Companion Buildable Spec:** [MO3-IMPLEMENTATION-SPEC-V2.md](MO3-IMPLEMENTATION-SPEC-V2.md)
**Supersedes:** [MULTI-ORCHESTRATOR-ARCHITECTURE-V3.md](MULTI-ORCHESTRATOR-ARCHITECTURE-V3.md)

---

## 1. Executive Summary & Honest Assessment of "100x"

Round 4 stress-tested MO-3 v3 against two strict standards: **(a) real failure modes in concurrent multi-worktree execution** and **(b) direct line-by-line verification against `SkylerLK510/Ringo`'s actual Rust codebase** (`cli/Cargo.toml`, `task.rs`, `state_ledger.rs`, `receipt_routing.rs`, `verify_gate.rs`, `cli/tests/gate_taskreport.rs`) under Skyler's **zero-API-credit** rule.

Being completely honest on **"100x better than anything on the market"**: no multi-agent architecture can legitimately claim a 100× overall multiplier without inventing numbers, because single-agent frontier models already solve many single-file tasks and Amdahl's law bounds parallel speedups on coupled code. What MO-3 v4 *does* achieve is an implementation-ready, subscription-native architecture whose offline invariants can be built and verified with zero paid calls, and whose live benchmark plan targets realistic, falsifiable gains: **3×–15× lower cost-weighted usage (`W`)** vs. peer-chat multi-agent tools, **≥50% fewer false-done/hollow-test/merge failures**, **+6 to +12 pts** on hard long-horizon tasks via Fresh-Context PDR-1, and **1.5×–3× wall-clock speedup** on genuinely multi-module work.

---

## 2. Architectural Weaknesses Found in v3 & Refinements Made in v4

| Weakness in v3 | Why It Breaks in Practice | v4 Architectural Refinement |
|---|---|---|
| **1. Disjoint write-globs miss read dependencies** | Node A writes `src/types.rs` and Node B only *reads* `src/types.rs` while writing `src/ui.rs`. Their `allowed_globs` are disjoint, yet Node B compiles against stale types if both run in parallel. | **Read-Dependency Barrier (`htn.rs`):** Check `A.allowed_globs ∩ B.readonly_globs`. When non-empty, either serialize `A → B` or enforce a **post-A rebase-and-recheck** on Node B before merge. |
| **2. API-USD assumption violates zero-API-credit rule** | v3's `BudgetTracker` showed `remaining_usd=0.28`, and `receipt_routing.rs` didn't handle subscription quota caps (`429` / window limits). Skyler runs Ringo on **subscriptions & local models only (zero API credits)**. | **Subscription-Native Budget & Rate-Limit Spillover:** Track cost-weighted usage **`W`** (`codex_credits` / `claude_weighted_tokens`, matching `TOKEN-USAGE.md`) and `/usage` quota headroom. Add a `RateLimited` HTN node state that preserves the worktree cleanly and spills over to the alternate subscription or pauses without losing work. |
| **3. Cross-worktree prompt injection via `ConcurrentDiffDigest`** | A worker diff (or malicious repo file) could contain delimiter breakouts like `</ringo_epoch_brief>` or fake instructions inside a symbol comment, hijacking sibling worktrees when broadcast. | **Strict Sanitization Boundary (`interface_digest.rs`):** Cap each digest at **≤4 KiB / ≤64 symbol lines**, strip control chars and XML/Ringo tags, emit only extracted signature lines (no raw comments/docstrings), and enforce owner-only constraint immutability. |
| **4. Non-atomic multi-worktree rollback for non-technical users** | v3 promised 1-click `[Undo]`, but merging 2–3 worktree commits sequentially without recording a pre-merge anchor makes rollback fragile if the user clicks Undo after merge. | **Atomic Merge & Undo Receipt (`worktree.rs` + `task.rs`):** Record `pre_merge_head_sha` and `merge_commit_sha` atomically under `task.lock` before updating the owner's checkout, so `[Undo]` cleanly reverts the entire multi-worktree change in one git operation. |
| **5. Hollow-Test Scanner false positives / missing cases** | Checking only `assert True` misses empty test bodies and deleted assertions, and could falsely flag legitimate helper tests. | **Hardened Deterministic Scanner (`verify_gate.rs`):** Check 4 specific diff-only patterns on added/modified test files: (1) trivial assertions (`assert True`, `assert!(true)`, `expect(true).toBe(true)`), (2) presence-only test bodies, (3) newly added skip/ignore attributes, (4) net deletion of assertions in existing tests—verified against both bad and clean test fixtures (AT-7). |
| **6. Crash/partial-write corruption in JSONL** | A killed worker mid-append to `state_ledger.jsonl` could leave a truncated final line that breaks subsequent reads. | **Atomic Temp-Rename + Truncated-Tail Recovery:** Use `task.rs`'s exact `0o600` + `O_NOFOLLOW` + `sync_all` + `rename` for `graph.json`, and ignore/log an incomplete trailing JSONL line without losing prior valid events. |

---

## 3. Spec Corrections Found Against `SkylerLK510/Ringo` (Read-Only Repo Audit)

Direct inspection of `cli/Cargo.toml`, `cli/src/lib.rs`, `cli/src/task.rs`, `cli/src/state_ledger.rs`, `cli/src/receipt_routing.rs`, `cli/src/verify_gate.rs`, and `cli/tests/gate_taskreport.rs` caught **five concrete buildability bugs** in v1 of the spec, all fixed in `mo3-implementation-spec-v2.md`:

1. **`LedgerEvent` serde tag mismatch (`cli/src/state_ledger.rs`):** Spec v1 wrote `#[serde(tag = "type")]`, but the real repo uses **`#[serde(tag = "event", rename_all = "snake_case")]`** and derives `PartialEq, Eq`. Fixed so existing `state_ledger.jsonl` files remain 100% backward-compatible.
2. **Locking uses Rust 2024 stdlib `File::lock()`, no new crates (`cli/Cargo.toml` + `cli/src/task.rs`):** `ringo-cli` is Rust **edition 2024** and already locks via `std::fs::File::lock()` with `0o600`, `libc::O_NOFOLLOW`, and `fs::symlink_metadata` symlink rejection on directories (`0o700` via `private_dir`). Spec v2 reuses this exact pattern with zero new `Cargo.toml` dependencies.
3. **`receipt_routing.rs` lacks deterministic chronological ordering for D-UCB:** `load_receipts()` iterates `fs::read_dir()` (arbitrary filesystem order) and `ReceiptRecord` has no timestamp field. Spec v2 adds `created_unix: Option<u64>` (parsed from receipt JSON or file `mtime`) and sorts by `(created_unix, dir_name)` before computing `gamma^(t-i)` decay—while preserving the existing guardrail *"never coerces missing or unpriced cost to $0.00."*
4. **Task ID format & crate import path:** Valid task IDs in `task.rs` are strictly 26 chars (`t-` + 24 hex digits), and integration tests in `cli/tests/` import `use ringo_cli::*;`. Spec v2's test fixtures match both.
5. **Subscription-native accounting (`W`) instead of API USD:** Aligned `BudgetTracker` and `ReceiptRecord` weighting with `TOKEN-USAGE.md` and `cli/tests/gate_taskreport.rs` (`codex_credits` / `claude_weighted_tokens`), enforcing zero API credits.

---

## 4. Next Step: Building the Offline Acceptance Test Suite

All 10 offline acceptance tests (**AT-1** through **AT-10**) are fully specified in [MO3-IMPLEMENTATION-SPEC-V2.md](MO3-IMPLEMENTATION-SPEC-V2.md) with exact fixtures, expected behaviors, and module targets. They require **zero model calls, zero API credits, and zero network access**, and are ready to be built on a branch in `SkylerLK510/Ringo` under `cli/tests/` alongside the corresponding Rust modules.
