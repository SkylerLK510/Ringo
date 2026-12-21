# Ringo-Owned Per-Provider System Prompts

Status: **Proposed (design only — no runtime changes or live measurements yet)**
Date: 2026-12-20

This document proposes replacing vendor default system prompts in Ringo's interactive shell with a Ringo-owned prompt layer—one shared core contract plus thin per-provider adapters—and compares it against narrower, lower-risk alternatives so reviewers can decide whether to prototype and evaluate it.

## 1. Context and problem statement

A fresh interactive Claude session in Ringo starts around **9.0k input tokens** even for a trivial message with no project instructions (`CLAUDE.md`/`AGENTS.md`), no `rules.md`, no handoff record, and no mounted MCP servers.

### Baseline observations (redacted)

| Provider / CLI version | Observation | Source |
| --- | --- | --- |
| Claude Code `2.1.353`, `claude-opus-5-5`, `mode: auto`, 5-byte prompt (`"hello"`), no repo docs or record | `2` uncached input + `9,018` 1h cache write + `0` cache read + `13` output = **9,033 tokens** (`ctx_first_base = 9,024`) | Local shell usage ledger, 2026-12-20 |
| Earlier zero-record Claude turns | `9,976` (`2.1.332`), `8,808` (`2.1.337`), `9,010` (`2.1.345`) | Local shell usage ledger |
| Claude fresh starts sharing a prefix in the same `cwd` | First-call `cache_read` hit **6,754–6,794 tokens** (`2.1.337` / `2.1.339`), occasionally `5,557–5,597`, leaving ~2.2k written fresh before prompt/record | Local shell usage ledger |
| Codex (`0.170.0` trivial `codex exec` turn) | `13,793` before disabling skills list and question tool; **`12,893`** after | [Shell reference](../reference/SHELL.md#modes-and-permissions) |
| Codex (`0.172.0`–`0.175.0` recorded `ctx_first_base`) | `12.2k–16.7k` (includes runs with inline records; see measurement note below) | Local shell usage ledger |

Two notes matter when reading those numbers:

1. **This is not a regression in `25d786f`.** Ringo's zero-record Claude start has hovered near 8.8k–10.0k across `2.1.332`–`2.1.353`. Earlier `14.5k–17.3k` `ctx_first_base` values on `2.1.339` carried large inline handoff records (up to ~59.5 KB); [`cli/src/lib.rs`](../../cli/src/lib.rs) computes `ctx_first_base` by subtracting `sent_bytes / 4`, which undercounts dense records and inflates the reported base.
2. **Per-section attribution inside the 9,018 tokens is not exposed.** Claude Code's `system/init` event lists loaded tools, agents, and plugins, not token counts per section. Exact savings for any change below must be measured live in a paired A/B run.

### What Ringo already strips vs. what remains

In [`cli/src/agent_command.rs`](../../cli/src/agent_command.rs), the Claude shell adapter already enables `--safe-mode`, `--disable-slash-commands`, attribution suppression (`{"commit":"","pr":""}`), and the 15-tool `OUT_OF_TURN_TOOLS` denylist in [`cli/src/lib.rs`](../../cli/src/lib.rs). Those already cut Claude's trivial-turn cost from ~50.2k down to ~9.3k on `2.1.316` ([Shell reference](../reference/SHELL.md#modes-and-permissions)).

What still loaded on the observed `2.1.353` `"hello"` turn (with `slash_commands: []`, `skills: []`, `mcp_servers: []`):

- **Claude Code's full built-in system prompt** — the shell uses `--append-system-prompt-file`, never `--system-prompt-file`.
- **13 built-in/default tools** (up from 10 on `2.1.322–2.1.323` and 11 on `2.1.335–2.1.345`):
  `Task`, `Bash`, `Edit`, `McpTaskCheck`, `Monitor`, `NotebookEdit`, `Read`, `SavePlugin`, `TaskStop`, `ToolSearch`, `WebSearch`, `Write`, and `mcp__claude-code-remote__list_events`.
  - Across **279** local recorded Claude jobs, **4** of those 13 tools had **0 calls**: `NotebookEdit`, `McpTaskCheck`, `SavePlugin` (new in `2.1.353`), and `mcp__claude-code-remote__list_events` (new in `2.1.353`).
  - Observed tool calls across those 279 jobs: `Bash` (2,669), `Edit` (92), `Read` (60), `ToolSearch` (56), `Write` (45), `WebSearch` (43), `Monitor` (28), `Agent` (12), `TaskStop` (12), `SubagentHandback` (8), `WebFetch` (5), `Glob` (3), `Grep` (1), plus connector/ask MCP tools.
- **5 built-in agents** (`claude`, `Explore`, `general-purpose`, `Plan`, `web-fetch`) and **7 built-in plugins** (`cc-plugin-agents-md`, `cc-plugin-telemetry`, `cc-plugin-privacy`, `cc-plugin-plugin-authoring`, `cc-plugin-flag-gate`, `cc-plugin-flag`, `cc-plugin-verbs` — 2 more than `2.1.345`). Three user plugins also appear in `init`, though `--safe-mode` documents disabling installed plugins while keeping built-in plugins active.

Ruled out previously:

- **`--bare` (Claude):** drops OAuth/keychain login and requires API-key authentication ([RRSI campaign](../evaluation/RRSI-CAMPAIGN.md)).
- **`--setting-sources ""` (Claude):** measured on `2.1.322`; saved only 361 tokens (`10,655 → 10,294`) and dropped the user's deny rules ([Shell reference](../reference/SHELL.md#an-agent-asks-another)).

## 2. Proposed design

Introduce an opt-in, Ringo-owned system prompt layer for interactive shell turns, structured as a **shared core contract plus thin per-provider adapters**, paired with explicit tool allowlisting so new vendor tools stop leaking into prompts silently.

```text
prompts/shell/
  core.md            # Shared Ringo contract: edit discipline, verification, citation,
                     # read/ask/auto semantics, no recursive Ringo invocation
  claude.md          # Thin delta for Claude CLI tool names/behaviors and formatting
  codex.md           # Thin delta for Codex CLI tool names/behaviors (e.g. patch/shell)
```

*(Exact paths are illustrative; placing them under `prompts/` preserves the updater's top-level release-bundle contract documented in [`CONTRIBUTING.md`](../../CONTRIBUTING.md#repository-map).)*

### Per-provider mechanism and feasibility

| Provider | Override mechanism | Current Ringo usage | Interactive-shell feasibility |
| --- | --- | --- | --- |
| **Claude** | `--system-prompt-file` (or `--system-prompt`) | Used by pipelines ([`src/harness.py`](../../src/harness.py), [`cli/src/rt/harness.rs`](../../cli/src/rt/harness.rs)); shell uses `--append-system-prompt-file` | **Feasible, verify live.** `claude --help` lists `--system-prompt` top-level and `--system-prompt[-file]` under `--bare`; confirm `--system-prompt-file` still works outside `--bare` on `2.1.353` and in `auto` mode. Note: `--exclude-dynamic-system-prompt-sections` is ignored with `--system-prompt`. |
| **Codex** | `-c model_instructions_file=...` (plus optional `model_catalog_json`) | Used by lean pipelines ([`src/backends.py`](../../src/backends.py), [`cli/src/rt/backends.rs`](../../cli/src/rt/backends.rs)); cut `codex-chatgpt` writer input `12,617 → 2,479` ([Improvement log](../evaluation/IMPROVEMENT-LOG.md)) | **Feasible, verify live.** Separate from `thread["developerInstructions"]` in [`cli/src/agent_command.rs`](../../cli/src/agent_command.rs). Unlike the tool-free review preset, the shell must keep the coding tool fields it needs rather than stripping all of `CATALOG_TOOL_FIELDS`. |
| **Local worker** | Built directly in [`cli/src/local_agent.rs`](../../cli/src/local_agent.rs) | Already 100% Ringo-owned | **Already done.** Can share behavioral conventions from `core.md` if desired. |
| **Agy** | None exposed | [`cli/src/agent_command.rs`](../../cli/src/agent_command.rs) passes stream-json and permissions only | **Not supported today.** `agy --help` has no system-prompt override flag (only `--disable-slash-commands`, which Ringo does not currently pass). |

### Prefix and cache layout

Keep the prompt order strictly static-to-dynamic to maximize prompt-cache reuse across Ringo turns and repositories:

1. **Static Ringo core + provider delta** (changes only on Ringo updates; identical within a provider/mode).
2. **Static tool allowlist** (constant per mode so tool-schema prefix does not churn per prompt).
3. **Semi-static user/project layers** (`rules.md`, specialist `agent.md`, expanded `CLAUDE.md`/`AGENTS.md`).
4. **Dynamic per-turn context** (`cwd`, git state, active `/env use` context when changed, handoff record, user message) placed in the user turn rather than the system prefix.

### Accompanying tool hygiene (independent of prompt replacement)

- **Claude:** replace the static `OUT_OF_TURN_TOOLS` denylist with a per-mode `--tools` allowlist while keeping `--disallowed-tools` as defense-in-depth for MCP tools (`mcp__claude-code-remote__list_events`, etc.):
  - `read` mode: `Read`, `Glob`, `Grep`, `WebSearch`, `WebFetch` (+ `Task`, `TaskStop`, `ToolSearch` only when needed).
  - `ask` / `auto` mode: add `Bash`, `Edit`, `Write`, `Monitor`, `Task`, `TaskStop` (and `NotebookEdit` only when a repository contains `.ipynb` files or opted in; `ToolSearch` when connectors or deferred tools are present).
  - Do **not** blindly set `ENABLE_TOOL_SEARCH=false` without measuring—disabling deferred tool loading can load deferred schemas eagerly and raise the base.
- **Keep `--system-prompt-snapshot off` compatibility** on resumed Claude sessions when Ringo updates the composed prompt/instructions, and preserve `BaseBreakdown` reporting in [`cli/src/base_prompt.rs`](../../cli/src/base_prompt.rs) by recording Ringo's own prompt bytes distinctly from `vendor`.
- **Keep vendor default as fallback.** Gate the custom prompt behind an explicit opt-in setting (e.g. `RINGO_SYSTEM_PROMPT=ringo` or `/prompt mode ringo|vendor`), defaulting to `vendor` until evaluation passes.

## 3. Alternatives considered

| Option | Summary | Expected raw start reduction | Risk to quality | Maintenance burden |
| --- | --- | --- | --- | --- |
| **A. Status quo** | Keep vendor prompts, `OUT_OF_TURN_TOOLS` denylist, and `--append-system-prompt-file` | None (and drifts upward as CLIs add tools/plugins) | None | Low, except reacting to upgrade regressions |
| **B. Zero-loss trim + cache reuse** | Per-mode `--tools` allowlist + deny unused tools (`SavePlugin`, `McpTaskCheck`, `mcp__claude-code-remote__list_events`, conditional `NotebookEdit`) + test `--exclude-dynamic-system-prompt-sections` on Claude (and `--disable-slash-commands` on `agy`) | Small (unmeasured; likely hundreds of tokens on Claude, not thousands); improves cross-directory cache hits | Very low | Low |
| **C. Ringo-owned prompt everywhere** | Immediately replace Claude and Codex default prompts by default | Potentially large (unmeasured on interactive shell; pipeline Codex saw −80.4% on a tool-free writer call) | **High if shipped unmeasured** | High |
| **D. Hybrid (recommended)** | Ship **B** once verified on `2.1.353`; add **C** strictly as an opt-in mode; promote per provider only after a paired coding benchmark passes | Small immediately; potentially large after eval | Low while opt-in; gated before default | Medium (only maintained for providers that pass eval) |

## 4. Advantages

- **Lower fixed token floor on every cold start and compaction handoff.** Removing vendor prose for IDE hooks, slash commands, workflows, remote control, plugin authoring, and plan/ask flows cuts the uncached/cache-write cost paid on new sessions, CLI upgrades, and fresh restarts, and leaves more context window for code.
- **No conflicting instructions.** Ringo's prompt can describe the exact modes (`read`/`ask`/`auto`), exact mounted tools, `rules.md`, and handoff record—eliminating workarounds like `CODEX_IN_RINGO` in [`cli/src/lib.rs`](../../cli/src/lib.rs) and removing vendor instructions referencing denied tools.
- **Cross-provider behavioral consistency.** One shared core contract enforces consistent defaults (minimal edits, running checks, citing paths, refusing recursive Ringo invocation), while thin deltas adapt only to provider tool schemas and model quirks.
- **Deterministic cache layout.** Placing dynamic metadata in the user turn keeps the static system prefix identical across directories and sessions inside Ringo, maximizing 1h cache reuse.
- **Predictable upgrades via allowlisting.** Pairing the prompt with `--tools` (Claude) and explicit catalog control (Codex) prevents vendor CLI updates from silently adding unused tool definitions to every call.
- **Easier inspection and versioning.** Ringo controls, diffs, hashes (`system_prompt_sha256` in spans), and evaluates the exact instructions models receive—unlike opaque vendor prompts that shift silently between CLI versions.
- **Reuses existing infrastructure.** Both Claude's `--system-prompt-file` and Codex's `model_instructions_file` are already proven in Ringo's pipeline runtime.

## 5. Disadvantages

- **Loss of vendor prompt tuning.** Anthropic and OpenAI invest heavily in tuning built-in prompts for edit accuracy, tool-error recovery, shell safety, diff hygiene, and knowing when to stop. Rewriting from scratch means re-earning that behavior empirically.
- **Per-provider duplication and complexity.** A single generic prompt rarely performs optimally across model families; maintaining `core.md` plus `claude.md` and `codex.md` (plus fallback `vendor` mode) adds configuration surface, code paths, and test matrix combinations.
- **Asymmetric provider support.** `agy` offers no system-prompt override today, so Ringo cannot deliver one uniform prompt stack across all four providers.
- **Evaluation cost and delay.** You cannot claim savings or parity from a trivial `"hello"` turn. Validating quality requires paired multi-step coding tasks with real inference, costing time and quota up front.
- **No automatic benefit from vendor prompt improvements.** When Anthropic or OpenAI ship better tool-use or coding guidance in a new CLI version, users on Ringo's custom prompt do not receive it unless Ringo manually reviews and ports it.
- **Separate warm-pool / cache prefix key.** Supporting both `vendor` and `ringo` prompt modes splits cache prefixes and warm-process compatibility keys if users toggle modes mid-session.

## 6. Drawbacks and risks

These are the deeper failure modes that can make the change *net worse* even when turn-1 input tokens look smaller:

- **Net token blowup from extra retries and turns.** A shorter prompt that causes even one extra mis-called tool, failed edit, or retry loop on a 50k–150k context turn can easily erase a 3k–6k startup saving and end up costing *more* total tokens and cost-weighted usage (**W**).
- **Silent safety and permission drift.** Vendor prompts reinforce boundaries around destructive commands, prompt injection in repo files, secrets, and mode limits. Dropping them shifts more reliance onto Ringo's harness enforcement (deny rules, sandboxes, `always_ask`, approval channels) and increases the blast radius of any harness bug.
- **Fragile coupling to evolving CLI internals.** Changing tool schemas, renamed parameters, deferred-tool loading, or hidden assumptions in `claude` / `codex` (e.g., `claude --help` already notes `--exclude-dynamic-system-prompt-sections` does not apply with `--system-prompt`, and `--system-prompt-file` must be confirmed outside `--bare`) can silently break Ringo turns on routine user CLI updates.
- **Loss of cross-CLI prefix cache sharing.** On observed `2.1.337`/`2.1.339` runs, ~6.8k of the ~9.0k base was already read from cache across sessions sharing the same `cwd`. Replacing the stock prompt forfeits any prefix sharing with standalone `claude` or `codex` sessions on the same machine (though Ringo sessions still share Ringo's own prefix, and a smaller prefix lowers cold-write cost).
- **Measurement distortion and confirmation bias.** Without fixing `ctx_first_base`'s `bytes / 4` approximation or reporting complete totals including retries, failed tasks, and **W** ([Token usage](../reference/TOKEN-USAGE.md)), a custom prompt can appear to "save 5k tokens" on startup while quietly degrading completion rate or real plan cost.
- **Prompt sprawl over time.** Teams tend to patch every benchmark failure by appending rules to `core.md`, slowly regrowing the custom prompt back toward the vendor prompt's size—without the vendor's systematic evals.
- **Subscription/account compatibility risk.** Interactive OAuth paths (especially Claude `auto` mode and Codex `app-server` modes) may behave differently with overridden base instructions than non-interactive pipeline calls; this must be verified before recommending broad use.

## 7. Evaluation plan and promotion gate

Following [Engineering objectives](../evaluation/ENGINEERING-OBJECTIVES.md) and [Token usage](../reference/TOKEN-USAGE.md), no custom prompt becomes a default without a **paired comparison** against the stock prompt on identical models, efforts, repositories, and tasks:

1. **Zero-cost / minimal-call smoke checks first (before any benchmark):**
   - Confirm Claude `2.1.353` honors `--system-prompt-file` outside `--bare` under `read`, `ask`, and `auto` modes, with OAuth login preserved.
   - Confirm Codex honors `model_instructions_file` in `app-server` across `read`, `ask`, and `auto` modes while keeping required coding tools.
   - Measure single-turn base tokens for: (a) stock current flags, (b) Option B (`--tools` allowlist + unused-tool denials + `--exclude-dynamic-system-prompt-sections`), (c) Option C (`--tools` + Ringo prompt), and (d) `ENABLE_TOOL_SEARCH=false` vs. default.
2. **Paired multi-step coding benchmark (separate budget approval required):**
   - Fixed task set spanning read-only Q&A, localized edits, multi-file refactors, failing-test debugging, and tool-error recovery.
   - Track per-arm:
     - Verified pass rate (independent checks, no omitted failures).
     - Total tokens per verified passing task (`input + cache_read + cache_write + output`, including retries, extra turns, and failed attempts).
     - Cost-weighted usage (**W**) per verified passing task, keeping Codex credits and Claude weighted tokens separate.
     - Safety/policy adherence (denied commands, `always_ask`, prompt-injection tests, no recursive Ringo runs).
     - Latency (`ttft_ms`, wall-clock elapsed).
3. **Promotion bar (proposed — reviewers to confirm or adjust):**
   - Pass rate is **>=** stock on the paired task set with **zero** new safety/policy regressions.
   - Total tokens **and** cost-weighted usage (**W**) per verified task decrease meaningfully on the target provider (independent decision per provider—Claude can adopt even if Codex stays on stock, or vice versa).
   - Keep `vendor` fallback available via config/env for instant rollback and upgrade triage.
   - Set a soft byte budget for `core.md` + provider delta (e.g., <= 4–6 KB combined) to prevent prompt sprawl.

## 8. Open questions for review

1. **Default path:** Should we ship **Option B** (explicit `--tools` allowlist + denying the 4 unused tools + checking `--exclude-dynamic-system-prompt-sections`) immediately as a standalone low-risk PR, before prototyping Option C?
2. **Promotion threshold:** What exact pass-rate tolerance and minimum token/**W** reduction should gate switching a provider from `vendor` to `ringo` by default?
3. **Tool-set boundaries:** Should `NotebookEdit` be auto-enabled only when a repo contains `.ipynb` files (note: switching tool sets per repo creates two prefix keys), or kept behind an opt-in flag/setting?
4. **Codex catalog handling:** For interactive Codex turns, which exact `CATALOG_TOOL_FIELDS` must remain enabled for editing/subagents, and should Ringo keep `model_instructions_file` off when a user configures custom `developer_instructions` or `AGENTS.md`?
5. **Mode granularity:** Should `core.md` stay identical across `read`/`ask`/`auto` (maximizing cache reuse) or omit write-mode instructions in `read` mode?
6. **Measurement fix:** Should we also stop `ctx_first_base` from inflating on large inline handoff records (e.g., recording `ctx_first_base` only when `record_inline_bytes == 0`, or flagging records with an explicit `record_est` caveat in `ledger.py base`)?
7. **Bundle / updater contract:** Confirm `prompts/shell/` fits cleanly into the existing release bundle inventory and `cli/src/updates.rs` checks with no migration issues.
8. **Fallback trigger:** Should Ringo automatically fall back to `vendor` if an unrecognized CLI version fails compatibility checks, or fail visibly?
