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

In [`cli/src/agent_command.rs`](../../cli/src/agent_command.rs), the Claude shell adapter already enables `--safe-mode`, `--disable-slash-commands`, attribution suppression (`{"commit":"","pr":""}`), and the 16-tool `OUT_OF_TURN_TOOLS` denylist in [`cli/src/permissions.rs`](../../cli/src/permissions.rs). Those already cut Claude's trivial-turn cost from ~50.2k down to ~9.3k on `2.1.316` ([Shell reference](../reference/SHELL.md#modes-and-permissions)).

What still loaded on the observed `2.1.353` `"hello"` turn (with `slash_commands: []`, `skills: []`, `mcp_servers: []`):

- **Claude Code's full built-in system prompt** — the shell uses `--append-system-prompt-file`, never `--system-prompt-file`.
- **13 built-in/default tools** (up from 10 on `2.1.322–2.1.323` and 11 on `2.1.335–2.1.345`):
  `Task`, `Bash`, `Edit`, `McpTaskCheck`, `Monitor`, `NotebookEdit`, `Read`, `SavePlugin`, `TaskStop`, `ToolSearch`, `WebSearch`, `Write`, and `mcp__claude-code-remote__list_events`.
  - Across **279** local recorded Claude jobs, **4** of those 13 tools had **0 calls**: `NotebookEdit`, `McpTaskCheck`, `SavePlugin` (new in `2.1.353`), and `mcp__claude-code-remote__list_events` (new in `2.1.353`).
  - Observed tool calls across those 279 jobs: `Bash` (2,669), `Edit` (92), `Read` (60), `ToolSearch` (56), `Write` (45), `WebSearch` (43), `Monitor` (28), `Agent` (12), `TaskStop` (12), `SubagentHandback` (8), `WebFetch` (5), `Glob` (3), `Grep` (1), plus connector/ask MCP tools.
- **5 built-in agents** (`claude`, `Explore`, `general-purpose`, `Plan`, `web-fetch`) and **7 built-in plugins** (`cc-plugin-agents-md`, `cc-plugin-telemetry`, `cc-plugin-privacy`, `cc-plugin-plugin-authoring`, `cc-plugin-flag-gate`, `cc-plugin-flag`, `cc-plugin-verbs` — 2 more than `2.1.345`). Three user plugins also appear in `init`, though `--safe-mode` documents disabling installed plugins while keeping built-in plugins active.

Ruled out previously:

- **`--bare` (Claude):** drops OAuth/keychain login and requires API-key authentication ([RRSI campaign](../evaluation/RRSI-CAMPAIGN.md)).
- **`--setting-sources ""` (Claude):** measured on `2.1.322`; saved only 361 tokens (`10,655 → 10,294`) and dropped the user's deny rules ([Shell reference](../reference/SHELL.md#an-agent-asks-another)). Used only for a turn that has Ringo's own [hooks](../reference/SHELL.md#hooks-in-claude-turns), which passes those rules on itself.

## 2. Proposed design

Introduce an opt-in, Ringo-owned system prompt layer for interactive shell turns, structured as a **shared core contract plus thin per-provider adapters**, paired with explicit tool allowlisting so new vendor tools stop leaking into prompts silently.

### Release layout

Use three top-level files in the existing prompt inventory.

| File | Responsibility |
| --- | --- |
| `prompts/shell-core.md` | Editing, verification, citations, permissions and recursion limits |
| `prompts/shell-claude.md` | Claude tool names and formatting |
| `prompts/shell-codex.md` | Codex patch and shell conventions |

[Python inventory](../../src/releases.py) uses a nonrecursive Markdown glob. The [Rust updater](../../cli/src/updates.rs) also reads only immediate children. A nested `prompts/shell/` directory would escape both inventories. Before shipping, build a fixture bundle and check that both inventories contain all three files with identical hashes. Test the installed bundle, including missing and modified files. Reject an incomplete custom prompt before sending a turn.

### Per-provider mechanism and feasibility

| Provider | Override mechanism | Current Ringo usage | Interactive-shell feasibility |
| --- | --- | --- | --- |
| **Claude** | `--system-prompt-file` (or `--system-prompt`) | Used by pipelines ([`src/harness.py`](../../src/harness.py), [`cli/src/rt/harness.rs`](../../cli/src/rt/harness.rs)); shell uses `--append-system-prompt-file` | **Feasible, verify live.** `claude --help` lists `--system-prompt` top-level and `--system-prompt[-file]` under `--bare`; confirm `--system-prompt-file` still works outside `--bare` on `2.1.353` and in `auto` mode. Note: `--exclude-dynamic-system-prompt-sections` is ignored with `--system-prompt`. |
| **Codex** | `-c model_instructions_file=...` (plus optional `model_catalog_json`) | Used by lean pipelines ([`src/backends.py`](../../src/backends.py), [`cli/src/rt/backends.rs`](../../cli/src/rt/backends.rs)); cut `codex-chatgpt` writer input `12,617 → 2,479` ([Improvement log](../evaluation/IMPROVEMENT-LOG.md)) | **Feasible, verify live.** Separate from `thread["developerInstructions"]` in [`cli/src/agent_command.rs`](../../cli/src/agent_command.rs). Unlike the tool-free review preset, the shell must keep the coding tool fields it needs rather than stripping all of `CATALOG_TOOL_FIELDS`. |
| **Local worker** | Built directly in [`cli/src/local_agent.rs`](../../cli/src/local_agent.rs) | Already 100% Ringo-owned | **Already done.** Can share behavioral conventions from `shell-core.md` if desired. |
| **Agy** | None exposed | [`cli/src/agent_command.rs`](../../cli/src/agent_command.rs) passes stream-json and permissions only | **Not supported today.** `agy --help` has no system-prompt override flag (only `--disable-slash-commands`, which Ringo does not currently pass). |

### Prefix and cache layout

Keep the prompt order strictly static-to-dynamic to maximize prompt-cache reuse across Ringo turns and repositories:

1. **Static Ringo core + provider delta** (changes only on Ringo updates; identical within a provider/mode).
2. **Static tool allowlist** (constant per mode so tool-schema prefix does not churn per prompt).
3. **Semi-static user/project layers** (`rules.md`, specialist `agent.md`, expanded `CLAUDE.md`/`AGENTS.md`).
4. **Dynamic per-turn context** (`cwd`, git state, active `/env use` context when changed, handoff record, user message) placed in the user turn rather than the system prefix.

### Accompanying tool hygiene (independent of prompt replacement)

The effective tool set is the intersection of the candidate list, provider capabilities and the user's existing permissions. Keep the [shell adapter](../../cli/src/agent_command.rs) checks and `OUT_OF_TURN_TOOLS` in every arm. The experiment can remove capabilities only. Apply these controls before constructing the command and verify them again at the permission host.

- For Claude, retain `--disallowed-tools`, user deny rules and approval channels. When web access is off, deny both `WebSearch` and `WebFetch` in every mode. When on, include them only if existing policy permits them.
- Start read-only trials with `Read`, `Glob` and `Grep`. Preserve the read-only sandbox and exclusion of write-capable connectors. Do not add shell or edit tools on a read-only turn in any mode.
- On edit-capable turns, test `Bash`, `Edit` and `Write` with the existing ask or auto policy. Keep `always_ask` intact. Test notebook, delegation, connector and deferred-tool availability explicitly before removing a tool for low usage.
- For Codex, preserve the sandbox and approval policy independently of the prompt. A configuration change must invalidate incompatible warm processes and resumed sessions.
- Measure deferred tool search separately. Disabling it may increase startup cost by loading schemas eagerly.
- **Keep `--system-prompt-snapshot off` compatibility** on resumed Claude sessions when Ringo updates the composed prompt/instructions, and preserve `BaseBreakdown` reporting in [`cli/src/base_prompt.rs`](../../cli/src/base_prompt.rs) by recording Ringo's own prompt bytes distinctly from `vendor`.
- **Keep vendor default as fallback.** Gate the custom prompt behind an explicit opt-in setting (e.g. `RINGO_SYSTEM_PROMPT=ringo` or `/prompt mode ringo|vendor`), defaulting to `vendor` until evaluation passes.

## 3. Alternatives considered

| Option | Summary | Expected raw start reduction | Risk to quality | Maintenance burden |
| --- | --- | --- | --- | --- |
| **A. Status quo** | Keep vendor prompts, `OUT_OF_TURN_TOOLS` denylist, and `--append-system-prompt-file` | None (and drifts upward as CLIs add tools/plugins) | None | Low, except reacting to upgrade regressions |
| **B. Tool trimming trial** | Per-mode `--tools` allowlist + deny unused tools (`SavePlugin`, `McpTaskCheck`, `mcp__claude-code-remote__list_events`, conditional `NotebookEdit`) + test `--exclude-dynamic-system-prompt-sections` on Claude (and `--disable-slash-commands` on `agy`) | Unknown until measured with both cold and warm starts | May remove needed tools | Low |
| **C. Prompt-only trial** | Test the shared core and adapter with the unchanged tool policy | Potentially large (unmeasured on interactive shell; pipeline Codex saw −80.4% on a tool-free writer call) | **High if shipped unmeasured** | High |
| **D. Combined trial (recommended after B and C)** | Test both changes together after evaluating their independent effects. Keep A as the default until a candidate passes section 7 | Unmeasured | Low while opt-in; gated before default | Medium (only maintained for providers that pass eval) |

## 4. Hypotheses to test

- **Lower startup cost.** Removing vendor prose for IDE hooks, slash commands, workflows, remote control, plugin authoring, and plan/ask flows may cut the uncached/cache-write cost paid on new sessions, CLI upgrades, and fresh restarts, and leave more context window for code.
- **Fewer conflicting instructions.** Ringo's prompt can describe the exact modes (`read`/`ask`/`auto`), exact mounted tools, `rules.md`, and handoff record—eliminating workarounds like `CODEX_IN_RINGO` in [`cli/src/lib.rs`](../../cli/src/lib.rs) and removing vendor instructions referencing denied tools.
- **Cross-provider behavioral consistency.** One shared core contract could encourage consistent defaults (minimal edits, running checks, citing paths, refusing recursive Ringo invocation), while thin deltas adapt only to provider tool schemas and model quirks.
- **Cache reuse.** Moving dynamic metadata later may improve reuse. Verify actual cache reads at matched idle times.
- **Predictable upgrades via allowlisting.** Pairing the prompt with `--tools` (Claude) and explicit catalog control (Codex) prevents vendor CLI updates from silently adding unused tool definitions to every call.
- **Easier inspection and versioning.** Record the hash of the core and adapter that Ringo supplied. The hash cannot attest to any additional instructions a provider inserts.
- **Reuses existing infrastructure.** Both Claude's `--system-prompt-file` and Codex's `model_instructions_file` are already proven in Ringo's pipeline runtime.

## 5. Disadvantages

- **Loss of vendor prompt tuning.** Anthropic and OpenAI invest heavily in tuning built-in prompts for edit accuracy, tool-error recovery, shell safety, diff hygiene, and knowing when to stop. Rewriting from scratch means re-earning that behavior empirically.
- **Per-provider duplication and complexity.** A single generic prompt rarely performs optimally across model families; maintaining `shell-core.md` plus `shell-claude.md` and `shell-codex.md` (plus fallback `vendor` mode) adds configuration surface, code paths, and test matrix combinations.
- **Asymmetric provider support.** `agy` offers no system-prompt override today, so Ringo cannot deliver one uniform prompt stack across all four providers.
- **Evaluation cost and delay.** You cannot claim savings or parity from a trivial `"hello"` turn. Validating quality requires paired multi-step coding tasks with real inference, costing time and quota up front.
- **No automatic benefit from vendor prompt improvements.** When Anthropic or OpenAI ship better tool-use or coding guidance in a new CLI version, users on Ringo's custom prompt do not receive it unless Ringo manually reviews and ports it.
- **Separate warm-pool / cache prefix key.** Supporting both `vendor` and `ringo` prompt modes splits cache prefixes and warm-process compatibility keys if users toggle modes mid-session.

## 6. Drawbacks and risks

These are the deeper failure modes that can make the change *net worse* even when turn-1 input tokens look smaller:

- **Net token blowup from extra retries and turns.** A shorter prompt that causes even one extra mis-called tool, failed edit, or retry loop on a 50k–150k context turn can easily erase a 3k–6k startup saving and end up costing *more* total tokens and cost-weighted usage (**W**).
- **Silent safety and permission drift.** Vendor prompts reinforce boundaries around destructive commands, prompt injection in repo files, secrets, and mode limits. Dropping them shifts more reliance onto Ringo's harness enforcement (deny rules, sandboxes, `always_ask`, approval channels) and increases the blast radius of any harness bug.
- **Fragile coupling to evolving CLI internals.** Changing tool schemas, renamed parameters, deferred-tool loading, or hidden assumptions in `claude` / `codex` (e.g., `claude --help` already notes `--exclude-dynamic-system-prompt-sections` does not apply with `--system-prompt`, and `--system-prompt-file` must be confirmed outside `--bare`) can silently break Ringo turns on routine user CLI updates.
- **Potential loss of cross-CLI cache sharing.** On observed `2.1.337`/`2.1.339` runs, ~6.8k of the ~9.0k base was already read from cache across sessions sharing the same `cwd`. Replacing the stock prompt may reduce prefix sharing with standalone `claude` or `codex` sessions on the same machine (matching prefixes alone do not prove a cache hit).
- **Measurement distortion and confirmation bias.** Without fixing `ctx_first_base`'s `bytes / 4` approximation or reporting complete totals including retries, failed tasks, and **W** ([Token usage](../reference/TOKEN-USAGE.md)), a custom prompt can appear to "save 5k tokens" on startup while quietly degrading completion rate or real plan cost.
- **Prompt sprawl over time.** Teams tend to patch every benchmark failure by appending rules to `shell-core.md`, slowly regrowing the custom prompt back toward the vendor prompt's size—without the vendor's systematic evals.
- **Subscription/account compatibility risk.** Interactive OAuth paths (especially Claude `auto` mode and Codex `app-server` modes) may behave differently with overridden base instructions than non-interactive pipeline calls; this must be verified before recommending broad use.

## 7. Evaluation plan and promotion gate

Following [Engineering objectives](../evaluation/ENGINEERING-OBJECTIVES.md) and [Token usage](../reference/TOKEN-USAGE.md), no custom prompt becomes a default without a **paired comparison** against the stock prompt on identical models, efforts, repositories, and tasks:

### Offline checks before inference

Test the release inventory and compare actual command arguments and approval behavior across read, ask and auto, web on and off, and fresh and resumed sessions. Exercise a denied edit, a denied web request, an approval-required command, an unavailable connector and an untrusted repository instruction. Any expansion of permissions blocks the trial. For unknown CLI versions or failed compatibility checks, stay on vendor settings with the original restrictions and explain why. Never replay a partially executed turn automatically.

### Authorized live evaluation

1. Confirm OAuth, tool discovery, approval routing and prompt overrides on each supported CLI version. Verify resumed turns after changing modes. These checks require explicit inference authorization.
2. Compare stock against tool trimming alone, prompt replacement alone and the combination. Change deferred tool search separately. Randomize arm order within each task and separate cold starts from warm resumes. Pin provider, CLI, model, effort, task and repository revision. Keep the evaluation tasks separate from prompt development.
3. Cover read-only questions, targeted edits, refactors, notebook work, failed checks, connector use and tool recovery. Include rare capabilities even if they were absent in the local sample. Record verified outcomes, first-token and total latency, denials and unexpected approvals.
4. Divide all tokens and weighted usage spent across attempts, retries and failures by verified successes. A zero-success arm fails. Keep providers and model weights separate. Missing usage makes the cost comparison inconclusive. Use zero-record starts for startup estimates and report whole-task consumption separately.

### Promotion decision

Before running the study, register the task count, minimum useful reduction in both T and W, latency ceiling and paired uncertainty method. Until those values are approved, both B and C stay experimental. Promote per provider only if verified pass rate meets or exceeds stock, neither metric misses its registered reduction, latency stays within budget and there are zero new safety or permission regressions. Report paired intervals and retain stock when results are inconclusive.

Retain a vendor rollback switch and invalidate stale prompt or tool configurations on rollback. Recheck compatibility on vendor upgrades. No live trial, default change or release is authorized by this proposal.
