# Ringo GUI Modes Architecture: Normal vs. Experimental

**Status:** design proposal, 26 December 2026. No GUI code is implemented by this document. Code references are to `origin/main` at `d3b4cef`.

This document defines the SOLID architecture for splitting Ringo (wired into the shared Rust engine first and surfaced in the native GPUI desktop app) into two user-facing execution modes:

- **Normal Mode:** A calm, fast, low-overhead control plane over unmodified vendor CLIs (`claude`, `codex`, ACP agents), combining the ergonomics of [T3 Code](https://github.com/pingdotgg/t3code) with Ringo's native Rust/GPUI speed, plan-limit routing, prompt-cache visibility (`#251`), and **low-risk, verified cost-saving wins** that do not disturb native tool behavior or prompt caching. It keeps what Ringo does by default today, adaptive handoffs included.
- **Experimental Mode:** An opt-in proving ground on the exact same control plane for Ringo's custom tooling (`ringo do`), the opt-in context features (picked records, the epoch brief, folding of long command output), boundary-aware provider handoffs, and sandboxed local models (Ringo Coder).

This proposal complements [Desktop app](DESKTOP-APP.md), [Coding app parity plan](CODING-APP-PARITY-PLAN.md), and [Idle efficiency](IDLE-EFFICIENCY.md). It preserves every core invariant: native GPUI on Metal, in-process `ringo_cli`, zero Electron/Chromium, zero stored provider logins, explicit opt-in API-key billing (`#248`), zero busy-polling, and honest token accounting.

**Names used here.** Some exist in the code today and some are proposals:

| Name | Today |
| --- | --- |
| `AdapterCapabilities`, `AdapterProtocol`, `WarmPool`, `KeepAwake`, `TaskStore`, `SessionEvidenceStore` | In `cli/src` |
| `Conversation<E>`, `Port`, `Frame`, `Effect`, `AskKey`, `Journal`, `Providers` | Proposed in [Desktop app](DESKTOP-APP.md), not built |
| `ExecutionProfile`, `profile_epoch`, `QuotaState`, `SecretRequest`, `GitCommand` | Proposed here, not built. `QuotaState` would hold the readings that `cli/src/limits.rs` already produces (`Limit`) |

---

## 1. Core SOLID Principle: One Control Plane, Swappable Execution Profiles

The primary scalability risk of a two-mode product is accidentally maintaining two apps. `Normal` vs. `Experimental` must be modeled as a **per-thread strategy (`ExecutionProfile`)** injected into the shared `Conversation<E>` core—never as UI conditionals or duplicated session pipelines.

### Shared vs. Mode-Scoped Responsibilities

| Layer | Shared Across Both Modes (100% Identical) | Swapped by `ExecutionProfile` |
| --- | --- | --- |
| **Core & Persistence** | `Conversation<E>`, `Port`, `Frame`/`Effect` snapshots, crash-safe `Journal`, `TaskStore`, `SessionEvidenceStore`, `usage.jsonl` schema, unified MCP registry & ACP agents (`#248`), one-command secrets (`run --secret`) & scheduler (`#247`) | Thread metadata records immutable `(turn_id, profile_epoch, ExecutionProfile)` on each turn for apples-to-apples telemetry |
| **Provider & Auth** | `ProviderList`, unmodified CLI sign-in, `AdapterCapabilities`, `WarmPool` lifecycle, `KeepAwake`, plan limits (`limits.rs`, later `QuotaState`), warm cache countdown (`#251`) | None — both modes share identical provider discovery, auth, and quota pools |
| **Git & Workspace** | Branch-backed worktrees (`#241`), hidden-ref checkpoints, hunk-level diff review, inline diff comment batcher, PR/CI actions, PTY escape hatch | None — worktree, diff, and review UX are identical |
| **Tooling & Prompts** | Permission enforcement (`read`, `ask`, `auto`, `full`; `plan` is [planned](coding-app-parity/3-PLAN-BUILD-AND-FORK.md), not built), `AskKey` approval cards, stable prefix across mode switches (`#242`) | **Normal:** native CLI tools only (plus opt-in zero-MCP `cli` profile & pre-launch bloat hygiene). **Experimental:** `ringo do` MCP/workbench, adaptive tool hints |
| **Context & Compaction** | Honest token accounting (`T` + `W`), empirical cache TTL learning (`#246`), single-pass `DISABLE_PROMPT_CACHING=1` (`#245`), wall-clock idle tracking (`#244`), cache-loss recording (`#251`) | **Normal:** today's defaults, unchanged: adaptive handoffs between turns (`RINGO_CONTEXT` unset), with pinned rules and failed commands and the archive line-range index (`#246`), and vendor compaction as the mid-turn backstop (`#244`). **Experimental:** what is opt-in today: picked records, the epoch brief, folding of long command output; plus boundary-aware handoff distillation |
| **Local Inference** | Explicit opt-in only (never auto-selected); local-model quotes (`#249`) | **Experimental:** sandboxed local model routing (Ringo Coder) |

### SOLID Contract Boundaries

```rust
/// Bound per thread in `OpenSpec` (default: `Normal`).
/// Immutable for the lifetime of an in-flight turn via `(TurnId, ProfileEpoch)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecutionProfile {
    Normal(NormalOptions),
    Experimental(ExperimentalFlags),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalOptions {
    /// Opt-in zero-MCP CLI slimming (`RINGO_NATIVE_TOOLS=cli`) once confirmed beyond pilot.
    pub zero_mcp_cli_hints: bool,
    /// Conservative PreToolUse lockfile/minified guard + lossless tee-to-disk.
    pub conservative_output_guard: bool,
}

/// Experimental is a preset unlocking independent toggles, never an all-or-nothing monolith.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExperimentalFlags {
    pub ringo_do_tools: bool,
    /// From PR #234, which was closed, so this one is not in the code today.
    pub adaptive_tool_hints: bool,
    /// `RINGO_SELECT_RECORD=1`: a fresh start's record is picked by worth, not cut by age.
    pub picked_record: bool,
    /// `RINGO_EPOCH_BRIEF=1`: the owner's rules and refuted ideas, put back after a compaction.
    pub epoch_brief: bool,
    /// `RINGO_POST_TOOL_FOLD_BYTES=N`: long `Bash` output shown as its ends plus a file path.
    pub output_folding_bytes: Option<u64>,
    pub boundary_handoff_distillation: bool,
    pub per_worktree_port_isolation: bool,
    pub local_coder_sandbox: bool,
}

/// Fields to add to today's `AdapterCapabilities` (`cli/src/adapter.rs`), not a second struct. It already covers
/// read-only and ask modes, skills, images, warm pooling, plan limits and adaptive compaction.
/// Orchestration and UI branch on capabilities, never on provider names.
pub struct AdapterCapabilities {
    // ... today's fields ...
    pub supports_native_resume: bool,
    pub supports_turn_cancel_without_kill: bool,
    pub supports_auto_permission: bool,
    pub supports_conversation_rollback: bool,
    pub supports_http_mcp: bool,
    pub supports_cache_ttl_env: bool,
}
```

How each SOLID principle is enforced:

- **Single Responsibility (SRP):** `Conversation<E>` owns queueing, turn lifecycle, and crash recovery; `ExecutionProfile` owns prompt/tool/compaction policy; `ProviderAdapter` owns subprocess framing; `ringo_ui_platform` owns fork-specific GPUI platform hooks; GPUI views own rendering `Arc<Frame>` and emitting `Command`.
- **Open/Closed (OCP):** Adding a new experimental optimization adds one flag and policy implementation with zero edits to GPUI transcript views, diff review, worktree management, or `Journal` replay.
- **Liskov Substitution (LSP):** Every `ExecutionProfile` emits identical `Entry`, `Meter`, `Notice`, and `usage.jsonl` schemas, and every `ProviderAdapter` passes the offline contract suite (`lsp_all_adapters_satisfy_protocol_invariants`, `lsp_all_stream_dialects_satisfy_contract`).
- **Interface Segregation (ISP):** The GUI holds only `Port` (`send`, `frame`, `effect`, `read`) and `Providers` (`send`, `view`, `watch`). Domain crates (`ringo_cli`, `Conversation<E>`, `Journal`, `QuotaState`) have zero dependency on `gpui` or `gpui_platform`.
- **Dependency Inversion (DIP):** Core state machines depend on `Engine`, `Clock`, `Rng`, `JournalFs`, `SubprocessRunner`, and `AdapterProtocol` traits, with `ExecutionProfile` and `AdapterCapabilities` passed in as plain data—enabling deterministic simulation testing (DST) without spawning live CLIs.

### Per-Thread Mode, Epoch Safety & Fork-from-Checkpoint

- **Per-thread binding:** Workspace default is `Normal`. Users can **fork any Normal thread into Experimental** at any turn boundary (e.g., right when context nears compaction) to try the opt-in context features on real sessions without mutating the original thread.
- **Epoch isolation:** Each turn keeps the profile, permission policy and `profile_epoch` it started with until it ends. A change made during a turn is stored as *pending*, shown as "from the next turn", and takes effect at the turn boundary, which is when `profile_epoch` goes up. The running turn's approval cards stay valid and can still be answered, so a change can never leave a turn waiting on a question nobody may answer. An owner who wants the change at once stops the turn; that settles its open requests as refused before the epoch moves. An answer that arrives for an epoch that has ended does nothing.
- **Prefix stability:** Toggling permission modes (`ask` ↔ `auto` ↔ `full`) within a thread must never mutate the tool-schema prefix. Switching `ExecutionProfile` warns the user when a cold cache write will occur.

---

## 2. Ringo Cost-Savings Audit (Repo + Refinements for Normal Mode)

Every cost/token optimization in `origin/main` (`d3b4cef`) and Ringo's December 2026 benchmarks is classified below by its effect, native-CLI compatibility, and risk. Where a row gives no measurement, the effect is what the change is built to do, not a result.

**Benchmark evidence.** `cli-pilot-v2-2026-12-24`, `confirm-native-2026-12-24`, `choice-2026-12-23` and `claude-adaptive-2026-12-23` are the owner's private reports. They are not in this repository, so a reader cannot check those figures here. None of them is a recorded improvement: that needs an entry with its evidence in `docs/evaluation/improvements/log.json`.

| Optimization / Feature | Code / Benchmark Source | Measured or Expected Effect | Risk & Failure Modes | Target Mode | Graduation Criteria (to Normal) |
| --- | --- | --- | --- | --- | --- |
| **Single-pass uncached Claude plans (`DISABLE_PROMPT_CACHING=1`)** | PR `#245` (`3dde02c`); `cli/src/rt/backends.rs`, `cli/src/rt/harness.rs`, `src/harness.py`, [TOKEN-USAGE.md](../reference/TOKEN-USAGE.md) | Eliminates `2×` cache-write penalty on 1-pass `review`/`design`/`work`/`evaluate` turns (`1×` input vs `2×` write); parity-tested across Rust & Python | Near zero; respects caller env overrides (`0` keeps cache on); multi-pass plans stay cached | **Normal (Day 1)** | Already safe |
| **Accurate Claude cache TTL (`5m` vs `1h`) + wall-clock idle + mid-turn compaction backstop** | PR `#244` (`31aedf2`); `cli/src/context_policy.rs`, `cli/src/lib.rs`, `cli/src/adapter.rs` | Stops misclassifying 1h subscription caches as cold; prices `5m` writes at `1.25×` (vs `2.0×`); allows mid-turn compaction before hard model limits | Very low; improves accounting accuracy and prevents context-limit crashes | **Normal (Day 1)** | Already safe |
| **Empirical cache TTL learning & cache-loss visibility** | PR `#246` (`b65c438`), PR `#251` (`5b9b63a`); `cli/src/context_policy.rs`, `cli/src/lib.rs` | Learns warm/cold cache lifetime from observed provider counters and records/displays exact cache-loss events without mutating prompts | Very low; read-only telemetry feeding UI countdowns and handoff prompts | **Normal (Day 1)** | Already safe |
| **Cache-aware warm subprocess pool + `KeepAwake` 60s grace** | PR `#184` (`69d5cc5`), PR `#250` (`5966aab`); `cli/src/warm.rs`, `cli/src/awake.rs`, [IDLE-EFFICIENCY.md](IDLE-EFFICIENCY.md) | Cuts turn 2+ TTFT, preserves warm Claude caches past 2-min pauses (avoiding T3 Code `#62992`'s cliff), and reaps idle children to 0 | Medium until capped: today only the 30-minute limit bounds it, and vendor processes can leak memory (Section 6, item 3) | **Normal (as today)** | Warm-process cap + memory/idle-CPU watchdog in place before the app keeps several threads warm |
| **Normalized cost-weighted accounting (`W`) & plan-limit readings** | PR `#190` (`1e540a9`), PR `#209` (`5162896`); `cli/src/usage_ledger.rs`, `cli/src/limits.rs`, `cli/src/receipt_routing.rs` | Prevents regressions that lower raw tokens (`T`) while raising weighted plan cost (`W`); enables clean limit pauses and handoff offers | Near zero; unknown counts remain `null` (never fabricated as `0`) | **Normal (Day 1)** | Already safe |
| **Permission-mode prefix stability** | PR `#242` (`ee10811`); `cli/src/agent_command.rs`, [NATIVE-TOOLS.md](../reference/NATIVE-TOOLS.md) | Keeps tool/system prefix byte-identical across `ask`, `auto`, and `full` so Shift-Tab never forces a full cold cache rewrite | Zero; strictly improves cache retention | **Normal (Day 1)** | Already safe |
| **Warm-then-fan-out gate for `work` candidates & builders (Refinement `D1`)** | [PROMPT-CACHING-PARALLEL.md](../research/PROMPT-CACHING-PARALLEL.md) §4 `D1`; `src/workflow.py`, `cli/src/rt/workflow.rs` | Already built as an opt-in: `warm_fanout` (`#209`, default `false`) runs the first `work` candidate or builder alone, then the rest. Review waves already warm pass 1 (`src/harness.py`). Meant to prevent parallel Anthropic cache misses with zero prompt change; its net saving is not measured | Low; adds first-call latency; gate per-backend only where cross-call cache reuse is verified | **Normal (opt-in, as today)** | A paired cache experiment shows a net `W` win on that backend, the bar [COUNCIL-WORKFLOW.md](../reference/COUNCIL-WORKFLOW.md) already sets; then on by default there |
| **Prefix-stability audit across base prompt & parallel `@all` siblings (Refinement `D2`/`D6`)** | [PROMPT-CACHING-PARALLEL.md](../research/PROMPT-CACHING-PARALLEL.md) §4 `D2`/`D6`; `cli/src/base_prompt.rs` | Protects cache reads (96% of shell ledger tokens) by keeping shared rules/task text first and identical across same-vendor siblings | Zero; offline prefix-diff check in CI | **Normal (Day 1)** | Already safe |
| **Fixed-base CLI upgrade watch (`ledger.py base --max-rise`) + `DISABLE_AUTOUPDATER=1`** | [TOKEN-USAGE-RESEARCH.md](../research/TOKEN-USAGE-RESEARCH.md) §6; `src/ledger.py` | Catches vendor CLI upgrades that silently grow startup context (one user estimated 16K → 45K tokens at Claude `v2.1.111`, [claude-code#49593](https://github.com/anthropics/claude-code/issues/49593)) and prevents mid-session auto-update cache busts | Zero; read-only base monitor + session env var | **Normal (Day 1)** | Already safe |
| **Deterministic review material windowing (`auto` / `windowed`)** | [TOKEN-USAGE-RESEARCH.md](../research/TOKEN-USAGE-RESEARCH.md) §6; `src/context.py`, `cli/src/rt/context.rs` | Offline 80-commit test cut review material **67%** (33.3 MB → 10.9 MB; about 70% of changed-file text sits more than 15 lines from an edit) | Low-medium; recall risk if a defect sits outside the window | **Normal (Refine after recall check)** | Pass offline labeled-defect recall check before tightening default window |
| **Zero-MCP CLI mode (`RINGO_NATIVE_TOOLS=cli`)** | PR `#242` (`ee10811`); `cli-pilot-v2-2026-12-24/result.json` (12 tasks × 2 arms, Claude Sonnet 5.6) | Pilot: **13.8% lower cost on the average task** (geometric mean of the 12 paired ratios `0.8618`, 95% CI `0.78–0.95`), `11.5%` lower in total (`$3.03` vs `$3.42`), **12/12 pass**, fewer calls (`76` vs `84`), faster (`881.8s` vs `973.6s`), opening cache write cut `31.6%` (`1,701` vs `2,489` tokens) | Medium-low; `/mode full` not yet wired; Codex untested due to quota | **Normal (Opt-in Flag)** | ≥5% weighted-cost (`W`) win with a 95% CI upper bound `< 1.0` across ≥24 paired runs on Claude and on Codex, 0% pass-rate drop and `/mode full` parity |
| **`ringo do` MCP workbench (`1`/`choice`) & `strict` mode** | `confirm-native-2026-12-24/README.md` (48 runs); `choice-2026-12-23/Token-cost.md` | **+9% higher cost** than plain Claude (`$7.45` vs `$6.86`, `23/24` vs `24/24` pass) from line-number bloat (`+118k` chars / `+$0.23`), 37 extra rounds (`+$0.25`), and larger first request (`+970` tok / `+$0.09`); `strict` passed `2/4` on Claude and `4/4` on Codex | High for Normal; redundant when native bash already batches reads/edits/tests | **Experimental** | Beat plain native CLI on `W` by ≥5% (95% CI upper bound `< 1.0`) with equal/better pass rate across ≥24 paired runs |
| **Adaptive on-demand tool reference (`RINGO_ADAPTIVE_DO=1`)** | PR `#234` (closed, not merged); `claude-adaptive-2026-12-23/README.md` | **+11.77% weighted cost per pass** on the 11 matched pairs (`9/11` vs `10/11` pass; `10/12` vs `11/12` over all runs); cut cheap cached input (`0.05×`) rather than uncached overhead | High; lowers reliability without reducing weighted cost | **Experimental** | Statistically significant drop in uncached + cache-write `W` with zero pass-rate loss |
| **Adaptive handoffs with pinned rules and failed commands, and the archive line-range index** | PR `#246` (`b65c438`); `cli/src/context_policy.rs` (`Mode::Adaptive`), `cli/src/conversation_record.rs`, [SHELL.md](../reference/SHELL.md) | **On by default today** for Codex and Claude. Starts a fresh thread from Ringo's own record when that is cheaper than resuming. An offline replay (an estimate, not a live run) puts it level with native compaction when the owner never pauses, and 23% (Codex) and 32% (Claude) under it with three pauses past the cache life | Low-medium; the effect of the pins and the index on answers is not measured | **Normal (as today)** | Already the default. Moving Normal to vendor compaction only would be a change of default and needs its own paired test. `/compaction` still sets a window or turns it off |
| **Picked records, epoch brief, output folding & `ringo_ctx` tools** | `RINGO_SELECT_RECORD`, `RINGO_EPOCH_BRIEF`, `RINGO_POST_TOOL_FOLD_BYTES`, `RINGO_CONTEXT_MCP`; `cli/src/record_select.rs`, `cli/src/compaction_hooks.rs`, `cli/src/session_evidence.rs`, [CONTEXT-COMPACTION.md](CONTEXT-COMPACTION.md) | High upside on long sessions and handoffs; no live comparison yet | Medium-high; prefix invalidation risk if mid-conversation folding rewrites earlier context; silent "context rot" if uninspected | **Experimental** | Ship Compaction Diff UI strip + beat today's adaptive default on pass rate and `W` in controlled long-session A/B benchmarks (Harbor / SWE-bench Lite / Terminal-Bench 2.1) |
| **Local model routing (Ringo Coder)** | [LOCAL-WORKER.md](../reference/LOCAL-WORKER.md), PR `#249` (`d3b4cef`) | Zero marginal cloud token cost for bounded local tasks | High; requires OS virtualization/sandboxing and frontier-parity gate | **Experimental** | Verified sandbox isolation + frontier-parity gate green |

> **Governance note (Raw `T` vs. Weighted `W`):** [EXPERIMENTS.md](../research/EXPERIMENTS.md) still gates adoption on raw tokens (`T`), which rejected cache-only wins such as Codex shared-primer forking (`D5`, estimated 27–34% fewer credits). Aligning the published adoption rule with the 2026-12-20 net-cost (`W`) decision unlocks cache-preserving Normal-Mode wins without letting raw-token bloat slip through.

---

## 3. Hidden Vendor-CLI Token & Money Waste (Safe Control-Plane Mitigations)

Vendor CLIs cause substantial, recurring quota burn by default that a thin external control plane can eliminate by launching unmodified official binaries (`claude`, `codex`, ACP) with first-party config files, hooks, env vars, and passive JSONL log tailing. Never extract/replay Anthropic OAuth tokens or patch `cli.js`: since 4 April 2026 Claude plan limits no longer cover [third-party harnesses](https://techcrunch.com/2026/04/04/anthropic-says-claude-code-subscribers-will-need-to-pay-extra-for-openclaw-support/).

"ToS-clean" below is this document's reading of the vendors' terms, not their confirmation; read the terms again before each release. Figures that cite Reddit are one user's report each. The posts could not be opened to check them, so treat them as hints, not measurements.

| Waste Vector | Measured Upstream Impact | Safe Normal-Mode Mitigation | ToS / Regression Risk |
| --- | --- | --- | --- |
| **Idle MCP servers & built-in tool/skill bloat** | 16 mainstream MCP servers burn **33,874 o200k tokens** before Turn 1 ([AgentsCamp, Dec 2026](https://agentscamp.com/guides/mcp/mcp-server-token-overhead-benchmark)); live Claude Code sessions measured **69 tools / 65,538 input tokens** ([AI Hero, Dec 2026](https://www.aihero.dev/how-to-kill-the-bloat-in-claude-codes-system-prompt)); a 340-line `CLAUDE.md` burned **~8,200 tok/session** (−87% when split into path-scoped files; [Towards AI](https://pub.towardsai.net/my-claude-md-was-eating-8-000-tokens-heres-how-i-fixed-it-923fff6534ed)) | Inject per-thread pre-launch `.mcp.json` / `.codex/config.toml` (`enabled_tools`/`disabled_tools`) so idle MCPs never start; set `disableBundledSkills`, `disableWorkflows`, and bare-name `permissions.deny` (`"NotebookEdit"`, `"CronCreate"`); run a pre-flight `CLAUDE.md`/`AGENTS.md` >200-line linter | **Low / ToS-clean** (never mutate tool lists mid-session) |
| **Silent 1h → 5m cache TTL downgrades & subagent TTL mismatch** | Claude Code 2.1.218 stopped asking for the `1h` TTL, so every longer pause rewrote the cache ([claude-code#84253](https://github.com/anthropics/claude-code/issues/84253)). Its reporter puts the `1h` TTL's saving at **9.1% of their fleet's cost**, and the break-even at `S/W = 39.5%` (`S`: tokens rewritten after 5–60 min pauses, `W`: all cache writes); below that, as with short subagents, `5m` (`1.25×`) is cheaper than `1h` (`2×`) | Set `CLAUDE_CODE_PROMPT_CACHE_TTL=1h` for interactive main threads, keep `5m` for short subagents, use `DISABLE_PROMPT_CACHING=1` / `5m` for single-pass turns, and passively tail local JSONL logs to alert on 5m downgrades | **Low / ToS-clean** (documented env vars + read-only log tail) |
| **Cold-resuming 150K threads after a 5h quota reset** | Saying `"continue"` after a 5h limit pays full cold input/write on 150K tokens; `/compact` right before stopping burns ~11% quota ([r/ClaudeAI](https://www.reddit.com/r/ClaudeAI/comments/1xakl7o/how_do_you_guys_manage_the_5hour_limit_on_pro/)) | At ~85–90% 5h quota (while cache is still warm), offer a one-click structured `HANDOFF.md` + fresh session after reset | **Low / ToS-clean** |
| **Retry & auto-compact death spirals** | The same failing call retried again and again, or auto-compaction loops: 15 compactions in one night ([claude-code#51088](https://github.com/anthropics/claude-code/issues/51088)), and a full window again 3–4 tool calls after each compaction ([#105086](https://github.com/anthropics/claude-code/issues/105086)) | External circuit-breaker watchdog halting/alerting on ≥3 consecutive identical failing tool calls or ≥2 compactions within 15 min / <10 tool calls | **Low / ToS-clean** |
| **Lockfile/minified dumps (without lossy stdout compression)** | A large lockfile or bundle is paid for again on every later turn—**but** compressing all command output is no safe answer. In a paired benchmark of ten tasks run twice ([Stet, Jul 2026](https://www.stet.sh/blog/gpt-56-token-saving-modes)), RTK used *more* tokens in 12 of 20 pairs: **+18%** in total in the first run, −8% in the second, and 6.29M against 3.06M on one task, where the agent ran twice as many commands | Conservative `PreToolUse` guard on lockfiles/minified bundles/binaries + lossless tee-to-disk only when >40% duplicate lines (with inline log path + `NO_FILTER=1` bypass). Never strip stack frames or error context | **Low / ToS-clean** |
| **Mechanical git/commit/lint inside bloated threads** | Committing/pushing inside a 150K thread burns up to **8% of session tokens** ([r/ClaudeAI](https://www.reddit.com/r/ClaudeAI/comments/1vn440g/i_spent_120_in_api_tokens_giving_claude_code_full/)) | Run formatters/linters in local hooks and generate commit/PR messages via a separate zero-history cheap model slot | **Low / ToS-clean** |
| **Routine-turn effort overspending** | High effort on routine turns cost 2.38 vs 1.49 credits at equal quality ([EXPERIMENTS.md](../research/EXPERIMENTS.md) §3)—**but** starving thinking depth on hard tasks spiked stop-hook violations 0 → 10/day ([claude-code#42796](https://github.com/anthropics/claude-code/issues/42796)) | Recommend `medium` effort at thread start for routine tasks and `high` for architecture/debugging; never silently switch effort mid-thread | **Low / ToS-clean** |

---

## 4. T3 Code Architecture Review & Engineering Guardrails

A technical review of [pingdotgg/t3code](https://github.com/pingdotgg/t3code) identifies proven control-plane patterns to adopt and real production failure modes to prevent by construction (open and closed upstream issues alike, since a fixed bug is still a lesson). On 26 December 2026 only [#65779](https://github.com/pingdotgg/t3code/issues/65779) of the T3 Code issues cited here was still open; [#62992](https://github.com/pingdotgg/t3code/issues/62992) and [#38969](https://github.com/pingdotgg/t3code/issues/38969) were closed as not planned.

### Patterns to Adopt Directly in Normal Mode

1. **Strict backend ownership boundary:** Subprocesses, Git, checkpoints, and durable state live solely inside `Conversation<E>` ([01_architecture.md](https://github.com/pingdotgg/t3code/blob/main/docs/internals/01_architecture.md)).
2. **Capability-driven provider trait:** Branch strictly on `AdapterCapabilities`, never provider names ([03_providers.md](https://github.com/pingdotgg/t3code/blob/main/docs/internals/03_providers.md)).
3. **Separated effect lanes with per-thread FIFO ordering:** A wedged provider RPC must never block `Stop`, cancellation, or cleanup ([01_architecture.md](https://github.com/pingdotgg/t3code/blob/main/docs/internals/01_architecture.md)).
4. **Hidden Git ref checkpoints + coordinated rollback:** Pre-turn baselines stored as hidden refs yield clean `Turn changes` diffs; refuse working-tree revert if the provider cannot roll back conversation state ([diffs.md](https://github.com/pingdotgg/t3code/blob/main/docs/user/diffs.md)).
5. **Lightweight app-owned text-gen slot:** Route titles, commit messages, PR descriptions, and handoff summaries to a separate fast/cheap model.
6. **Host-prepared worktree delegation:** Prepare `isolation: "worktree"` from a known commit SHA before starting parallel child tasks.

### Engineering Guardrails (Upstream Failure Modes Prevented Structurally)

| Guardrail | Upstream Failure Mode | Ringo Structural Prevention |
| --- | --- | --- |
| **No 2-min idle reap cache cliff** | Closing idle Claude sessions at 120s dropped median first-request cache hit from **1.00** (0.6M uncached / 297 turns) to **0.61** (16.6M uncached / 242 turns) ([t3code#62992](https://github.com/pingdotgg/t3code/issues/62992), Dec 2026) | Keep `WARM_IDLE_LIMIT = 30 min` governed by the cap and memory watchdog (Section 6) and prefer protocol-level turn cancel over process teardown |
| **Never block the event loop on fsync** | Synchronous `PRAGMA synchronous=FULL` writes on the Node event loop caused 1,125 ms p95 stalls and 10–16s freezes ([t3code#15707](https://github.com/pingdotgg/t3code/issues/15707)) | Per-thread background owner + dedicated intake/journal writer; zero disk/git I/O on GPUI render thread; batch streaming deltas |
| **Bounded RPC deadlines & resilient framing** | Unbounded `thread/start`/`turn/start` RPCs wedged shared `codex app-server` for hours ([t3code#24300](https://github.com/pingdotgg/t3code/issues/24300)), and one malformed stdout line tore down all active threads ([t3code#52464](https://github.com/pingdotgg/t3code/issues/52464)) | Per-RPC deadlines in Rust supervisor tasks; isolate processes per thread by default; skip isolated non-JSON lines with consecutive-error circuit breaker |
| **Never poison `~/.claude.json`** | Custom `CLAUDE_CODE_ENTRYPOINT=t3-code` disabled MCP Tasks and persisted `false` into shared `~/.claude.json` ([t3code#38969](https://github.com/pingdotgg/t3code/issues/38969)) | Preserve default vendor entrypoints or isolate config dirs |
| **Gate background triggers on plan limits** | PR-watch launched turns against an exhausted account quota ([t3code#65779](https://github.com/pingdotgg/t3code/issues/65779), Dec 2026) | All PR watchers, scheduled tasks (`#247`), and retries check `QuotaState` pool locks first |
| **Unified MCP OAuth bridging** | Delegating OAuth per CLI silently dropped OAuth MCPs on non-Claude/Codex providers ([t3code#47413](https://github.com/pingdotgg/t3code/issues/47413), Dec 2026) | Extend unified MCP registry (`#248`) with centralized auth bridging across Claude, Codex, and ACP |
| **Handoff & thinking-signature resilience** | Empty-prompt resume failed after handoff ([t3code#40764](https://github.com/pingdotgg/t3code/issues/40764)); dropped `thinking_signature` bricked ACP `session/resume` ([t3code#28870](https://github.com/pingdotgg/t3code/issues/28870)) | Decouple "has Ringo handoff" from `supports_native_resume`; proactively rotate to fresh session with handoff when thinking blocks cannot replay |
| **Human-only secret events & loud worktree caps** | `request_secret` swallowed by parent roll-ups ([t3code#33584](https://github.com/pingdotgg/t3code/issues/33584)); nested repos >8 silently dropped ([t3code#58745](https://github.com/pingdotgg/t3code/issues/58745)); multi-line setup hanging `zsh` ([t3code#37817](https://github.com/pingdotgg/t3code/issues/37817)) | Dedicated human-only `SecretRequest` event variant (to build; `#247` covers only the terminal's `run --secret`); fail loudly on repo caps; wrap multi-line shell setup in bracketed paste (`\x1b[200~...\x1b[201~`) |
| **Adapter lifecycle hygiene** | Postmortems in [03_providers.md](https://github.com/pingdotgg/t3code/blob/main/docs/internals/03_providers.md) | Wait for lazy config advertisement; treat `"Default"` as clear sentinel; gate `Stop` on turn-started; route subagent updates by subagent ID; canonicalize macOS `/tmp` symlinks; settle all open tool calls on every exit path |

---

## 5. High-Impact, Low-Risk GUI User Wins (From Developer Feedback)

Synthesizing recurring complaints across Hacker News, Reddit (`r/ClaudeAI`, `r/codex`, `r/LocalLLaMA`, `r/opencodeCLI`, `r/conductorbuild`), and GitHub trackers isolates the exact gaps that drive developers back to raw terminals:

| Priority | User Win | Structural Pain Addressed | Ringo Fit | Mode |
| --- | --- | --- | --- | --- |
| **P0** | **"Needs You" Attention Queue** (strict 5-state pill: `BLOCKED`, `FAILED`, `RUNNING`, `DONE`, `IDLE`; blocked-first sort; keyboard jump) | "Quiet waste" past 4–5 parallel agents when approvals go unnoticed ([Paradev](https://paradev.com/parallel-coding-agents), [Hako](https://hako.md/cmux-vs-tmux/)) | Derived directly from `Conversation<E>` `Frame` state; zero polling | **Normal** |
| **P0** | **Actionable `QuotaState` + Cache-Cliff Guardrails** (5h/weekly burn bar, warm/cold cache TTL countdown, warning before cache-breaking switches) | Surprise cold-cache costs after a pause ([r/ClaudeAI](https://www.reddit.com/r/ClaudeAI/comments/1y3jfet/i_ran_the_token_math_on_why_5hour_claude_code/)) or a model switch ([MindStudio](https://www.mindstudio.ai/blog/why-not-switch-models-mid-conversation-ai-coding-agents)), and blind 5h limit hits | Direct UI over `limits.rs`, `usage_ledger.rs`, and `#246`/`#251` | **Normal** |
| **P0** | **Inline Diff Comment-to-Agent Batcher** (select hunks/lines, stage notes, submit once with strict GPUI focus/IME isolation) | Eliminates manual `path:line` pasting and avoids focus-stealing regressions like [openai/codex#48836](https://github.com/openai/codex/issues/48836) (fixed) | Native GPUI focus/IME tree + `#241` structured diff notes | **Normal** |
| **P0** | **Near-Zero Idle Footprint as a Product Feature** (`< 1%` focused CPU, `< 0.2%` occluded, no redraws while idle, `< 250 ms` launch) | Electron CPU spikes (`130–150%` CPU and `1–1.6 GB` RSS, and in one report an out-of-memory crash at a heap of about `3.5 GB`, in [openai/codex#20547](https://github.com/openai/codex/issues/20547)), progressive Electron lag ([claude-code#48299](https://github.com/anthropics/claude-code/issues/48299)), and Chromium `SIGTRAP` crashes ([t3code#64396](https://github.com/pingdotgg/t3code/issues/64396)) | Native GPUI on Metal + `scripts/bench_idle.py` as a release gate ([IDLE-EFFICIENCY.md](IDLE-EFFICIENCY.md)); no CI workflow runs it today | **Normal** |
| **P1** | **Local-First Worktree Lifecycle + Safe Cleanup** (branch from local checkout without GitHub re-clone; dirty/ahead/behind badges; local merge OR PR; stale copies cleaned up one by one, [never by a bare `git worktree prune`](#keeping-worktree-records-alive), + disk-size readout) | Avoids Conductor's GitHub clone/reinstall tax ([Useful AI](https://usefulai.com/tools/conductor/reviews)) and old worktrees filling the disk | Builds on `cli/src/worktree.rs` and `#241` | **Normal** |
| **P1** | **Zero-Friction Worktree PTY & Editor Escape Hatch** (instant toggleable native shell bound to the active worktree + "Open in Editor" shortcut) | Stops users bouncing back to Ghostty/tmux for REPLs, SSH, TUIs, or go-to-definition ([AgentsRoom](https://agentsroom.dev/blog/best-terminal-for-agentic-coding)) | Fast native GPUI pane alongside structured chat | **Normal** |
| **P1** | **Cross-Worktree File Overlap & Port-Collision Warnings** (real-time badge when parallel agents edit the same file/lockfile; optional per-worktree `PORT` env) | Prevents parallel merge collisions and `EADDRINUSE` dev-server crashes ([Real Python](https://realpython.com/git-worktree-ai-agents/)) | Lightweight diff aggregation across open worktrees | **Normal** (badge) / **Experimental** (port injection) |
| **P2** | **Verification-Evidence Header on Diffs** (status pills for `ringo check`, lint, typecheck, test pass/fail + one-click re-run) | Catches AI-weakened tests and behavioral bugs missed by text-only diff skimming | Direct UI over `verify_gate.rs` and `SessionEvidenceStore` | **Normal** |
| **P2** | **Compaction Diff & Checkpoint Snapshot Strip** + **Boundary-Aware Provider Handoff** | Fixes silent "context rot" ([r/ClaudeAI](https://www.reddit.com/r/ClaudeAI/comments/1rup10l/what_context_compaction_silently_destroys_and_why/)) and cold-cache provider switches | Emitted from `Conversation<E>` compaction boundaries + `#190` limit offers | **Experimental** |

**Visual calmness rule:** Keep Normal Mode visually calm (avoiding the "too much going on" fatigue noted in [r/conductorbuild](https://www.reddit.com/r/conductorbuild/comments/1xrqtvx/conductor_users_what_are_you_switching_to/)). Heavier controls (compaction diff inspector, experimental flags, port injection, local model controls) appear only in Experimental Mode or an opt-in drawer.

---

## 6. Red-Team Architectural Holes Closed Before Building

Adversarial review of the in-process Rust + GPUI design surfaced 10 structural holes that must be locked down in code before the first GUI vertical slice:

### Concurrency, Crash Survival & Process Lifecycle

1. **[CRITICAL] Orphan subprocesses & self-SIGKILL on crash/cancel:** Linking `ringo_cli` in-process means a GUI panic or Force Quit can orphan `WarmPool` CLIs and spawned dev servers, while naive `kill -PGID` can SIGKILL the GUI itself ([claude-code#27273](https://github.com/anthropics/claude-code/issues/27273), [#16135](https://github.com/anthropics/claude-code/issues/16135)).
   - **Fix:** Spawn every CLI with `Command::process_group(0)` / `setsid()`, journal `(pgid, start_time, thread_id, nonce)` *before* turn 1, terminate via `killpg(SIGTERM)` → grace → `SIGKILL`, and reconcile/reap persisted PGIDs on startup (verifying start-time against PID reuse).
2. **[CRITICAL] Multi-client split-brain (Terminal + GUI on same repo/thread):** Concurrent in-process `Conversation<E>` and `QuotaState` instances corrupt `agents.json`/`Journal`, stop one app from starting while another holds the same SQLite file ([codex#30105](https://github.com/openai/codex/issues/30105)), or burn past shared rate limits.
   - **Fix:** Enforce a per-thread advisory lease (`flock(LOCK_EX | LOCK_NB)` storing `{pid, host, boot_id, started_at}` — never bare marker files); second client tails read-only or connects over IPC. Three kinds of state, each with one owner:
     - **The `Journal` is the truth for a thread.** User metadata (`pinned`, custom title, `ExecutionProfile`, fork parent) and write-ahead `EffectQueued`/`EffectCompleted` records go there. One record is one line, as [Desktop app](DESKTOP-APP.md#what-a-crash-costs) sets; a torn last line is dropped on replay.
     - **The quota ledger is the truth for reservations**, and is never rebuilt from journals. It is one small store for all of Ringo's processes (proposed: its own SQLite file in WAL mode, reserving with `UPDATE ... RETURNING`). A reservation is committed before its turn starts and carries `{thread_id, turn_id, pid, start_time, expires_at}`. It is marked `sent` just before the turn goes to the provider, and the turn's end settles it. After a crash, one that was never sent is released once its process is gone or it expires. One that was sent may have been used, so it keeps counting until the provider's limits have been read again after that turn; without a reading it counts until its limit window resets. If the ledger is lost or unreadable, limits are read again from the providers and new background turns wait until then.
     - **A sidebar index is only a cache**, and can be deleted and rebuilt from the journals ([codex#41614](https://github.com/openai/codex/issues/41614)). It is a separate file from the quota ledger. DESKTOP-APP.md plans no database, so the index is added only if listing threads from their folders misses the launch goal.
3. **[CRITICAL] `WarmPool` memory explosion from vendor CLI leaks:** Long-running Claude Code processes have reached **18 GB** ([claude-code#33735](https://github.com/anthropics/claude-code/issues/33735)) and **37 GB** ([#24658](https://github.com/anthropics/claude-code/issues/24658)) of memory, and **25–72% idle CPU** ([#22968](https://github.com/anthropics/claude-code/issues/22968)). Of the 37 GB only 3.8 GB was resident, so RSS alone hides most of a leak. A 30-minute TTL alone will swap the machine under 8–16 open threads.
   - **Fix:** Combine TTL with a hard app-wide warm-process cap (LRU eviction) and a per-process watchdog on memory footprint (macOS `phys_footprint`, not RSS) and idle CPU that recycles between turns with transparent `--resume`. The numbers come from measured agent memory in phase 3, as [Desktop app](DESKTOP-APP.md#several-projects) sets. Starting guesses to test there: 4–6 processes, 1.5 GB, 5% CPU for 60s.
4. **[CRITICAL] Vendor CLI protocol drift & stdio pipe deadlocks:** Auto-updated CLIs change behavior between versions (in one, `--resume` went from a new session ID to the old one; [claude-code#8207](https://github.com/anthropics/claude-code/issues/8207)), and their output format can change the same way, and synchronous stdout/stdin reads deadlock on 64 KB pipe buffers.
   - **Fix:** Startup capability probe (`--version` + Codex `generate-json-schema` in CI), unknown-event preservation (keep each raw line beside its typed parse; an unrecognized event becomes a diagnostic card made from that raw line, after redaction. `#[serde(other)]` alone cannot do this: it keeps neither the event's name nor its fields), and strictly non-blocking stdio pipes with independent async `stdout`/`stderr`/`stdin` tasks (never attach a PTY to JSON-RPC/JSONL protocols).

### Git Worktree Edge Cases at Scale

5. **[CRITICAL] Mandatory `.git/worktrees/<name>/index.lock` collisions & silent worktree fallback:** `GIT_OPTIONAL_LOCKS=0` does **not** protect `git stash create` ([claude-code#57102](https://github.com/anthropics/claude-code/issues/57102)), and silent worktree creation failure lets parallel agents clobber `main` ([claude-code#48811](https://github.com/anthropics/claude-code/issues/48811)).
   - **Fix:** Use `GIT_OPTIONAL_LOCKS=0` on passive reads; for hidden-ref checkpoints, copy the index to a temp `GIT_INDEX_FILE`, run `git add -A` against that copy, then `write-tree` / `commit-tree` / `update-ref` under `refs/ringo/checkpoints/<thread>/<seq>`. Without the `add`, the tree holds only what was staged: the owner's unstaged and new files would be blamed on the agent, and a restore would lose them. Tested with Git 2.54: staged, unstaged and new files are all in the tree, and the real index does not change. Ignored files are not saved, so a restore never touches them and says so. The staged state is saved too: a tree written before the `add`, in a commit of its own that is the checkpoint commit's second parent, so the same ref keeps both from garbage collection. With merge conflicts there is none, and a restore then leaves staging alone. Every restore first makes a checkpoint of the present state. Make worktree creation synchronous and fail-closed (`git worktree list --porcelain` verification + `cwd` containment assertion before every mutating op).
6. **[HIGH] Worktree scale, LFS, `.env` leaks & CWD-scoped resume:** Per-worktree `git worktree list` storms timed out 16,000+ times at 240 worktrees ([codex#67594](https://github.com/openai/codex/issues/67594)); Git LFS broke snapshot verifiers ([codex#70591](https://github.com/openai/codex/issues/70591)); APFS `clonefile` copies `.env` so parallel agents share live DBs; and `claude --resume` fails silently if `cwd != vendor_cwd` ([claude-code#48835](https://github.com/anthropics/claude-code/issues/48835)).
   - **Fix:** Single-flight cached `git worktree list --porcelain -z`; pass `--lock --reason "ringo:<thread>"`; opt-in APFS `clonefile` with `.ringoignore` default-excluding `.env*`/`*.sqlite*` and stripping nested `.git` files; `GIT_LFS_SKIP_SMUDGE=1` for LFS snapshot checks; record `{worktree_path, vendor_session_id, vendor_cwd}` and always resume in `vendor_cwd`.

### Keeping Worktree Records Alive

**What happened (25 December 2026).** A T3 Code thread was working in a copy of this repository when Git's records of three T3 copies vanished at once. A linked worktree is two things: its folder, and a record in the main repository under `.git/worktrees/<name>`. The folders and their edits were untouched, but without the record Git no longer accepts them. The turn that was running went on for more than an hour. Then all seven later turns failed with "Couldn't recreate thread workspace", and the replies the agent still wrote were never shown.

**Cause.** `git worktree prune` deletes the record of every copy whose folder it cannot see. Run inside a sandbox that hides those folders, it takes healthy copies for deleted ones. This was reproduced with Git 2.54 in a scratch repository: a `prune` under `sandbox-exec`, denied access to one folder, removed exactly the unlocked record in it, and kept the locked one beside it. In the real case only copies outside the project folder lost their records, which fits. No log of the command was found, so which program ran it is not proven.

**Rules for Ringo's own copies**

1. **Locked from the first moment.** Create with `git worktree add --lock --reason "ringo:<thread>"`, in that one command, and keep the lock for the life of the copy. `prune` skips a locked record, whoever runs it. This is the only defence here that also holds against a `prune` by a program Ringo does not control. It does not stop `remove --force --force` or a plain `rm -rf`. `gc.worktreePruneExpire` is not enough: it covers only the `prune` that `git gc` runs.
2. **Never a bare `git worktree prune` in a repository the owner works in.** Clean up one named copy at a time: check that Ringo made it and that no work would be lost, note the removal in the `Journal`, `git worktree unlock`, then `git worktree remove`. A single `remove --force` refuses a locked copy, so every removal path has to unlock first. `--force --force` gets past the lock, so Ringo never uses it. A removal cut short by a crash is finished, or the copy locked again, at the next start.
3. **A second record outside Git.** The `Journal` keeps `{repo, worktree_path, branch, head, lock_reason}`, with `head` updated at the end of each turn. It is what a repair starts from.
4. **Checked before each turn, and when Git says "not a git repository".** The check compares the folder, its `.git` file and the record it points to, so a loss shows within one command, not an hour later.
5. **A lost record never silences a thread.** Its transcript, running turn and replies stay on screen, and new lines wait in the queue instead of failing one by one. The thread shows as `BLOCKED` with one action, **Repair copy**. A folder that holds something else, such as a separate clone, is never moved or overwritten by itself.
6. **Agents cannot delete each other's records.** Ringo's sandbox denies an agent's commands deletion under `.git/worktrees/`, apart from what Git needs in its own copy's record.

**Repair, keeping every file.** `git worktree repair` alone cannot help, because the record it would fix is gone. The script below was tested in scratch repositories. The same steps, without its checks, brought back two of the three real copies. Run it with `bash`, outside any sandbox. It stops at the first failure, and it refuses a copy whose record still exists, cannot be read, or belongs to another repository:

```bash
set -euo pipefail
unset $(git rev-parse --local-env-vars)                     # an inherited GIT_INDEX_FILE would aim at another copy
# REPO: the main repository. COPY: the folder that lost its record, as a full path.
# HEAD_REF: its branch, or the saved commit.
common=$(cd "$(git -C "$REPO" rev-parse --path-format=absolute --git-common-dir)" && pwd -P)
[ -f "$COPY/.git" ]                                       # a linked copy, not a separate clone
old=$(sed -n 's/^gitdir: //p' "$COPY/.git")
case "$old" in /*) ;; *) old="$COPY/$old" ;; esac         # Git also allows a relative path
[ "$(basename "$(dirname "$old")")" = worktrees ]
[ "$(cd "$(dirname "$(dirname "$old")")" && pwd -P)" = "$common" ]
top=$(ls -A "$common"); names=                            # an unreadable folder stops the script here
if grep -Fxq worktrees <<<"$top"; then names=$(ls -A "$common/worktrees"); fi
if grep -Fxq -- "$(basename "$old")" <<<"$names"; then echo "the record still exists" >&2; exit 1; fi

[ ! -e "$COPY.gitfile.bak" ]; cp "$COPY/.git" "$COPY.gitfile.bak"
tmp=$(mktemp -d "$COPY.repair.XXXXXX")                    # always a new folder
undo() {                                                  # a failure before the move leaves nothing behind
  git -C "$REPO" worktree remove --force --force "$tmp/copy" || true
  rmdir "$tmp" && rm "$COPY.gitfile.bak"
}
trap undo EXIT
git -C "$REPO" worktree add --no-checkout --lock --reason "ringo:<thread>" "$tmp/copy" "$HEAD_REF"
mv -f "$tmp/copy/.git" "$COPY/.git"
trap - EXIT                                               # from here on the copy has its record
rmdir "$tmp/copy" "$tmp"
git -C "$REPO" worktree repair "$COPY"
git -C "$COPY" reset -q                                   # rebuilds the index only; no file changes
```

If it stops before the move, it takes its own temporary copy away again, so it can simply be run once more. If it stops after the move, run only the last two commands again. `--force --force` is safe here alone: the folder it removes was made by the script a moment before and holds no files.

Files, edits and untracked files come back as they were. What was staged and a merge that was under way do not: they lived in the lost record. When another copy has the branch checked out, pass the saved `head` commit as `HEAD_REF`, which attaches it detached.

**What today's code needs first.** Neither place that makes a copy locks it (`launch` in `cli/src/lib.rs`, `WorktreeManager::create` in `cli/src/worktree.rs`), and neither place that removes one unlocks it (`drop_worktree`, `WorktreeManager::prune_orphans`). `run_git` in `cli/src/snapshot.rs` finds the path to convert on Windows by its place after `worktree add --detach`, so new flags must go behind it or that rule must change. `build` in `cli/src/updates.rs` runs a bare `prune`, but only in Ringo's private clone, not in the owner's repository.

**Until T3 Code keeps its own copies locked.** The T3 Code build looked at (nightly of 20 December 2026) locks a copy only while it creates it. A project setup step can lock it again. In the project's settings, add a script that runs when a worktree is created, on one line:

```bash
{ find "$T3CODE_WORKTREE_PATH/" -maxdepth 2 -name .git -type f && echo end; } | { r=0; n=0; e=; while IFS= read -r f; do [ "$f" = end ] && { e=1; continue; }; d=${f%/.git}; g=$(git -C "$d" rev-parse --absolute-git-dir) || { r=1; continue; }; [ -f "$g/gitdir" ] || continue; n=$((n+1)); [ -e "$g/locked" ] || git -C "$d" worktree lock --reason "T3 Code thread: do not prune" "$d" || r=1; done; [ "$r" = 0 ] && [ "$n" -gt 0 ] && [ -n "$e" ]; }
```

By that build's code, the step runs after T3 Code releases its own lock, and again when it recreates a lost workspace. It covers a project that is one repository and a folder that holds several, and it fails when it finds no copy to lock or cannot look into every folder. The command was tested in scratch repositories, not yet on a new T3 thread. T3 Code runs only the first such script, so join it to one that is already there. Copies an agent makes by itself during a thread are not covered.

Lock the copies that already exist by hand, once for each repository:

```bash
git worktree list --porcelain -z | while IFS= read -r -d '' line; do
  case "$line" in "worktree "*/.t3/worktrees/*)
    git worktree lock --reason "T3 Code thread: do not prune" "${line#worktree }" ;;
  esac
done
```

An "already locked" message is harmless; any other error means that copy is not protected. The cost: T3 Code refuses to delete a locked copy until `git worktree unlock` is run on it.

**Tests to pin it:** a sandboxed `prune` that cannot see the copies leaves every record in place; a removal cut at each step is finished or locked again after a restart; a repair keeps edited, untracked and ignored files byte for byte; a thread whose record is deleted during a turn still shows that turn's reply; a separate clone in the copy's place is left alone.

### GPUI Rendering, macOS Platform & 10K-Session Scale

7. **[CRITICAL] `Arc<Frame>` + massive diff main-thread stalls:** Zed/GPUI stalled the main thread for **~4 minutes** on a diff of more than 800,000 changes, and a second user saw freezes with a 57 MB generated CSV in the diff ([zed#55392](https://github.com/zed-industries/zed/issues/55392)).
   - **Fix:** Keep `Arc<Frame>` as an O(1)-clonable handle over chunked ropes/paged arenas, coalesce streaming snapshots to ≤30–60 Hz, and enforce a hard diff circuit breaker (`> 256 KB` or `> 10k` lines → lazy placeholder with explicit "Load diff" button).
8. **[HIGH] GPUI macOS IME/chord interception & occlusion timers:** GPUI has live macOS CJK IME chord/control-key interception bugs ([zed#23105](https://github.com/zed-industries/zed/issues/23105), [#36610](https://github.com/zed-industries/zed/issues/36610)), menu bar menus that close at once while a CJK input method is active ([#67238](https://github.com/zed-industries/zed/issues/67238)), and background redraw timers/Metal triple-buffering defeat `< 0.2%` occluded idle targets ([zed#23479](https://github.com/zed-industries/zed/issues/23479)).
   - **Fix:** Patch Ringo's GPUI fork (isolated in `ringo_ui_platform`) to suppress chords while `markedText` is active, route control keys to `[inputContext handleEvent:]` first, and wire `NSWindow.occlusionState` to suspend all timers and frame emission when hidden.
9. **[HIGH] 500 MB transcripts & 10,000-session cold start:** Loading full transcripts into RAM or scanning 10K+ files on launch triggers OOMs and startup crash-loops ([codex#41614](https://github.com/openai/codex/issues/41614)).
   - **Fix:** Store transcripts in offset-indexed append-only segment files, hydrate only a sliding viewport window in RAM, use copy-on-write parent pointers `(parent_thread_id, parent_seq)` on thread fork, and load the sidebar in pages of 100 (async FSEvents reconciliation; from the index of item 2 if one proves necessary).
10. **[HIGH] macOS Dock `PATH` races:** Capture login-shell `PATH` once at startup (3s timeout, deduplicated) before spawning any CLI/MCP, and launch embedded PTYs as non-login shells inheriting that resolved env ([zed#60800](https://github.com/zed-industries/zed/issues/60800)).

---

## 7. Security, macOS Distribution & Trust Boundaries

### Hardened Runtime, Signing, TCC & Auto-Updates

- **Minimal-entitlement host:** Ship signed with Developer ID + `--options runtime` + notarization (`notarytool`) and **zero** `cs.*` exception entitlements by default—spawning unmodified external CLIs does not require `disable-library-validation`. Only declare personal-information entitlements (`AppleEvents`, etc.) + `Info.plist` usage descriptions if explicitly needed for child MCPs ([claude-code#52712](https://github.com/anthropics/claude-code/issues/52712)).
- **TCC persistence across updates:** Because `tccd` keys grants to the code-signing designated requirement (`DR`) + bundle ID, add a CI release gate diffing `codesign -dr -` and entitlements between old/new builds. Terminate detached helpers cleanly before swapping bundles (avoiding post-update `EPERM` like [orca#13921](https://github.com/stablyai/orca/issues/13921)), and avoid scanning `~` across iCloud/Google Drive File Provider symlinks ([claude-code#85586](https://github.com/anthropics/claude-code/issues/85586)).
- **Auto-updater:** Default to **Sparkle 2** (EdDSA signatures, inside-out signing, phased rollouts, delta updates, Homebrew `auto_updates true`). If a zero-ObjC Rust updater (`minisign`) is chosen instead, enforce Ed25519 verification, monotonic version checks, symlink preservation, `renamex_np(RENAME_SWAP)`, and clean helper shutdown.
- **`sandbox-exec`:** Remains the right `< 5 ms` native macOS process sandbox (`apple/containerization` is Linux-VM-only at ~800 ms; [apple/containerization#737](https://github.com/apple/containerization/issues/737)); strip/ignore its stderr deprecation warning in Ringo's stream parsers.

### Untrusted-Repo, Prompt-Injection & Secret Defenses

- **Fail-closed workspace trust:** Never load `.ringo/hooks.json`, `.claude/settings.json`, `.mcp.json`, or repo env overrides before explicit user workspace trust ([CVE-2025-59536](https://research.checkpoint.com/2026/rce-and-api-token-exfiltration-through-claude-code-project-files-cve-2025-59536/)). Mount or pre-create hook/config paths read-only inside agent sandboxes so sandboxed code cannot forge persistent `SessionStart` hooks ([CVE-2026-25725](https://nvd.nist.gov/vuln/detail/CVE-2026-25725)).
- **Centralized hardened `GitCommand` builder:** Always prepend `-c safe.bareRepository=explicit -c core.fsmonitor=false -c core.hooksPath=/dev/null -c core.pager=cat` and refuse `diff.external`, `textconv`, and `filter.*` on untrusted repos ([CVE-2026-26268](https://novee.security/blog/cursor-ide-cve-2026-26268-git-hook-arbitrary-code-execution/)). With hooks off, Git LFS's `pre-push` hook does not upload its files either, so in a trusted repository that uses LFS, run `git lfs push` before the push.
- **Symlink & ANSI/OSC escape hygiene:** Reject `.git` as a worktree name and enforce `canonicalize(path).starts_with(canonicalize(worktree_root))` (`O_NOFOLLOW_ANY`) on all file/worktree ops ([CVE-2026-55607](https://www.sentinelone.com/vulnerability-database/cve-2026-55607/)). Strip C0/C1 control bytes from diff views, approval dialogs, and window titles, and disable **OSC 52** clipboard writes by default ([CWE-150](https://github.com/JanDeDobbeleer/oh-my-posh/security/advisories/GHSA-fwjx-9p69-h25h)).
- **Redact-before-persist sink:** Scrub ambient env secrets before spawning MCP/CLI children and pass every command, journal entry, "always allow" permission rule, and crash report through a single redaction sink before hitting disk or clipboard ([Adversa.ai, Dec 2026](https://adversa.ai/blog/top-ai-coding-agent-security-resources-december-2026/)).

### Later: Local IPC & Remote Access Security Prep

- **Local Unix domain socket:** Place inside a `0700` directory with `0600` socket perms; verify peer `euid == geteuid()` via `getpeereid` / `LOCAL_PEERCRED` (or `LOCAL_PEERTOKEN` audit token for binary identity).
- **HTTP/WebSocket hardening (when remote/Tailscale clients attach):** Strictly allowlist `Host` (`localhost`, `127.0.0.1`, `[::1]`, explicit Tailscale host) to block DNS rebinding, enforce exact `Origin` allowlisting (denying `Origin: null`), normalize request paths before auth middleware, and require a constant-time-verified per-session bearer/pairing token with rate limiting even on loopback (defending against "[ClawJacked](https://labs.cloudsecurityalliance.org/research/csa-research-note-clawjacked-websocket-local-agent-hijack-20/)"-style hijacking, where a web page connects to a local agent).

---

## 8. GPUI Fork Hygiene, Testing Pyramid, Observability & Accessibility

### Maintaining Ringo's GPUI Fork Without Upstream Drift Pain

- Standalone [`zed-industries/gpui`](https://github.com/zed-industries/gpui) publishes paired `(gpui, gpui_platform)` crates (pre-1.0, no MSRV guarantee, breaking changes allowed).
- Pin exact `(gpui, gpui_platform)` commits with committed `Cargo.lock` and a machine-readable `fork.toml` validated by `xtask fork validate` (following [`BumpyClock/gpui/UPSTREAM.md`](https://github.com/BumpyClock/gpui/blob/main/UPSTREAM.md)). Classify every upstream commit in `BASE..TARGET` before importing, and run preservation contract tests *first* so fork invariants (IME, occlusion, AccessKit focus) are never silently overwritten.
- Isolate all fork-only platform hooks behind a thin internal `ringo_ui_platform` crate; keep `ringo_cli` and core domain crates 100% free of `gpui` dependencies.

### 3-Tier Testing Pyramid

1. **Tier 1 — Engine Deterministic Simulation Testing (DST):** Inject `Clock`, `Rng`, `JournalFs`, and `SubprocessRunner` traits into `Conversation<E>`, `Journal`, `ExecutionProfile`, and `QuotaState` (zero `Instant::now()`, zero `HashMap` iteration—use `BTreeMap`/`IndexMap`). Run `turmoil`-style crash-consistent simulations verifying `genesis + replay(journal)` equals the live thread state the journal owns, across power loss, torn lines, and epoch transitions, including a profile change while an approval is open. The quota ledger is tested apart, against its own file: a crash between a reservation and its turn's start gives the quota back, and a crash after the turn was sent keeps it counted until the limits are read again, so quota is neither lost for good nor spent twice.
2. **Tier 2 — Headless GPUI UI Tests:** Use `#[gpui::test]` with `TestAppContext` / `VisualTestContext` (`features = ["test-support"]`). Route all timers through `cx.background_executor()` (never `tokio::time::sleep`), test timer boundaries with `TestAppContext::run_until_parked()` + `advance_clock()`, and run CI with `GPUI_LEAK_DETECTION=1` (`App::assert_no_new_leaks`).
3. **Tier 3 — Real macOS Performance & AX Smoke Gates:** Gate releases on `scripts/bench_idle.py --pid <gui-pid> --gpu --duration 30` (target `< 250 ms` cold start, `< 1%` focused idle CPU, `< 0.2%` occluded, GPU within the [idle budgets](IDLE-EFFICIENCY.md#target-idle-budgets): `< 2%` above the desktop baseline focused, `0%` occluded; steady-state `phys_footprint` tracked against baseline; the script does not time the start, so that needs its own measurement) plus a real-OS `[NSApp accessibilityFocusedUIElement]` smoke check.

### Local-First Observability & Zero-PII Crash Diagnostics

- **Ring-buffered flight recorder:** Use a bounded in-memory `tracing_subscriber::Layer` (with its own `ringo=debug,warn` per-layer filter, and the `info` filter put only on the ordinary log layer: a global `info` filter would drop debug events before the recorder sees them) and `OnceTrigger` snapshot dump on error/panic—zero continuous disk log rotation bloat.
- **Privacy by construction:** Run allowlisted structured logging + a redacting `Layer` *before* events enter the ring buffer so prompts, source code, and tokens never exist in memory dumps or `ringo report` bundles. Avoid calling Apple's private `_os_log_impl` directly from Rust.
- **Deadlock-safe panic hook:** Guard with `Once`/atomic re-entrancy flag, perform best-effort `try_lock` `Journal` flush, snapshot the flight recorder, and `killpg` tracked child PGIDs before exit.

### Keyboard-First UX & macOS Accessibility

- **Focus & keyboard navigation:** Register explicit `Tab`/`Shift-Tab` actions calling `window.focus_next(cx)` / `window.focus_prev(cx)` (GPUI does not bind them automatically), wrap every interactive control with `.tab_stop(true)` and `.focus_visible(...)`, and keep PTY/diff/composer key contexts strictly isolated.
- **VoiceOver & macOS dictation (`gpui#201`):** Upstream `gpui_macos` AccessKit currently subclasses the window content view instead of first-responder `GPUIView`, causing `AXFocusedUIElement` to return `AXWindow` (breaking VoiceOver focus and dictation paste). Track/patch [gpui#201](https://github.com/zed-industries/gpui/issues/201) inside `ringo_ui_platform` and lock it with a fork preservation test.
- **Theme tokens (OCP):** Centralize `ui_font_size`, `buffer_font_size`, `high_contrast`, `density`, and `focus_ring` in a single `ThemeTokens` struct consumed by all views.

---

## 9. Implementation Sequencing & Verification Gates

Wire the mode abstraction and safety foundations into the shared Rust engine first so both TUI and GPUI consume the exact same contract:

1. **Step 1 — Engine `ExecutionProfile`, Epoch Safety & Process/Lock Hardening:**
   - Introduce `ExecutionProfile` (`Normal` / `Experimental(ExperimentalFlags)`), the new `AdapterCapabilities` fields, `(turn_id, profile_epoch)`, `flock` per-thread leases, PGID journaling/reaping, temp `GIT_INDEX_FILE` checkpoints, [locked worktrees with a repair path](#keeping-worktree-records-alive), hardened `GitCommand`, the quota ledger, and the `WarmPool` cap and memory watchdog in `cli/src/`.
   - **Gate:** DST crash-recovery suite passes across 1,000+ seeded fault runs; all `gate_*` and LSP adapter contract tests pass; `Normal` and `Experimental` emit byte-identical `Journal`/`usage.jsonl` schemas.
2. **Step 2 — Normal-Mode Low-Risk Savings Refinements:**
   - Run the paired cache experiment for `D1` (`warm_fanout`, already built) and turn it on by default only on a backend where it wins. Ship the `D2`/`D6` prefix-stability CI check, `ledger.py base --max-rise` monitor, pre-launch MCP/built-in trimming, smart 1h/5m TTL env policy, and retry/compaction circuit breaker.
   - Repeat `cli-pilot-v2` across ≥24 tasks on Claude and Codex with `/mode full` parity before promoting `zero_mcp_cli_hints` in Normal Mode.
   - **Gate:** Paired weighted-cost (`W`) 95% CI upper bound `< 1.0` with 0% pass-rate drop, and for `zero_mcp_cli_hints` also the ≥5% win that Section 2 asks for.
3. **Step 3 — GPUI Normal-First Vertical Slice (aligns with [DESKTOP-APP.md](DESKTOP-APP.md) Phases 1–4):**
   - Stand up `ringo_ui_platform` (`fork.toml` + IME/occlusion/AccessKit patches) and ship P0 Normal Mode: Attention Queue, plan limits (`QuotaState`) + warm-cache countdown pill, inline diff comment batcher, 256 KB/10k-line diff circuit breaker, worktree PTY escape hatch, and local-first worktree cleanup.
   - **Gate:** `scripts/bench_idle.py` meets `< 1.0%` focused / `< 0.2%` occluded CPU, GPU `< 2%` above the desktop baseline focused and `0%` occluded; launch, timed separately, is `< 250 ms`; `GPUI_LEAK_DETECTION=1` passes; `codesign -dr -` CI check passes.
4. **Step 4 — Experimental Drawer, Thread Forking & Graduation Loop:**
   - Expose per-thread `Fork to Experimental`, granular `ExperimentalFlags`, Compaction Diff strip, and Boundary-Aware Provider Handoff.
   - **Gate:** Copy-on-write fork leaves original thread journal/worktree untouched; every promoted feature clears its Section 2 quantitative graduation bar before moving into `Normal`.
