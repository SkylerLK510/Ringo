# Can a workflow compiler protect an independent review?

[Research index](README.md) · [Companion experiment on information flow](INFORMATION-FLOW.md) · 22 December 2026

**Recommendation for current Ringo.** Keep the Rust executor. Try a small,
typed plan checker at the boundary between assignment preparation and dispatch.
Its first job would be to reject a request for a blind review when the proposed
session has already seen the answer. This capability is useful even if Ringo
never becomes a persistent agent environment.

**Recommendation for a separate project.** Study whether a workflow optimizer
can reuse expensive context while preserving a declared limit on what the next
agent can observe. Compare a Rust implementation with an independent OCaml
model. Put OxCaml behind a profiling decision and Rattle in a separate proof
experiment. Shipping four language runtimes would make attribution harder.

This note reports source inspection, prior art and existing test coverage.
The compiler, proofs and cross-language benchmarks below are proposals.
There is no measured speedup or claim of priority.

## Why this matters in the existing harness

Consider two requests using the same provider account. In the first, an agent
inspects a patch and explains why it believes the patch is correct. In the
second, it should derive expected behavior from the requirement alone.
Trimming the second prompt cannot erase the first conversation. A scheduler
that optimizes for a warm session can silently change the experiment.

The following boundaries are visible in Ringo at commit `8739d64`.

| Code | Existing behavior | Consequence for a compiler |
| --- | --- | --- |
| [Assignment store](../../../cli/src/task_assignment.rs), `AssignmentRecord.grant` and `append_warm_tail` | Grants include evidence from the acknowledged base chain. A warm update preserves the previous prefix. | Check inherited access and prior exposure before reusing a thread. The grant list alone cannot reconstruct every prior observation. |
| [State ledger](../../../cli/src/state_ledger.rs), constraints and epoch briefs | Checks consistency of a rendered brief with recorded constraints and tracks file freshness. | A consistent brief can still contain a conclusion the reviewer should never see. Filter before rendering and check the resulting view against the role. |
| [Workflow runtime](../../../cli/src/rt/workflow.rs), spec loading and round loop | JSON behavior intentionally tracks Python, including validation, number handling and error behavior. | Preserve the wire format. Translate the validated subset to typed operations and compare decisions against existing fixtures. |
| [Check store](../../../cli/src/task_check.rs), `run` and `status` | A request reserves a launch. Conflicting reuse is rejected. A lost live handle can leave the result unknown. | An optimizer must preserve request identity and uncertainty across retries. Reissuing a command to resolve uncertainty can repeat a side effect. |

The first row describes intentional continuity. It becomes a problem only when
the caller asks for isolation. Establishing that distinction is more useful
than translating these modules line for line.

[Existing latency measurements](../LATENCY-RESULTS.md) cover an earlier local
prototype using simulated backends. They do not separate plan construction,
provider wait, filesystem work or review quality in today's shell. They cannot
establish that changing languages will accelerate a live turn.

## What prior work already covers

These are targeted readings of papers and project documentation. We did not
reproduce their experiments. Treat the arXiv papers as research reports.

| Precedent | Overlap and remaining question |
| --- | --- |
| [Compiling Agent Traces into Typed Workflows](https://arxiv.org/abs/2611.36322) | Compiles recurring work into a graph with distinct computation, choice and generation nodes. Typed execution alone is a weak novelty claim. Can a rewrite preserve an experimental isolation condition? |
| [Lean4Agent](https://arxiv.org/abs/2606.06523) | Formalizes workflow consistency and trajectory diagnosis under assumptions. A proof about a plan still needs a connection to the dispatched session. |
| [Policy Compiler](https://arxiv.org/abs/2602.16708) | Checks proposed actions against an event history. Compare its runtime approach with a preflight check plus a dispatch guard. |
| [CaMeLoT](https://arxiv.org/abs/2609.18674) | Checks finite plans with provenance and temporal properties before tool execution. Preflight verification itself is established. |
| [LLMbda](https://arxiv.org/abs/2602.20064) and [multi-CaMeL](https://arxiv.org/abs/2610.05640) | Model conversations and information flow, and preserve provenance across agent boundaries. A safe local step need not compose into a safe handoff. |
| [Formal Verification of Agentic Systems over Operational Data](https://arxiv.org/abs/2608.03609) | Establishes limits for general verification in its model and conditions for finite reduction. Make bounded assumptions explicit before extrapolating. |

**Candidate contribution.** Give a context-reuse optimizer a machine-checkable
obligation for each rewrite, then evaluate whether enforcing those obligations
preserves the quality of independent judgments on real coding tasks. A close
match would combine prior-session exposure, explicit permission to release a
selected input, recovery after interruption and a measurement of bias after
that release. We have not established that this combination is new. The most
valuable counterexample would be an existing system evaluating those conditions
together. Search information-flow control, incremental computation and workflow
translation validation as well as agent frameworks.

## A minimal design with a testable guarantee

Begin with a validated plan, never arbitrary natural language. Each step names
a role, input artifacts and revisions, allowed reads, output type, bounded
attempts and any durable request ID. The host supplies a snapshot of session
history, grants, pending actions and current owner permissions. Unknown facts
remain explicit. Use a finite vocabulary for the first implementation.

| Step | Reads | Produces | Restriction |
| --- | --- | --- | --- |
| Select | Contract, candidate diff, fixed case pool | Case IDs | Scout may inspect the patch |
| Project | IDs and immutable case pool | Canonical case values | Trusted deterministic mapping removes prose, IDs and ordering metadata |
| Predict | Contract, public API, case values | Frozen expectation or abstention | No candidate, author explanation or observed output before commitment |
| Execute | Candidate, cases, frozen expectation | Observation tied to revision | Requires a valid launch reservation |
| Compare | Expectation and observation | Discrepancy or agreement | The comparison alone cannot certify the specification |

For a proposed reviewer session, let **H** be artifacts already exposed, **G**
the artifacts reachable through grants and tools, **P** the new prompt and
attachments, and **A** the allowed view. A conservative first rule is
`H ∪ G ∪ P ⊆ A`, after expanding links and inherited access. Treat an
unbounded shell with the candidate mounted as access to that candidate.
A previously read artifact remains in H even after access is revoked.
Recompute the rule at dispatch against the current revision and authority.
If the host cannot establish a clean view, return **isolation unknown** or
start a fresh isolated session with a restricted snapshot. Never silently
downgrade a requested blind review.

Selection is an explicit exception to the general rule that derived artifacts
inherit their sources. Only the named projection may release case values.
Keep their ancestry for audit outside the receiver's view. With a pool of
eight cases, even a single chosen ID can encode up to three bits when all
eight inputs are distinct. Removing text leaves the choice itself observable.

**Proof target.** For two runs with identical allowed inputs, identical released
values, the same public schedule and the same authorized session history, varying
the hidden patch or rationale must leave the pre-commit reviewer request and
tool view identical. Compare actual serialized messages, tool results and
accessible snapshots. A differing case selection is outside this conditional
guarantee. The companion study measures its behavioral effect. Provider memory,
timing, model pretraining and latent beliefs are outside a host-only proof.
A claim of psychological independence would go beyond the evidence.

### Three rewrites worth checking

| Rewrite | Counterexample | Condition for acceptance |
| --- | --- | --- |
| Resume a cheaper warm thread | It previously read the proposed fix | Complete history and accessible artifacts satisfy the allowed view |
| Reuse a cached prediction | Same input, revised contract or a prediction derived from the answer | Match contract, API, case, policy and provenance. Disable reuse across independent experimental replicates |
| Retry after interruption | Process exited after an effect but before saving its result | Reconcile the original request. Leave unresolved effects unknown and require explicit recovery |

A useful simplification is to validate each proposed rewrite with a small
independent checker. The optimizer may be heuristic. The checker must account
for all observable inputs and preserve the ordering of commitment and execution.
On rejection, retain the original validated plan. If that plan also fails,
stop before dispatch. The [MO-3 design](MO3-IMPLEMENTATION-SPEC-V2.md) leaves
scheduling, spawning and gates with Rust, which fits this experiment.

## What each language would buy

### Rust as the baseline

Use enums for operation variants and distinct types for a proposed plan, an
admitted plan and a committed expectation. Keep constructors private. Consume
a launch permit when dispatching. Ownership helps prevent reuse within one
process. A restart can reconstruct state from disk, so the durable reservation
and concurrent launch tests remain necessary. A typed wrapper around JSON
cannot establish who actually sent an artifact.

Start with a pure decision function over a snapshot. Use [Kani](https://model-checking.github.io/kani/tutorial-loop-unwinding.html)
for bounded checks over generated states, including loop unwinding assertions.
Publish bounds and failed or incomplete properties. Consider [Verus](https://verus-lang.github.io/verus/guide/verus-guarantees.html)
for an inductive proof that accepted transitions preserve the invariant at
arbitrary trace lengths. Only opted-in code is verified. Enumerate external
assumptions about storage, adapters and clocks in either case. These tools
answer different questions from real process and crash tests.

### OCaml as an independent specification

[Generalized algebraic data types](https://ocaml.org/manual/5.4/gadts-tutorial.html)
let a constructor constrain both the input and output state of a step. An
illustrative interface, with the underlying types supplied by the host, is

```ocaml
type (_, _) step =
  | Predict : public_view -> (ready, committed) step
  | Run : reservation -> (committed, observed) step
  | Compare : (observed, reviewed) step
  | Then : ('a, 'b) step * ('b, 'c) step -> ('a, 'c) step
```

Here `Then (Compare, Run permit)` cannot type-check with distinct abstract
states. The host still has to construct a legitimate public view, ensure
prediction succeeded and enforce single-use reservations. Model abstention
and failure explicitly in the interpreter. An ordinary OCaml value can be
reused. Type indices alone do not establish durable uniqueness.

[Effect handlers](https://ocaml.org/manual/5.4/effects.html) let a simulator
interpret a request for execution as a fixture lookup. OCaml continuations
are one-shot, so exploring both sides of a branch requires explicit state or
replay. A plain interpreter over immutable plans may be simpler. Compare
how hard it is to add a new operation, identify missing cases and explain a
rejected plan. Keep this model out of the release binary. If it only duplicates
Rust with identical assumptions and finds no disagreements, retire it.

### OxCaml as a performance experiment

[Modes](https://oxcaml.org/documentation/modes/intro/) can constrain whether
values escape a region. [Stack allocation](https://oxcaml.org/documentation/stack-allocation/intro/)
can reduce heap traffic during speculative plan evaluation. A candidate use
is evaluating many short-lived alternatives against one immutable snapshot,
retaining only the selected plan. Long-lived evidence and persisted histories
still need durable storage. Locality cannot prevent writing a summary of a
local value to another channel.

Measure plain OCaml first, then the same source on OxCaml, then a version with
targeted annotations. Compare with optimized Rust on identical inputs. Separate
compiler effects from representation changes. [OxCaml's maintainers](https://oxcaml.org/)
describe its extensions as experimental. Require a reproducible toolchain on
each intended target before proposing it as a dependency. Drop this track if
planning is a negligible part of elapsed time. For example, if planning took
2% of a turn, eliminating it entirely could save at most 2% at fixed workload.

### Rattle as a separate proof experiment

[Anthropic's Rattle](https://github.com/anthropics/rattle) is a Rust-like
dependently typed language. Its contracts are interpreted at the compiler's
intermediate representation. The source-to-MIR translation is trusted.
Verified backends target a model of x86 and Linux, with explicit environmental
assumptions. The project reports known holes, warns against production use and
currently targets x86-64 Linux without glibc. That excludes native execution
of this path on the Apple Silicon development host.

Try one finite predicate over fixed-width visibility masks and a session
generation number. Prove that acceptance implies every requested bit is
allowed and the generation matches. Test empty, full, unknown and stale
states, including generation exhaustion. Compare the result with a Rust
checker across a small exhaustive domain. A missing artifact in the encoding
can defeat both. Have a separate test compare the encoded view to what the
adapter actually emits.

A proof of the Rattle executable does not transfer to a separately compiled
Rust implementation. Record the exact theorem, proof gaps, trusted components,
target and maintenance effort. If the objective is confidence in shipped Rust,
prioritize verifying that Rust directly.

## Evaluation plan and stopping rules

1. **Freeze the semantics.** Publish a versioned fixture schema before writing
   the alternate interpreter. Include an allowed warm continuation, a forbidden
   inherited grant, a revoked but previously seen artifact, a stale generation,
   a duplicate launch after a crash and an explicitly permitted projection.
   For each, record the expected verdict, reason and observable view.
2. **Test the checker.** Enumerate two sessions, four artifact labels and traces
   up to six steps as an initial bounded domain. Report the actual explored
   states, exclusions and bounds. Inject one faulty rewrite at a time.
   Require every seeded violation to be detected and every positive control
   admitted. Reject-all is a failed implementation. Minimize disagreements
   between interpreters into regression fixtures before performance work.
3. **Test the adapter.** Put distinct synthetic markers in excluded history,
   files and tool responses. Compare captured requests and permitted reads
   across paired runs that differ only in hidden values. Exercise concurrent
   revocation between planning and dispatch, restart and cancellation. Marker
   absence alone cannot establish isolation. Keep private traces out of Git.
4. **Compare costs.** Run release builds against fixed plans of 10, 100 and
   1,000 nodes. Randomize paired order, separate cold startup from steady
   state and collect median and p95 time, peak memory, allocation profiles,
   serialization time and total turn share. Report compiler flags, platform,
   revision, warmups and repetitions. Compare a library call with a library
   call and include process overhead separately for a standalone adapter.
5. **Test user value.** Compare always-fresh, unrestricted warm reuse in a
   synthetic control, and checked reuse. Measure rejected safe reuse,
   admitted forbidden access, actual token usage, latency, validated defect
   catches and false challenges. Never expose private data to create a control.
   Hold the provider, issue and released cases fixed. Use the companion
   pilot's paired analysis. A faster planner with fewer valid catches loses.

Keep the simpler implementation if it meets the same obligations at comparable
cost. If the host cannot audit prior exposure, the practical outcome may be a
fresh-session requirement for a small class of reviews. That would still be
a useful finding for today's harness.

### Evidence available today

On arm64 macOS, the following offline command passed 38 existing tests at
the code baseline above, with 495 filtered out. The breakdown was 21 assignment,
eight ledger, four task-check and five workflow tests.

```sh
cargo test --offline --locked --manifest-path cli/Cargo.toml --lib -- \
  task_assignment::tests state_ledger::tests task_check::tests rt::workflow::tests
```

These tests cover existing behavior, including evidence continuity and crash
recovery. No new isolation property has been proved. No alternate compiler,
verifier or live model was benchmarked.

## Contributions requested

- **Prior art.** Link the closest workflow rewrite or information-flow proof.
  Identify the observer, allowed release and assumptions about session reuse.
- **Counterexamples.** Add a minimal synthetic trace that defeats the proposed
  view check, or a safe reuse the rule rejects. Include the expected decision.
- **Language comparison.** Use the same fixtures and report the smallest
  change required to introduce a new state such as interrupted execution.
- **Proof review.** Identify which assumption must move from the adapter into
  the checked model before a claim about the running system would be credible.
