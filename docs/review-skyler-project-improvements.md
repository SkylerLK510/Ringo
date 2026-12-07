# Project improvements after contributor fixes — architectural review

**Audience:** Skyler (maintainer), after merging **#125–#128** and while evaluating **#129–#133**.  
**Repo:** [SkylerLK510/Ringo](https://github.com/SkylerLK510/Ringo) · local clone `/home/joeblack/Documents/Ringo`  
**Date:** 2026-12-07  
**Scope:** Maintainability and architecture — not a line-by-line re-review of merged diffs.  
**Status:** Internal note only (do not auto-post to GitHub).

---

## Executive summary

Ringo’s **Rust shell + Python parity runtime** is production-minded on security and testing culture, but **layout, naming, and integration seams** lag the feature velocity of December merges. The highest-leverage follow-ups are:

1. **Land layout + agent↔agent messaging** (#129 + split PRs) instead of leaving #121–#124 closed without equivalent behavior on `main`. **Polylogue as a vendor is optional; peer messaging (MCP or equivalent) is not.**
2. **Fix the Rust gate compile gap** (`cargo test --tests` vs fmt/clippy) so parity tests cannot silently rot.
3. **Accept forward fixes #131–#133** for regressions introduced across #125–#127.
4. **Treat `examples/` and `local_worker/` as product surface**, not accidental folders.
5. **Finish modularizing Python** under `src/ringo/` with explicit packages for orchestration, agents, worker, and research.

---

## Blocking

### B1 — Integration tests may not build on developer toolchains while CI style jobs pass

On **`main`** (`a2132b0`) with **rustc 1.94.1**, `cd cli && cargo test --tests --no-run` fails in multiple gate fixtures (`gate_pipelines`, `gate_harness`, `gate_workflow`, …) with `Rng::pick`: `T = str` / `Sized` errors when picking from `&[&str]` pools. `gate_context` and `gate_findings` use a dedicated `pick(&[&str])` and are less affected; `gate_backends` still uses the generic form.

**CI gap:** `.github/workflows/tests.yml` runs **Rust 1.99.1** for `fmt` and `clippy` only. The **`cli` job** runs `cargo test` against gate targets but does **not** pin the same toolchain. If GA’s default rustc differs from a contributor’s 1.94.x, you can get **green CI + broken local `cargo test --tests`**, or the converse after a compiler change.

**Action:**

- One small PR: unify `Rng::pick` across gate files (match `gate_context.rs`: `fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str`, or `T: ?Sized` only where truly needed).
- Pin **one stable Rust version** for all `cargo test` jobs (same as fmt/clippy, or document `rust-toolchain.toml`).
- Add a **compile-only** workflow step: `cargo test --tests --no-run` on ubuntu + macOS so gate targets cannot fail to build while lib tests pass.

### B2 — Closed #122–#124 left `main` without layout, vendor polylogue, and MCP client

Issues **#121–#124** were closed without landing Joe’s branches; **#129** reopens **#122–#124** on current `main`. On **`main` today**:

- **33 root-level `*.py` modules** plus `ringo.py`, `harness.py`, `workflow.py` sprawl at repo root (`CONTRIBUTING.md` still describes this flat layout).
- **No `cli/src/mcp/`** — peer messaging and `/mcp` exist only on the reopen branch.
- **`vendor/deepiri-polylogue`** submodule workflow from #123 is not on `main`.

Until #129 (or equivalent) lands, documentation that references MCP/peers is **aspirational** on `main`. Treat **#129 + #130** as the real completion of the “multi-agent + layout” milestone, not optional cleanup.

### B3 — Known correctness gaps from #125–#127 need forward merges (#131–#133)

These are already split out; **accepting contributor fixes** is cheaper than re-discovering:

| Follow-up PR | Introduced by | Issue |
|--------------|---------------|--------|
| **#131** steer + `configured_mcps` | **#125** | Mid-turn **steer** used `names_connector()` with **empty** MCP list while **launch** used `names_connector_smart(..., configured_mcps)`. |
| **#132** `repair_runtime` missing asset | **#126/#127** | Binary-only `install/<commit>/` reports **Current** when manifest has **no asset** for the host triple — pipelines stay broken. |
| **#133** narrow auto-retry + opt-out | **#127** | Silent fresh-session retry from `calls == 0` heuristics; product-safety concern in reviews. |

---

## Important

### I1 — `examples/` is a **canonical spec pair**, not an examples library

**Today:** `examples/` contains exactly **`v3-claude.json`** and **`v3-codex.json`** — the same slugify tutorial spec with different `writer`/`judge` backends. No `README`, no negative specs, no council/review variants, no “minimal vs full” matrix.

**Verdict:** **Residue elevated to convention**, not a library. The folder name over-promises; docs (`README.md`, `GETTING-STARTED.md`, `CONTRIBUTING.md`, prereg MBPP study, `tests/native_gate.py`, `evalplus_study.py --template`) all **hard-pin** these two paths.

**What it should look like:**

```
examples/
  README.md                 # index: what each spec proves, how to run, expected cost/time
  work/
    slugify/
      base.json               # shared brief, files, checks (backend-agnostic)
      codex.json              # overlay: writer/judge backends
      claude.json
    README.md                 # “first run” path for GETTING-STARTED
  negative/                   # specs expected to fail checks (for harness tests)
    bad-protocol.json
  research/                   # pinned templates for evalplus_study (optional symlink)
```

**Concrete moves:**

- Add **`examples/README.md`** (even before splitting JSON) listing the two files, backends, and `ringo.py work --spec …` commands.
- Longer term: **`base.json` + thin overlays** to stop duplicating the slugify brief; point `native_gate.py` and `evalplus_study --template` at **`examples/work/slugify/codex.json`**.
- Contrast with **`vendor/deepiri-polylogue/examples/mcp/`**, which *is* a real multi-host example set — Ringo root `examples/` should not compete on name; consider renaming tutorial specs to **`specs/tutorial/`** and keeping `examples/` for **end-to-end shell recipes** (`.mcp.json` snippets, `ringo.py` invocations, polylogue cohesion) once #129 lands.

### I2 — `local_worker/` name vs actual responsibility

**`local_worker` is not “the worker for Ringo inference.”** It is a **standalone, loopback-only Ollama worker** with bubblewrap checks, ledger, and git worktrees — explicitly **no** cloud routing (`adapters.py` refuses non-`local` policy). The **primary** product path is **Claude/Codex (and peers) via the Rust shell**.

The name **`local_worker`** reads like “all execution that isn’t the shell,” which confuses new contributors (`docs/LOCAL-WORKER.md` is accurate but isolated).

**Clarification for docs:** “**Local**” means **local model endpoint + local sandboxed checks**, not “runs on the laptop instead of cloud agents.”

**Proposed module split** (after `src/ringo/` — see I3):

| Current | Proposed path | Role |
|---------|----------------|------|
| `local_worker/schemas.py` | `src/ringo/worker/contracts/` | Versioned assignment/result JSON, digests |
| `local_worker/config.py` | `src/ringo/worker/config.py` | Loopback policy, model pin |
| `local_worker/checks.py` | `src/ringo/worker/sandbox/checks.py` | bubblewrap / process isolation |
| `local_worker/workspace.py` | `src/ringo/worker/workspace.py` | worktree / snapshot |
| `local_worker/adapters.py` | `src/ringo/worker/inference/ollama.py` | Ollama NDJSON only |
| `local_worker/prompts.py` | `src/ringo/worker/prompts.py` | bounded prompt assembly |
| `local_worker/runner.py`, `ledger.py`, `durability.py` | `src/ringo/worker/runtime/` | orchestration + durability |
| `local_worker/cli.py`, `__main__.py` | `src/ringo/worker/__main__.py` | `python -m ringo.worker` |

Keep **thin compat** for one release: `local_worker` package re-exports from `ringo.worker` (or a `local_worker/` shim at repo root for `install.sh` inventory until bundles update).

**Do not** fold shell MCP tools, harness gates, or turnrun into this package — those belong under **`ringo.runtime`** (Python) and **`cli/`** (Rust).

### I3 — Repo root / Python layout: `src/ringo/` (#122 / #129) and next packages

**#129** moves ~30 modules under **`src/ringo/`**, thin **`ringo.py`** launcher, **`scripts/`** for benches, **`docs/benchmarks/`** for HarBenchmark — and teaches Rust **`runtime_home()`** / release inventory both layouts. That is the **mandatory first step**.

**Remaining sprawl after #129** (group by cohesion):

| Package (under `src/ringo/`) | Modules today | Notes |
|------------------------------|---------------|--------|
| **`ringo.cli_entry`** | `ringo.py` (launcher only) | Stays at root for installs |
| **`ringo.orchestration`** | `harness.py`, `workflow.py`, `pipelines.py`, `spec_runner.py` | File-work specs, plans, gates |
| **`ringo.backends`** | `backends.py` | Provider registry (Python side) |
| **`ringo.context`** | `context.py`, `findings.py` | Review context assembly |
| **`ringo.guardrails`** | `evaluate.py` (in part), `shadow_labels.py`, improvement-log coupling | Keep eval **research** separate from shell |
| **`ringo.session`** | `ledger.py` (if distinct from worker ledger) | Name collision → rename Python session ledger module |
| **`ringo.research`** | `research.py`, `evalplus_study.py`, `improve.py`, `improvement_log.py`, `evaluate.py` |
| **`ringo.turnrun`** | `turnrun*.py` (11 files) | Experimental campaigns — subpackage, not root |
| **`ringo.release`** | `releases.py`, `continuity.py` | Release + continuity gates |
| **`ringo.tools`** | `taskreport.py`, `latency.py`, `bench_latency.py`, `harbenchmark.py` | Reporting / bench utilities |

**Rust side:** `cli/src/rt/*` already mirrors Python; after Python moves, enforce **one naming map** in `docs/ARCHITECTURE.md` (new): `workflow.py` ↔ `rt/workflow.rs`, etc.

**Root hygiene rule:** No new top-level `*.py` except launchers and `install.sh`-listed shims; enforce in CONTRIBUTING + a small CI `test_layout.py`.

### I4 — MCP / multi-agent: gap after closing #121–#124

**On `main`**, multi-agent behavior is **in-shell peers** (`ask-server`, `Session::peers`, `names_agent_smart`, Codex/Claude tool allowlists) — not a **peer plane** across MCP hosts.

**#129** adds:

- `cli/src/mcp/{mod,client,config}.rs` — stdio JSON-RPC, config merge, approve/connect
- Polylogue auto-register from `vendor/deepiri-polylogue` or PATH
- `/mcp`, `/message @agent`, turn-start **polylogue_turn_aware** injection

**What a real peer plane still needs** (beyond #129):

| Layer | Gap | Target |
|-------|-----|--------|
| **Identity** | Ringo agents are names in one shell; polylogue uses provider-prefixed identities | Stable **`ringo-{agent}`** + room id documented; test vectors in `engine.rs` |
| **Transport** | Polylogue bridge is optional; no fallback when vendor missing | `doctor` explains “peers available: in-shell only vs polylogue” |
| **Policy** | MCP servers require `/mcp connect` approval — good | Persist approvals in settings transaction; **reload** when `.mcp.json` changes |
| **Steering** | #125 connector heuristics + #131 steer fix | Same **`configured_mcps`** on **routing**, **steer**, **warm pool** |
| **Testing** | `cargo test --lib mcp::` on branch | Add **gate_mcp.rs** parity (fake stdio server) + CI job with submodule init |
| **Parity with Polylogue examples** | Vendor has rich `examples/mcp/` | Ship **`examples/mcp/ringo.json`** snippet in Ringo docs pointing at polylogue |
| **Cross-host delegation** | No signed delegate / wake loop in Ringo | Document using polylogue **`delegate_submit`**; optional future: native delegate watcher |

**Process lesson:** Closing #124 “with concerns” without landing an alternative left **docs/implementations diverged** — reopen via #129 is the right move; **merge #129 before** more base-prompt or compaction work touches `lib.rs` / `agent_command.rs`.

### I5 — #125–#128 systemic process lessons

| Pattern | Where it showed up | Lesson |
|---------|-------------------|--------|
| **Heuristic duplicated in two code paths** | #125 `configured_mcps` in launch but not steer | Any “smart detection” needs **one Session-scoped API** used by launch, steer, warm pool, `/context` |
| **Release train PR** | #126 (updater + shell + fmt + compaction) | Split **security/updater**, **UX/shell**, **refactor/fmt** for bisect/rollback |
| **“Current” when repair impossible** | #126/#127 `repair_runtime` | **Fail loud** when `ringo.py` missing and no asset; never silent Current |
| **Aggressive session reset** | #126/#127 `is_unresumable_session_error` | Prefer **provider error templates** over substring conjunctions |
| **Silent auto-retry** | #127 | Whitelist reasons + **setting** (`/settings` or env) + `SHELL.md` — #133 direction |
| **Compaction policy revision** | #128 `REVISION` 1→3 | Document non-comparability in experiment runbooks |
| **Merged without live validation** | #128 adaptive handoffs | Mark feature **experimental** in USER-GUIDE until metrics |
| **Contributor PRs closed vs merged** | #121–#124 | If nacking, **land equivalent** or keep open; soft-close creates duplicate work (#129) |

---

## Suggestions

### S1 — Vendor breakdown UX (#125)

`BaseBreakdown::format_detail` can show `vendor ~0.0k` when estimates exceed measured base — add clamp or “vendor unmeasured” footnote in `/context`.

### S2 — Codex `rules.md` parity (#125)

When user owns `developer_instructions`, document one-line asymmetry vs Claude in USER-GUIDE or `/context` footnote.

### S3 — MCP discovery best-effort (#125)

Document line-scan limits in `base_prompt.rs`; optionally refresh `configured_mcps` on config mtime change.

### S4 — `install.sh` / `RINGO_RELEASE_URL` (#126)

Document `file://` as dev-only; consider ignoring off-HTTPS when not in test/child session.

### S5 — `ringo doctor` tested agent versions (#126)

Surface pinned vs held agent versions when auto-update holds.

### S6 — Greeting fast path (#128)

Document bare `hi`/`hello`/`hey` local replies in USER-GUIDE.

### S7 — CONTRIBUTING map

Update repository table when #129 lands; add **required commands** table: Python unittest, `cargo test --lib`, `cargo test --tests --no-run`, gate_context on macOS.

---

## Paste-ready GitHub comments (PRs #125–#128)

Use on the **merged PR threads** for audit trail (or on follow-up issues linking to #131–#133).

### PR #125 — `cli/src/lib.rs` (~688–690, ~2159)

> **Important:** `configured_mcps` is only threaded through `launch_agent`, but `names_connector_allowed` always passes `&[]`, and `steer()` uses `names_connector()` for the connector gate. Natural prompts naming a **locally configured MCP** work on a fresh turn but **steering** the same text into a running solo turn fails without connector mount.  
> **Fix:** #131 — use `names_connector_smart(text, &self.paused_connectors, &self.configured_mcps)` in `steer` (and document that free `names_connector()` is test-only).

### PR #125 — `cli/src/base_prompt.rs` (`format_detail`)

> **Important:** `vendor ~` uses `measured_base.saturating_sub(est_tokens())` with `bytes/4` estimates. When provider `base` is smaller than appended sections, users see `vendor ~0.0k` beside non-zero `rules.md` / `CLAUDE.md` lines. Consider “vendor unmeasured” or omit vendor segment when `est_tokens >= measured_base`.

### PR #126 — `cli/src/updates.rs` (`repair_runtime`)

> **Important:** When the host triple has **no manifest asset**, returning `Current` if `ringo.py` is missing leaves pipelines dead with no signal. **Fix:** #132 — `Failed("runtime incomplete … no prebuilt for {triple}")`.

### PR #126 — PR conversation (process)

> **Process:** This merge is a release train (updater, shell safety, compaction, rustfmt). Future batches: split **updater/release**, **shell UX**, **refactor/fmt** so cherry-pick and bisect stay feasible.

### PR #127 — `cli/src/tui.rs` (auto-retry)

> **Product safety:** Auto-retry replays `job.title_full` when `retry_fresh` without confirmation. `calls == 0` does not prove the provider did nothing externally. **Fix direction:** #133 — whitelist unresumable reasons + opt-out setting + `SHELL.md` documentation.

### PR #127 — `cli/src/updates.rs` (`repair_runtime` scope)

> **Important:** Repair only runs when `ringo_home() == install/{commit}`. Custom `RINGO_HOME` trees without `ringo.py` still need manual reinstall — worth one README/install bullet.

### PR #128 — `cli/src/context_policy.rs` (`REVISION`)

> **Important:** `REVISION` 3 changes continuation and continuity guards materially. Note in `TOKEN-USAGE.md` / experiment runbooks that pre-`f71e363` decision rows are not comparable.

### PR #128 — `cli/src/context_policy.rs` (`is_continuation`)

> **Important:** Dropping the ≤3-word continuation rule changes muscle memory (`ok`, `go`). Consider a first-time `/compaction` hint when adaptive fresh-starts on 1–2 word prompts.

### PR #128 — `cli/src/conversation_record.rs` (archive write failure)

> **Suggestion:** Engine test: `decide` chose Fresh but archive write fails → assert resume path, no `started_fresh`, thread id unchanged.

---

## Paste-ready project-level note (issue or discussion)

> **Architecture follow-up (post #125–#128)**  
>  
> 1. **Land #129 + #130** to complete layout (`src/ringo/`), polylogue vendor, and MCP client closed out from #122–#124.  
> 2. **Merge #131–#133** for steer/MCP, updater repair honesty, and auto-retry guardrails.  
> 3. **CI:** pin Rust for all `cargo test` jobs; add `cargo test --tests --no-run` — `gate_*` currently fail to compile on rustc 1.94.x on `main` while fmt/clippy use 1.99.1.  
> 4. **`examples/`:** two JSON files are tutorial specs, not a library — add README and split base/overlays; consider `specs/tutorial/`.  
> 5. **Rename/split `local_worker`** → `ringo.worker` (sandbox + Ollama inference only); keep cloud agents in `cli/`.  
> 6. **Next Python packages:** `orchestration`, `turnrun`, `research`, `release` under `src/ringo/`.  
> 7. **Peer plane:** in-shell `ask-server` is not cross-host — document polylogue path and add gate tests + `examples/mcp` for Ringo.

---

## Priority order — next five refactors

| Priority | Refactor | Rationale | Depends on |
|----------|----------|-----------|------------|
| **1** | **Merge #129 (layout + MCP + polylogue) + #130 (`/use`)** | Unblocks honest docs, release bundles, and multi-agent story | Contributor review |
| **2** | **Merge #131–#133 + gate `Rng::pick` compile fix** | Closes known regressions; restores `cargo test --tests` | #129 ideally first for fewer conflicts |
| **3** | **CI: single pinned Rust + `cargo test --tests --no-run`** | Stops fmt-green / gates-don’t-build drift | Small PR, can parallel #2 |
| **4** | **`examples/` → documented tutorial specs** (README + base/overlay JSON) | Every study and native_gate pins these paths | None |
| **5** | **`local_worker` → `src/ringo/worker/` split** (contracts / sandbox / inference / runtime) | Naming and boundaries match product architecture | #129 `src/ringo` |

**Next five after those:** (6) `ringo.turnrun` subpackage extraction, (7) `ringo.orchestration` for harness/workflow/pipelines, (8) `docs/ARCHITECTURE.md` Rust↔Python map, (9) `gate_mcp.rs` + submodule CI init, (10) session-scoped MCP config reload.

---

## Appendix — evidence (local)

```text
# main @ a2132b0, rustc 1.94.1
cd cli && cargo test --tests --no-run
# → errors in gate_pipelines, gate_harness, gate_workflow (Rng::pick / str Sized)

# CI (tests.yml): rust 1.99.1 — fmt + clippy only
# cli job: cargo test --lib --bins $gate_tests (full compile of tests required for pass)
```

```text
# examples/
examples/v3-claude.json
examples/v3-codex.json
# (no README)

# root Python modules on main: 33 × *.py + ringo.py launcher
```

---

*Review completed for parent agent handoff. Complements `docs/reviews-pr-125-128.md` and `docs/STATUS-joe-prs-2026-12-07.md`.*