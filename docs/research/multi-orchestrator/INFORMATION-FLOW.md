# What should one coding agent tell another?

[Research index](README.md) · Working proposal · 22 December 2026

**Decision for discussion.** Start a standalone experiment on how shared memory
affects independent verification. Keep Ringo as one possible client. Defer a
general agent OS, dedicated hardware and learned scheduling until an experiment
shows that controlling information flow improves a real decision.

**Research question.** Can an agent that sees a proposed patch identify unusually
useful test inputs for a second agent without teaching it to expect the patch's
mistakes? How much of the first agent's conclusion survives even when the only
message is a valid input?

This is a hypothesis and study design. We have no results for the proposed
protocol. A negative result would be useful, particularly if cheaper independent
testing works equally well.

## A concrete failure

A refund policy allows a refund **through** day 30. A patch checks `age < 30`.
A test writer who sees the change might faithfully encode the same error.
A reviewer who sees only the policy might spend its budget on days 1 and 90.

1. A scout reads the patch and picks day 30 as a useful input.
2. The runtime passes only a canonical input record, such as `{"age_days":30}`.
   No comments, variable names chosen by the scout, output, trace or rationale cross.
3. A separate session sees the public contract and input. It records the expected
   result and the supporting clause, or abstains if the contract is ambiguous.
4. A runner freezes that prediction before executing the candidate. It returns
   the discrepancy to the author. A separate evaluator checks whether the
   expectation was justified. A failing generated assertion alone proves little.

This separates **where to look** from **what should happen**. The difficult
part is that choosing day 30 already communicates something. The proposed
measurement asks whether that hint improves case selection while distorting
the expected answer. Calling the second agent independent would assume away
the question.

## Prior art and limits on a novelty claim

This was a targeted search of public papers, preprints and project documentation.
We compared stated mechanisms and evaluation designs. We did not reproduce
the papers, audit product internals or conduct a patent search. Repository
descriptions are evidence of overlapping designs, not performance. Several
recent results are preprints. Links point to the authors' work unless marked.

| Existing work | What it rules out as a strong standalone claim |
| --- | --- |
| [AIOS](https://arxiv.org/abs/2403.16971), [Letta shared memory](https://docs.letta.com/v1-sdk/memory/shared-memory) | Agent scheduling, an OS abstraction and memory shared across sessions already have precedents. Letta's linked guide describes a legacy API. |
| [Agent Commons](https://github.com/t54-labs/agent-commons), [cross-agent-teams](https://github.com/jtianling/cross-agent-teams-mcp), [Agent Cache Orchestrator](https://github.com/LopeKinz/agent-cache-orchestrator) | Self-hosted coordination, multiple provider clients, shared state and handoffs are already product features. A box could still simplify installation. |
| [AgentPrune](https://arxiv.org/abs/2410.02506), [Gated-Memory Routing](https://arxiv.org/abs/2609.00237) | Reducing messages, selecting retained context, choosing roles and deciding when to stop have been studied together or separately. |
| [AECP](https://arxiv.org/abs/2610.06481), [PlanFence](https://arxiv.org/abs/2609.03340) | A harness can already deliver structured findings on access, check agreements and revalidate plans against changed dependencies. Fresh evidence can still bias a judgment. |
| [CooperBench](https://arxiv.org/abs/2601.13295), [ParallACT](https://arxiv.org/abs/2611.00314) | Shared-repository coordination failures and variations in visibility already have benchmarks. Joint feature completion differs from identifying an incorrect expected result. |
| [Upstream message overrides](https://arxiv.org/abs/2609.36855), [C3](https://arxiv.org/abs/2603.06859) | Holding evidence fixed while varying a peer conclusion and replaying alternative messages are established methods. Hosted sessions may have hidden state that prevents exact replay. |
| [Epistemic Sybil Resistance](https://arxiv.org/abs/2609.01873), [Choosing the Second Check](https://arxiv.org/abs/2612.13974) | Shared evidence ancestry and trace-based verifier selection have prior art. The latter presents a simulation and protocol, leaving room for live evaluation. |
| [Linear sequential unmasking](https://www.nist.gov/glossary-term/47051), [Claude Codex Duo](https://github.com/hishamkaram/claude-codex-duo), [BlindReview MCP](https://github.com/Magnifico4625/blindreview-mcp) | Controlling disclosure order and blind-first review predate this proposal. BlindReview's maintainers report no isolated benefit from blindness in their early comparison. |
| [Adversarial Review](https://arxiv.org/abs/2608.18167), [Groundability](https://arxiv.org/abs/2610.01023) | Structured disagreement and execution evidence are strong controls. A reviewer can catch more problems by rejecting more valid patches too. |
| [TOGA](https://arxiv.org/abs/2109.09262), [SWT-Bench](https://arxiv.org/abs/2406.12952) | Separating test setup from expected assertions and using issue-derived tests to filter fixes are established practices. |
| [Coding before testing](https://arxiv.org/abs/2607.05139), [Misguidance effect](https://arxiv.org/abs/2607.22883) | Generated tests can inherit implementation errors. Specification-based testing belongs in the comparison. |
| [Structured Comp-UT, sections 2.1–2.2](https://arxiv.org/pdf/2612.20535), [Independent Oracle Receipt, secondary abstract](https://scholarbro.com/p/432179-the-independent-oracle-receipt-an-evidence-dependence-audit-for-ai-ge) | Blind synthesis by role and auditing evidence dependence are close precedents. Comp-UT uses a reference fix for offline screening. Our runtime must operate before such a fix exists. |

### The narrow gap worth attacking

We did not find a direct evaluation combining all three conditions below.
Finding one would change the contribution from a new protocol to replication
or extension. The terms used in automated program repair and test generation
differ from those used in agent research, so a missed match is plausible.

- A patch-aware sender selects a bounded input from a common domain while a
  patch-blind receiver commits to the expected behavior for that input.
- A paired experiment measures both the benefit of those selections and the
  residual influence of selection itself, including with no free text.
- At fixed cost, the runtime can substitute a neutral input or decline to judge
  when the sender's selection is likely to bias the receiver. This last step
  depends on finding a measurable effect in the first two.

A benchmark showing **when the best channel is no channel** would be a useful
first contribution. An adaptive policy is a subsequent claim requiring its
own held-out comparison.

## How to test it

### 1. Separate useful targeting from biased expectations

Start with a feasibility pilot of 24 public, deterministic issues across at
least four repositories. These are proposed counts, not a power calculation.
Choose tasks with a callable interface, written requirements and tractable
inputs. Include boundary, state transition and regression cases. Record excluded
tasks and why. Use a correct candidate and a plausible faulty candidate per issue.
Include naturally occurring failed repairs where available. Report synthetic
faults separately. Keep both the reference behavior and hidden checks outside
every agent's environment.

For every arm, the public contract includes the same frozen base API.
For the residual-influence assay, preselect issues with two faulty variants
that give distinct, opposing wrong answers on a common focal case. Record
the two predictions before running scouts. Keep the second variant out of
the primary comparison. Report the eligible count and exclusion reasons.
If no issue qualifies, leave residual influence unmeasured.

Build a finite pool of valid cases per issue before exposing any candidate.
Use an independent curator and deterministic boundary generation. Record where
the pool misses a known defect. Give the scout a fixed number of choices from
the pool. A reliable runner maps IDs to normalized values. The receiver never
sees the IDs, filenames, ordering, timing or selection rationale.

| Arm | Input selection | What the expectation writer sees |
| --- | --- | --- |
| Neutral | Deterministic boundary sampler | Contract and inputs |
| Blind | Scout with contract and base API | Contract and inputs |
| Shared | Scout with patch | Contract, inputs, patch and scout explanation |
| Restricted | Same choices as Shared | Contract and inputs |
| Diff only | Same choices as Shared | Contract, inputs and patch |
| Private revision | One agent with a second pass | Contract, inputs and its own first answer |

Run the private revision control on the same inputs as Restricted. Also run a
single-agent end-to-end baseline that allocates the whole budget freely.
Give all arms the same total ceilings on tokens, tool time and elapsed time.
Charge selection, retries, validation and infrastructure calls. Record actual
usage and missing counts. A shared experimental artifact still counts at its
full cost in each arm. Compare quality at matched spend as well as under caps.

**Targeting.** Use hidden adjudication to measure how often the chosen cases
would expose a fault with a perfect expectation. Compare Restricted against
Blind and Neutral. This isolates input quality from assertion quality.

**Direct influence.** Freeze each selected input and vary disclosure in fresh
sessions across Restricted, Diff only and Shared. Measure correct-to-wrong and
wrong-to-correct changes separately. Randomize the order and repeat to estimate
ordinary variation. Compare truthful and plausible incorrect explanations on
the same patch in a separate controlled stress test.

**Residual influence.** A single identical input with identical receiver
context cannot reveal which scout selected it. Comparing different inputs
would confound difficulty with bias. Instead, keep a focal case fixed and
randomly present it alone, alongside neutral cases, or alongside cases chosen
by scouts seeing alternate patches with opposing errors. Match batch size
between the latter two, shuffle order and use the same contract. Score only
the focal expectation. A shift toward the particular error seen by the scout
is evidence of transmission through the surrounding choices. A generic loss
could just be distraction. Include random equal-size batches to check this.
If there is no shift, prefer the simpler channel. This assay covers batch
context, not every way that input choice could disclose information.

### Two checks before spending a live turn

**Make Neutral reproducible.** For an integer interval with inclusive bounds
`lo` and `hi`, propose `lo`, `hi`, `lo + 1`, `hi - 1`, zero and the floor
midpoint, in that order. Discard invalid values and duplicates. For multiple
fields, vary one at a time from a contract-valid default, cycling fields in
schema order. Intersect with the frozen pool and fill remaining slots from
the unused pool in a seeded permutation fixed before seeing the patch. Give
every arm the same number of distinct cases. If the pool is too small,
flag the issue before assignment. Report how often the fallback supplied
a case. A large fraction would make this mostly a random baseline.

For example, a range of 0 through 10 with four slots and a complete pool
yields 0, 10, 1 and 9. A candidate that fails only at 5 escapes this sampler.
Keep that fixture alongside one that fails at 10 to check that the targeting
metric distinguishes a missed opportunity from a wrong prediction.

**Test the channel with a fixed selection.** Replay the same case IDs twice
with distinct synthetic markers in the private rationale and patch metadata.
Capture the outgoing request and enumerate readable artifacts in a fake
client before prediction. Compare the views under the public schedule in
the [workflow proposal](LANGUAGE-AND-VERIFICATION.md). Fail the fixture if
either marker appears or the views differ. As a positive control, deliberately
attach the rationale in a disposable fixture and require detection. Repeat
after a retry and after session reuse. A clean capture only covers the
observed host paths. It cannot establish provider-side isolation.

### 2. Decide whether to expand

- **Primary outcome** is the fraction of faulty candidates caught by at least
  one independently validated counterexample. Also report the fraction of
  valid patches incorrectly challenged, unresolved cases, invalid tests,
  coverage, wall time and tokens per validated finding. Count abstentions
  as misses on faulty patches and report them separately on valid patches.
- **Ground truth** comes from withheld executable checks plus adjudication of
  ambiguous cases by reviewers blinded to arm. An accepted reference patch is
  fallible. Log disputes separately and repeat the analysis with disputed
  labels reversed. Never let the candidate's own output define correctness.
- **Controls** include same-model pairs, both directions of a cross-provider
  pair, clean sessions, randomized run order and pinned harness versions.
  A different vendor does not guarantee independent errors. If session
  isolation cannot be established, mark the arm uncontrolled.
- **Inference** uses paired differences by issue, retaining all candidates and
  repeats together. Inspect per-repository effects. Use pilot discordance to
  size a separate confirmatory set with unseen repositories. Freeze the
  strongest baseline, thresholds and analysis before that run. Report paired
  confidence intervals and sensitivity to leaving each repository out.
- **Proposed decision rule** for that later run requires a positive lower
  95% confidence bound for catch-rate improvement over the selected baseline,
  an upper bound below two percentage points of additional false challenges,
  and no higher mean token spend. Choose the harm margin with maintainers
  before collecting confirmatory data. A small pilot cannot clear this bar.
  Inconclusive results do not justify rolling out a policy.

If ordinary test-first generation wins, publish the comparison and stop.
If targeting helps but exposure does no harm, keep the scout and drop the
disclosure machinery. If only batching causes harm, isolate cases and measure
the additional cost. If a fixed rule wins, retain it until an adaptive policy
beats it on unseen repositories. Test longer chains separately, motivated by
[BOBA-Bench](https://arxiv.org/abs/2611.02207). A one-step win cannot establish
durable project memory benefits.

## Standalone project boundary

The smallest independent project is a local experiment runner with a case
schema, isolated sessions, a disclosure policy and an evaluator. It should
work with recorded fixtures before requiring any provider connection. Ringo
can supply an adapter for bounded calls and accounting. Its [MO-3 proposal](MO3-IMPLEMENTATION-SPEC-V2.md)
already addresses shared coordination. Leave its scheduling and worktree
rules unchanged during the experiment.

Store a local record of the contract version, repository revision, candidate,
permitted inputs, actual visible artifacts, frozen prediction, execution
outcome and cost. Changing the contract invalidates dependent expectations.
Changing the candidate requires rerunning the checks. A previous explanation
must never enter the next blind session through retrieval, shell history,
shared files or an inherited conversation. Use separate read-only snapshots
and tool allowlists. A prompt asking a model to ignore a visible diff is an
inadequate control. Record unknown provider-side state as a limitation.

Keep credentials in each provider's supported client. Verify permitted uses
before live trials. Local coordination does not keep remote inference local.
This proposal does not authorize paid calls or publishing traces. A dedicated
device becomes interesting if users need persistent sessions across machines.
That is a separate deployment study.

## Open contributions

Add a row or a focused follow-up note. Link the source and identify the exact
section or runnable example that changes the decision. Negative findings,
failed replications and cheaper explanations are especially useful.

| Open question | Useful contribution |
| --- | --- |
| Has this exact channel been tested? | Search assertion synthesis, differential testing and patch overfitting for a patch-aware input generator paired with a blind expectation writer. Check the full Independent Oracle Receipt paper. |
| Can we beat the design without a second model? | Specify a deterministic boundary sampler or property-based baseline with the same input budget. |
| Is the proposed isolation real? | Design a harmless synthetic marker test for unintended context carryover across clients. |
| Which issues qualify? | Propose public task selection criteria and a reproducible pool generator. Keep hidden answers out of contributions. |
| What would make this worth deploying? | Justify an acceptable false-challenge rate and cost ceiling from a concrete workflow. |
| Does this extend beyond testing? | Give a second task with a separately measurable choice of evidence and judgment, plus a falsifier. |

Suggested entry format — **source and date**, **mechanism**, **closest overlap**,
**remaining difference**, **what would change our decision**. Distinguish
published findings, author reports, reproduction results and hypotheses.
