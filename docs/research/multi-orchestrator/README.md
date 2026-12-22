# Multi-orchestrator architecture research

[Project home](../../../README.md) · [Documentation](../../README.md) · [Research](../RESEARCH.md)

These notes record the December 2026 design history for a multi-agent, multi-orchestrator
architecture for Ringo. Later files supersede earlier ones; every version is kept so the
changes stay visible. The documents are proposals. Their presence is not a claim that the
workflow has shipped, and they do not authorize paid model calls or API credits.

Start with the [current acceptance criteria](MO3-IMPLEMENTATION-SPEC-V2.md). [PR #206](https://github.com/SkylerLK510/Ringo/pull/206) covers offline scaffolding. A passing fixture alone cannot establish live orchestration, model quality or savings.

[What should one coding agent tell another?](INFORMATION-FLOW.md) explores a separate research question about which evidence to share during verification. Contributions and counterexamples are welcome.

[Can a workflow compiler protect an independent review?](LANGUAGE-AND-VERIFICATION.md) compares Rust, OCaml, OxCaml and Rattle for the current harness and a standalone experiment.

Design history in reading order follows.

1. [MULTI-ORCHESTRATOR-ARCHITECTURE.md](MULTI-ORCHESTRATOR-ARCHITECTURE.md) — First design (MO-2): two-tier checked multi-orchestrator with a deterministic root control plane.
2. [MULTI-ORCHESTRATOR-ARCHITECTURE-V2.md](MULTI-ORCHESTRATOR-ARCHITECTURE-V2.md) — MO-3: task-scoped blackboard, setup-first worktrees, and interface-change broadcast.
3. [MULTI-ORCHESTRATOR-ARCHITECTURE-V3.md](MULTI-ORCHESTRATOR-ARCHITECTURE-V3.md) — MO-3 v3: prefix-cache stability, hollow-test scanning, budget tracking, and D-UCB routing.
4. [MULTI-ORCHESTRATOR-ARCHITECTURE-V4.md](MULTI-ORCHESTRATOR-ARCHITECTURE-V4.md) — MO-3 v4: latest refinements, including subscription-native accounting and concurrent-worktree failure modes.
5. [MO3-IMPLEMENTATION-SPEC.md](MO3-IMPLEMENTATION-SPEC.md) — First MO-3 implementation spec, with offline acceptance tests AT-1 through AT-8.
6. [MO3-IMPLEMENTATION-SPEC-V2.md](MO3-IMPLEMENTATION-SPEC-V2.md) — MO-3 proposal with offline acceptance scenarios AT-1 through AT-10.
