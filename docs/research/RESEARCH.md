# Ringo research and experiments

[Project home](../../README.md) · [Documentation](../README.md) · [Roadmap](../../ROADMAP.md)

Ringo explores whether a better workflow makes the same models more useful with
less wasted work. It changes how models are used while keeping their weights
fixed. Experiments test those changes and record both the gains and the failures.

## Experiments

| Study | What happened | What changed |
|---|---|---|
| [HumanEval+, 154 paired tasks](EXPERIMENTS.md#7-humaneval-the-review-earns-its-place-on-code-2026-10-28) | Ringo passed 147 tasks and standalone Codex passed 148. Average tokens per task were 3,500 and 50,325, respectively. | Pass counts were close on this benchmark. The token difference needs testing on broader tasks. |
| [Four refinements on MBPP+](EXPERIMENTS.md#8-mbpp-four-refinements-from-humaneval-failures-rejected-2026-10-29) | The refinements passed 126 of 150 tasks. The prior configuration passed 132. | All four refinements were removed. |
| [Multiple Design Council judges](EXPERIMENTS.md#1-the-design-council-2026-10-27) | Judging used about seven times as many tokens as checks alone, with no reported quality gain in that study. | Council judging became opt-in. |

These project-run studies describe specific tasks and configurations. Token
counts include cached input, so use the per-study credits for the reported spend.
See the [experiment log](EXPERIMENTS.md) for methods, limitations and discarded ideas,
and the [improvement log](../evaluation/IMPROVEMENT-LOG.md) for changes tied to published evidence.

## Where the project stands

| Area | Today | Next evidence needed |
|---|---|---|
| [Terminal workspace](../guides/USER-GUIDE.md) | Agent handoffs, permissions, undo, usage, images and session recovery | Everyday use and feedback across platforms |
| [Pipelines](../reference/CLI.md) | Review, design, checked file work and source-verified research | More varied coding, design and research tasks, including a study of research quality |
| [Native runtime](../architecture/NATIVE-RUNTIME.md) | Rust shell and native review, design and work. Python remains the reference runtime and runs pipelines on Windows. | Wider provider and platform coverage |
| [RRSI](../README.md#evaluation-and-improvement) | Offline measurement, constrained campaign controller and a gated live adapter | Fresh sealed scenarios, authorized controls, search and confirmation |
| [IDE](https://github.com/SkylerLK510/Ringo-IDE) | Planned as a separate client | Implementation and evaluation |

Regularized Recursive Self-Improvement (RRSI) is experimental. Live improvement
has yet to be demonstrated. The implementation restricts policy changes, separates
development from validation and holdout, accounts for inference and requires human
adoption. Offline replay tests measurement, and transport proofs verify the live
adapter path. A live campaign needs its own evidence of improvement. See the
[campaign guide](../evaluation/RRSI-CAMPAIGN.md) for how candidates advance.

The improvement work adapts ideas from *Regularized Recursive Self-Improvement
of Agent Harnesses* by Peng Xia and coauthors and from *Meta-Harness*.
[RRSI paper](https://arxiv.org/abs/2609.24972) ·
[RRSI project](https://regularized-rsi.com/) ·
[Meta-Harness paper](https://arxiv.org/abs/2603.28052)

## Research documents

The individual documents record their sources and benchmark versions.

| Document | Scope | Status |
|---|---|---|
| [HarBenchmark](../evaluation/HARBENCHMARK.md) | Twelve public development cases, reproducible scorer contract and sourced comparison tables | Standalone scorer and fixture tests included; no model HarBenchmark score |
| [Benchmark gaps](../evaluation/BENCHMARK-GAPS.md) | What coding, review, research, artifact and security benchmarks leave untested | Research and proposed harder cases |
| [Security and CI bot](SECURITY-CI-BOT-RESEARCH.md) | Separate future bot, threat/detection coverage and latency acceptance questions | Proposal; no scanner or IDE integration installed |
| [Release architecture](../reference/RELEASES.md) | Versioned bundles, explicit activation/rollback, pinned runs and a separate latency gate | Implementation and tests published; explicitly active in the owner's local installation |
| [Local latency results](LATENCY-RESULTS.md) | 900 paired measurements across nine workloads using simulated backends | Local observations; eight workloads remain uncertain under provisional budgets |
| [Verifier optimization results](VERIFIER-OPTIMIZATION.md) | Implemented local traversal change, reviewed source patch, 2,000 component pairs and 900 CLI pairs | Verifier component improved; whole-command tails remain uncertain; explicitly adopted locally on 2026-10-25 |
| [Overfitting guardrails](../evaluation/OVERFITTING-GUARDRAILS.md) | Primary-source research, evaluation audit, evidence binding and adversarial regressions | Strengthened RRSI release claims; remaining generalization and isolation limits explicit |
| [Optimization regression cases](../evaluation/OPTIMIZE-CASES.md) | Release rejection before inference, fresh-invocation rechecks and complete timing schedules | Implementation and offline regression tests included |
| [Picking what a fresh agent is told](SELECTED-RECORD.md) | Choosing a handoff record's contents by likely reuse, with no model call; sources, offline replay and what was dropped | Built, off by default; measured offline on private sessions, no live comparison |
| [Token usage research](TOKEN-USAGE-RESEARCH.md) | Where Ringo spends tokens, what it already measures and saves, and ranked opportunities | First-pass read-only review; no new measurements |
| [Prompt caching and parallel calls](PROMPT-CACHING-PARALLEL.md) | How Ringo uses prompt caching today, and designs for letting parallel calls share a warm cache | Design research; no measured savings claimed |
| [Latency optimization options](LATENCY-OPTIMIZATION.md) | Component profiling, possible optimizations and validation plan | Measured component costs; proposed improvements are not claimed speedups |
| [Research requirements](RESEARCH-REQUIREMENTS.md) | Evidence, reproducibility and ML/finance validation goals | Requirements and future-work scope |
| [Harness guide](../reference/HARNESS.md) | Runtime/evaluation architecture, provenance and guardrails | Implementation and tests included |
| [ReviewBench adapter](../../adapters/reviewbench/README.md) | Container/contract integration and scoring procedure | Adapter source and offline tests included; no official result claimed |
| [Council workflow](../reference/COUNCIL-WORKFLOW.md) | Executable checks and separate Design Council assessment | Implementation and tests included |
| [Engineering objectives](../evaluation/ENGINEERING-OBJECTIVES.md) | Coding ability, design judgment, architectural insight and quality-conditioned token efficiency | Requirements and proposed pilot; no campaign or measured gain |
| [Research role](../reference/RESEARCH-ROLE.md) | `ringo.py research`: one search call, a deterministic quote verifier with a guarded fetcher, one tool-free write call | Implementation and offline tests; unmeasured, no quality or token claim |
| [Audit-Gated Continual Learning](AGCL.md) | Learning when to stop spending tokens, with labels collected at no added token cost and changes only through releases | The first HumanEval+ stopping candidate was removed after its one-sided 95% upper harm bound reached 2.9%, above the 2% limit |
| [CLI usability and readability](RESEARCH-CLI-USABILITY.md) | Command hierarchy, standard streams, error messages, terminal layout and safe non-interactive defaults | Design research |
| [Multi-orchestrator architecture](multi-orchestrator/README.md) | Versioned MO-2/MO-3 design notes and implementation specs for multi-agent orchestration | Proposal; no implementation or live measurement claimed |

## Publication boundary

The repository includes the runtime release/verifier implementation, latency
assessment and experiment tools, matching regression tests, workflow integration
and ReviewBench adapter sources. The research summaries remain separate from
those executable checks. The owner explicitly adopted the measured release
locally; a clone does not deploy a release or adopt an RRSI candidate. Existing
sealed-test requirements and human adoption remain in force.

Raw traces, credentials, private case material, sealed answer keys, native-login
artifacts and experiment stores stay outside the repository. Local experiment
summaries cannot be presented as official leaderboard results. Uncertain latency
acceptance remains a human decision.
