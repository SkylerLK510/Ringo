# `src/` (Python reference runtime and tooling)

[Project home](../README.md) · [Documentation](../docs/README.md) · [Contributing](../CONTRIBUTING.md) · [Rust crate](../cli/README.md)

Zero-dependency Python 3.11+ modules invoked by [`ringo.py`](../ringo.py), tests, and evaluation
workflows. `ringo.py` adds `src/` and `scripts/` to `sys.path`, and `.github/workflows/release.yml`
packages `src/` verbatim, so module paths here are part of the release compatibility contract.

## Module map

### Core runtime and pipelines

| Path | Responsibility |
| --- | --- |
| `harness.py` | Runs pipelines of isolated single-turn model calls |
| `pipelines.py` | Loads pipeline plans and assembles replies |
| `backends.py` | Backend commands, isolated subprocess execution and strict reply parsing |
| `context.py` | Collects git diffs and dependent unchanged code for review |
| `workflow.py` | Bounded artifact revision with fixed checks, review and opt-in council |
| `research.py` | Source gathering, quote/code verification and cited report generation |
| `spec_runner.py` | Runs generated spec-test modules against a candidate folder |
| `findings.py` | Extracts file-located review findings for scorers |
| `releases.py` | Local, human-approved release staging, activation and rollback |
| `routing.py` | Receipt-based routing and per-repo agent statistics |
| `siwc.py` | Sign in with ChatGPT (SIWC) OAuth PKCE login and Responses API backend |

### Verification, reporting and accounting

| Path | Responsibility |
| --- | --- |
| `check.py` | `ringo check`: executes project checks and cross-vendor review, returns one receipt |
| `check_demo/replay.py` | Bundled offline demo reviewer used by `ringo check --demo` |
| `check_demo/reply.md` | Example review reply printed by `check_demo/replay.py` |
| `report.py` | Turns a `ringo check` receipt into a redacted draft bug report |
| `taskreport.py` | Read-only whole-task measurement report (`schema_version 1`) |
| `ledger.py` | Offline usage ledger aggregation |
| `latency.py` | Offline paired latency assessment |
| `continuity.py` | Offline contract check for context-continuity tests |

### Benchmarks and improvement tooling

| Path | Responsibility |
| --- | --- |
| `evaluate.py` | Evaluation runner for comparing pipeline plans and checker arms |
| `improve.py` | Bounded improvement loop for the review pipeline |
| `improvement_log.py` | Recomputes `docs/evaluation/IMPROVEMENT-LOG.md` from committed evidence |
| `donebench.py` | Benchmark for whether `ringo check` catches incomplete work |
| `handoffbench.py` | Single-turn benchmark for handoff records and turn-policy instructions |
| `shadow_labels.py` | Retrospective stopping labels for completed `work` runs |

### Isolated turn-runner and broker

Supporting modules for offline measurement and certified isolated execution (see [turn runner](../docs/evaluation/TURN-RUNNER.md), [native broker](../docs/evaluation/NATIVE-RRSI-BROKER.md) and [Codex broker](../docs/evaluation/CODEX-RRSI-BROKER.md)).

| Path | Responsibility |
| --- | --- |
| `turnrun.py` | Offline turn-run driver with hash-chained ledger and outcome classes |
| `turnrun_broker.py` | Controller-side MCP worker transport |
| `turnrun_campaign.py` | Gated recursive turn-policy experiment runner |
| `turnrun_certify.py` | Verifies private historical checks in a network-disabled grading image |
| `turnrun_codex.py` | Contained Codex subscription profile for exploratory controls |
| `turnrun_codex_bridge.py` | Container-side Codex app-server bridge |
| `turnrun_codex_image.py` | Builds the pinned Codex worker-only image without inference |
| `turnrun_isolation.py` | Disposable network-disabled task and checker containers |
| `turnrun_live.py` | Trusted `Session`/native campaign adapter |
| `turnrun_native.py` | Native subscription process boundary for standalone execution |
| `turnrun_native_bridge.py` | Container-side native provider bridge |
| `turnrun_native_image.py` | Builds the pinned native broker image without inference |

## Verification

Run from the repository root:

```sh
python3 -m unittest discover -s tests -t . -q
ruff check .
```
