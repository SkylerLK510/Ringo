# `ringo-cli` (Rust terminal workspace and runtime)

[Project home](../README.md) · [Documentation](../docs/README.md) · [Contributing](../CONTRIBUTING.md) · [Native runtime notes](../docs/architecture/NATIVE-RUNTIME.md)

This crate builds the `ringo` binary: the full-screen terminal UI, session conductor, isolated
worktree manager, cross-agent task/evidence engine, read-only MCP gateway, native local worker,
and Rust port of the Python pipeline runtime.

## Module map

All paths below are relative to `cli/src/`.

### Shell and conductor

| Path | Responsibility |
| --- | --- |
| `main.rs` | CLI entry point dispatching interactive shell, pipelines, `check`, `doctor`, `env`, `connect` and updates |
| `lib.rs` | `Session` conductor, job lifecycle, turn dispatch, and handoff framing |
| `registry.rs` | Agent specifications, custom instruction loading, and live-unregisterable agent registry |
| `permissions.rs` | Always-ask rules, command-path normalization, remote-rewrite detection, and permission matching |
| `error.rs` | Typed turn-failure classification (`TurnFailureKind`) and structured runtime errors (`RingoError`) |
| `trace_bridge.rs` | Traceability v2 SHA-256 span bridge for subscription-backed and plain agent turns |
| `peer_handoff.rs` | Per-recipient queues, sign-in checks, read-only questions and editable handoffs |
| `adapter.rs` | Unified adapter protocol and capability contract |
| `agent_command.rs` | Per-adapter command-line construction and environment hygiene |
| `agents.json` | Built-in agent definitions embedded into the binary |
| `awake.rs` | Keep-awake guard during active model calls |
| `base_prompt.rs` | Base prompt layer helpers |
| `framing.rs` | Bounded newline framing for structured agent stdout |
| `images.rs` | External image-attachment markers surviving queues, retries and resume |
| `imports.rs` | `@path` import resolution for project `CLAUDE.md` / `AGENTS.md` |
| `limits.rs` | Provider rate-limit and quota message parsing |
| `session_evidence.rs` | Session-scoped evidence bookkeeping |
| `snapshot.rs` | Git helpers, snapshots and undo storage |
| `turn_patch.rs` | Durable per-turn `change.patch` and `turn.json` for the GUI Changes panel |
| `turn_policy.rs` | Opt-in experimental turn-policy selection |
| `warm.rs` | Warm persistent subprocess pool for `claude` and `codex` |
| `workspace.rs` | Remote workspaces, containers, SSH hosts and inference endpoints (`ringo env`) |

### Terminal UI

| Path | Responsibility |
| --- | --- |
| `tui.rs` | Full-screen `ratatui` shell loop, viewport, input and status bars |
| `tui/bg.rs` | Unified `mpsc` background worker event bus (`BgBus` / `BgEvent`) with panic capture |
| `tui/commands.rs` | Slash-command registry, completion menu and input parser |
| `tui/legacy.rs` | State migration across executable upgrades |
| `tui/markdown.rs` | Incremental Markdown layout and terminal-column wrapping |
| `tui/talk.rs` | Multi-agent `/discuss` state machine |
| `tui/tasks.rs` | Headless `/task` workflow orchestration, durable progress rendering, and ultra reviewer selection |
| `highlight.rs` | Zero-dependency syntax and diff highlighter |
| `theme.rs` | Terminal color palettes (default: `siamese`) |
| `mascot.txt` | Terminal mascot art embedded in the shell |

### Stream parsers

| Path | Responsibility |
| --- | --- |
| `parse/mod.rs` | Adapter dispatcher and fail-closed stream completion checks |
| `parse/types.rs` | Shared parser domain types and step classification |
| `parse/claude.rs` | Claude Code `stream-json` parser |
| `parse/codex.rs` | Codex `app-server` JSON-RPC parser |
| `parse/agy.rs` | Agy `stream-json` parser |
| `parse/local.rs` | Local worker (`ringo local-worker`) JSONL parser |
| `parse/trace.rs` | Pipeline `trace.jsonl` parser |
| `parse/tests.rs` | Parser unit tests |

### Tasks, handoffs and orchestration

| Path | Responsibility |
| --- | --- |
| `task.rs` | Persistent repository-bound tasks stored outside the checkout |
| `task_assignment.rs` | Bounded task assignments and cross-agent handoffs |
| `task_check.rs` | Explicit zero-inference task checks |
| `evidence.rs` | Immutable task-scoped evidence registrations |
| `verify_gate.rs` | Post-turn verification gate and hollow-test scanning |
| `receipt_routing.rs` | Receipt-based agent statistics and routing |
| `routing.rs` | Manual role assignments and capability discovery |
| `decision_ledger.rs` | Decision observations across read turns |
| `context_policy.rs` | Boundary context policy for resumed read turns |
| `conversation_record.rs` | Context handoff and conversation records |
| `htn.rs` | Deterministic HTN scheduler for multi-worktree graphs |
| `orchestrate.rs` | Live MO-3 control plane: graph load, dispatch, verify, merge and undo |
| `worktree.rs` | Ephemeral git worktrees, tamper checks, staging merge and undo |
| `blackboard_lock.rs` | Advisory in-process and file locks for blackboard state |
| `interface_digest.rs` | Deterministic interface digest from unified diffs |
| `state_file.rs` | Atomic state-file read/write helpers |
| `record_select.rs` | Picks what a handoff record holds when not everything fits ([notes](../docs/research/SELECTED-RECORD.md)) |
| `saved_logs.rs` | `ringo log`: the conversations Claude Code and Codex saved ([reference](../docs/reference/CLI.md#read-a-saved-conversation)) |
| `state_ledger.rs` | Persistent state ledger and deterministic epoch brief renderer |

### Libraries (`crates/`)

Two small crates with no dependency on the rest, so that other Ringo programs can use them.

| Path | Responsibility |
| --- | --- |
| `crates/ringo-safety/` | What must not be shown or sent: `places.rs` files that hold secrets, `secrets.rs` text that may hold a credential, `escapes.rs` terminal control codes |
| `crates/ringo-logs/` | Reads saved conversations: `claude.rs` and `codex.rs` the two formats, `show.rs` them as text |

### Read-only gateway and MCP

| Path | Responsibility |
| --- | --- |
| `gateway.rs` | Transport-independent read-only gateway over tasks and evidence |
| `gateway/mcp.rs` | Stdio JSON-RPC 2.0 MCP server (`ringo tools --mcp`) |
| `gateway/orchestrator.rs` | Host-side deterministic gateway orchestrator for staged `/task` turns |
| `gateway/search_context.rs` | Bounded line-context excerpts for gateway search hits |
| `gateway/selection.rs` | Opt-in host intent translation into authorized gateway parameters |
| `gateway/telemetry.rs` | Activation telemetry for gateway orchestration |

### Native local worker

| Path | Responsibility |
| --- | --- |
| `local_agent.rs` | Pure-Rust OpenAI-compatible local worker (`ringo local-worker`) |
| `workbench/` | Ringo's own tool for models, `do` ([reference](../docs/reference/NATIVE-TOOLS.md)): `script.rs` the language, `tree.rs` files and search, `code.rs` symbols, `edit.rs` changes, `exec.rs` commands, `state.rs` what a conversation was shown, `view.rs` the answers, `mcp.rs`, `cli.rs` and `local.rs` its three callers |

### Rust/Python parity runtime (`rt/`)

Ported from matching Python modules in [`src/`](../src/README.md) and checked byte-for-byte by `cli/tests/gate_*.rs`.

| Path | Responsibility |
| --- | --- |
| `rt/mod.rs` | Module root and cross-platform error type |
| `rt/backends.rs` | Backend execution and strict reply parsing (`src/backends.py`) |
| `rt/context.rs` | Git change and dependency context builder (`src/context.py`) |
| `rt/findings.rs` | File-located review findings (`src/findings.py`) |
| `rt/harness.rs` | Bounded single-turn pipeline harness (`src/harness.py`) |
| `rt/pipelines.rs` | Pipeline plan loading and assembly (`src/pipelines.py`) |
| `rt/py.rs` | Python-compatible string, path and formatting helpers |
| `rt/pyjson.rs` | Python-compatible JSON scanner and serializer |
| `rt/taskreport.rs` | Read-only whole-task report (`src/taskreport.py`) |
| `rt/terminal.rs` | Terminal capability and output helpers |
| `rt/wait.rs` | Deterministic state-file waiter (`ringo.py wait`) |
| `rt/workflow.rs` | Bounded artifact revision workflow (`src/workflow.py`) |

### Operations, safety and updates

| Path | Responsibility |
| --- | --- |
| `connect.rs` | Harness-level access control for external integrations (`ringo connect`) |
| `doctor.rs` | Subscription, environment and compliance checks (`ringo doctor`) |
| `guardrails.rs` | Host-enforced integrity gate (`ringo.guardrails.json`) |
| `setup.rs` | First-run agent discovery and sign-in setup |
| `trace.rs` | Structured thread lineage and subagent coverage |
| `updates.rs` | Self-update verification, staging and agent update checks |
| `usage_ledger.rs` | Usage ledger storage and query helpers |
| `workflows.rs` | Discovery and execution of existing user/project workflows |

### Optional `turnrun` feature binaries

Disabled by default so `cargo install` builds only `ringo`; enabled in CI with `--all-features` (see [turn runner](../docs/evaluation/TURN-RUNNER.md)).

| Path | Responsibility |
| --- | --- |
| `bin/turnrun.rs` | Isolated shell-turn measurement binary |
| `bin/scenariorun.rs` | Scripted `Session` scenario runner |
| `bin/recordrun.rs` | Handoff records at every turn of a recorded conversation, for `scripts/record_replay.py` |

## Tests and live examples

- `tests/` holds offline integration, parity (`gate_*.rs`), MO-3 (`mo3_*.rs`), regression and shell-lifecycle tests.
- `examples/` (`ask.rs`, `live.rs`, `model.rs`, `own.rs`, `readonly.rs`) are manual live checks against real agent CLIs and spend agent turns; CI compiles them without running them.

## Common commands

Run from the repository root (see [Contributing](../CONTRIBUTING.md) for `RINGO_PYTHON` notes):

```sh
cargo fmt --manifest-path cli/Cargo.toml --all --check
cargo clippy --manifest-path cli/Cargo.toml --locked --all-targets --all-features -- -D warnings
cargo test --manifest-path cli/Cargo.toml --locked --all-features --no-fail-fast
```
