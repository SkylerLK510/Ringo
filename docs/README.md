# Documentation

[Project home](../README.md) · [Roadmap](../ROADMAP.md) · [Contributing](../CONTRIBUTING.md)

Start with a task you want to do. The references and research notes can wait until you need them.

| Folder | What belongs there |
| --- | --- |
| [`guides/`](guides/) | Task-oriented pages for people using Ringo |
| [`reference/`](reference/) | Exact behavior of commands, pipelines, file formats and accounting |
| [`architecture/`](architecture/) | How the runtime is built, why, and design plans for what comes next |
| [`evaluation/`](evaluation/) | Measurement tooling, benchmarks, guardrails and the generated improvement log |
| [`research/`](research/) | Study write-ups, experiment results, proposals and preregistrations |

## Guides

| Document | What you will find |
| --- | --- |
| [Getting started](guides/GETTING-STARTED.md) | Install the shell or Python CLI, sign in, and run an example |
| [User guide](guides/USER-GUIDE.md) | Everyday terminal use: agents, permissions, input, images, usage and undo |

## Reference

| Document | What you will find |
| --- | --- |
| [Shell reference](reference/SHELL.md) | Commands, configuration, platform behavior and session handling |
| [Shared tasks and evidence](reference/SHARED-TASK-TOOLS.md) | Task assignments, cross-agent handoffs, immutable evidence and the read-only gateway |
| [Pipeline reference](reference/CLI.md) | Review, design, work, research, backends, time limits and accounting |
| [Harness reference](reference/HARNESS.md) | Detailed command behavior, plans, evaluation and improvement specs |
| [Work specs and Council integration](reference/COUNCIL-WORKFLOW.md) | Declared files, checks, judging and trust boundaries |
| [Research pipeline](reference/RESEARCH-ROLE.md) | Source gathering, verification and report rules |
| [Token usage](reference/TOKEN-USAGE.md) | Which tokens are counted and how unknown usage is represented |
| [Releases](reference/RELEASES.md) | Bundles, activation, rollback and latency checks |
| [Local worker](reference/LOCAL-WORKER.md) | The standalone local inference worker, its deadlines, checks and routing policy |
| [Native tools](reference/NATIVE-TOOLS.md) | `ringo do`: the opt-in tool with which a model looks, changes and proves in one call |
| [Vendor access](reference/VENDOR-ACCESS.md) | How Ringo invokes each agent CLI, credential mechanisms and links to vendor terms |
| [Stream invariants](reference/STREAM-INVARIANTS.md) | The contract for what Ringo reads from Claude Code and Codex child processes |

## Architecture and design

| Document | What you will find |
| --- | --- |
| [Native runtime](architecture/NATIVE-RUNTIME.md) | Rust/Python parity, measurements and release gates |
| [Context compaction](architecture/CONTEXT-COMPACTION.md) | Context handling and its implementation limits |
| [Latency measurement](architecture/LATENCY.md) | Where a shell answer's time goes, and the offline timing methodology |
| [Terminal feedback](architecture/TERMINAL-PERFORMANCE.md) | Live status lines and throughput reporting |
| [Idle efficiency](architecture/IDLE-EFFICIENCY.md) | CLI idle invariants, the idle benchmark script, and power budgets for a future GUI |
| [Desktop app](architecture/DESKTOP-APP.md) | Design proposal for a native window, Mac first: the screens, threads that talk, connecting providers, the shared conversation core, speed goals and build order |
| [GUI modes architecture](architecture/GUI-MODES-ARCHITECTURE.md) | Normal vs. Experimental execution profiles, cost-savings audit, vendor-CLI waste mitigations, T3 Code & red-team guardrails, security, GPUI fork hygiene, and prioritized GUI user wins |
| [Coding app parity plan](architecture/CODING-APP-PARITY-PLAN.md) | What Ringo lacks next to other coding apps, checked against the code, and six numbered build briefs with their review checks |
| [Task engine plan](architecture/RINGO-TASK-ENGINE-PLAN.md) | Phased plan for persistent tasks, cross-agent handoff and evidence-backed completion |
| [Task checks handoff](architecture/OPENCODE-TASK-VERIFICATION-HANDOFF.md) | Implementation brief for durable checks and reviews within a task |
| [GUI fuzz fix handoff](architecture/GUI-FUZZ-FIX-HANDOFF.md) | Findings from the interactive-UI fuzz pass, with repros, ignored tests and acceptance checks |
| [Provider system prompts](architecture/PROVIDER-SYSTEM-PROMPTS.md) | Design proposal, tradeoffs, and evaluation gate for Ringo-owned per-provider shell prompts |

## Evaluation and improvement

RRSI means *Regularized Recursive Self-Improvement*. Here it is an experimental program
for improving harness policy while keeping provider model weights fixed. Live improvement
has yet to be demonstrated; offline checks and transport proofs answer narrower questions.

Read these in order:

1. [Engineering objectives](evaluation/ENGINEERING-OBJECTIVES.md): what a useful improvement should achieve.
2. [Turn runner](evaluation/TURN-RUNNER.md): offline shell-turn measurement and scenarios.
3. [Recursive campaigns](evaluation/RRSI-CAMPAIGN.md): policy scope, splits, controls and advancement gates.
4. [Native broker](evaluation/NATIVE-RRSI-BROKER.md): isolated provider execution and process certification.
5. [Live pilot](evaluation/LIVE-RRSI-PILOT.md): preparation, phase authorization and standalone execution.

These are references, not authorization to launch a campaign. Live runs require fresh
inputs and explicit numeric budgets; preparation and offline replay supply no live quality claim.

| Document | What you will find |
| --- | --- |
| [Codex subscription controls](evaluation/CODEX-RRSI-BROKER.md) | The Codex live profile and what a change to it requires |
| [Improvement log](evaluation/IMPROVEMENT-LOG.md) | Generated results backed by committed, pinned evidence in [`evaluation/improvements/`](evaluation/improvements/) |
| [HarBenchmark](evaluation/HARBENCHMARK.md) | Public development cases and an offline scorer |
| [Benchmark gaps](evaluation/BENCHMARK-GAPS.md) | Where present evaluation falls short |
| [Done bench](evaluation/DONE-BENCH.md) | Whether `ringo check` catches agent work called done that fails hidden tests, against bars set beforehand |
| [Handoff bench](evaluation/HANDOFF-BENCH.md) | One-turn trials of the handoff record and turn-policy instructions, with a spend cap |
| [Overfitting guardrails](evaluation/OVERFITTING-GUARDRAILS.md) | Held-out data rules and remaining limits |
| [Optimization regression cases](evaluation/OPTIMIZE-CASES.md) | Release integrity and timing regression coverage |

## Research

| Document | What you will find |
| --- | --- |
| [Research overview](research/RESEARCH.md) | Study highlights, project status and an index of research notes |
| [Experiments](research/EXPERIMENTS.md) | Study methods, outcomes, failed ideas and limitations |

The experiment summaries describe the configurations that were measured. They do not
establish that every current shell feature or backend has the same performance.

These documents explain proposals or narrower studies. Their presence is not a claim that
the full workflow has shipped:

- [Audit-Gated Continual Learning](research/AGCL.md) and the [preregistered MBPP study](research/prereg/2026-10-29-v3-refine-mbpp.md).
- [Picking what a fresh agent is told](research/SELECTED-RECORD.md), the research behind the picked handoff record.
- [Token usage research](research/TOKEN-USAGE-RESEARCH.md) and [prompt caching and parallel calls](research/PROMPT-CACHING-PARALLEL.md).
- [What a choice of tools costs](research/TOOL-CHOICE-COST.md), the research behind `do` beside an agent's own tools.
- [Research requirements](research/RESEARCH-REQUIREMENTS.md) and [research role](reference/RESEARCH-ROLE.md).
- [Latency optimization](research/LATENCY-OPTIMIZATION.md), [results](research/LATENCY-RESULTS.md) and [verifier optimization](research/VERIFIER-OPTIMIZATION.md).
- [Security and CI bot research](research/SECURITY-CI-BOT-RESEARCH.md).
- [CLI usability, readability and ergonomics](research/RESEARCH-CLI-USABILITY.md).
- [Multi-orchestrator architecture research](research/multi-orchestrator/README.md).

## Adding a document

Put a new page in the folder whose description fits it, name it in `UPPER-KEBAB-CASE.md`,
and add it to the matching table above. `tests/test_docs.py` fails on any relative link or
heading anchor that does not resolve, so run it after moving or renaming a page.

For a source-code map and development checks, use [Contributing](../CONTRIBUTING.md).
