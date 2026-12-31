# `scripts/` (Benchmarks, canaries and utilities)

[Project home](../README.md) · [Documentation](../docs/README.md) · [Contributing](../CONTRIBUTING.md)

Standalone utilities kept outside the main `cli/` and `src/` runtime packages.
`.github/workflows/release.yml` bundles `scripts/bench_latency.py` with prebuilt releases;
the remaining scripts are run from a repository checkout or CI workflow.

| Path | Purpose |
| --- | --- |
| `bench_compaction.py` | Scores three handoff strategies like Ringo's (Python models, not the Rust code) over three compactions of one synthetic session. No model calls |
| `bench_idle.py` | Measures idle CPU, RAM, wakeups, child-process footprint and optional macOS GPU utilization ([notes](../docs/architecture/IDLE-EFFICIENCY.md)) |
| `bench_latency.py` | Paired local CLI latency experiments using simulated backends ([notes](../docs/architecture/LATENCY.md)) |
| `bench_native_tools.py` | Replays real commits through Ringo's `do`, Claude Code's tools (emulated) and the older worker tools, and counts what each costs. No model calls ([notes](../docs/reference/NATIVE-TOOLS.md#measuring-it)) |
| `evalplus_study.py` | AGCL evaluation harness for HumanEval+ and MBPP+ ([preregistration](../docs/research/prereg/2026-10-29-v3-refine-mbpp.md)) |
| `harbenchmark.py` | HarBenchmark v0.1 public development cases and offline scorer ([reference](../docs/evaluation/HARBENCHMARK.md)) |
| `install_local.sh` | Builds and installs a local `@release`-mode binary with managed runtime bundle and auto-update support |
| `record_replay.py` | Replays recorded sessions through the handoff record and counts what a fresh agent would be missing. No model calls ([notes](../docs/research/SELECTED-RECORD.md#how-it-was-measured)) |
| `run_python_tests.py` | Parallel stdlib-only Python `unittest` runner with per-worker `RINGO_RELEASE_HOME` isolation and CI timing summaries |
| `run_tests.py` | Unified offline test runner (`quick`, `unit`, `regression`, `fuzz`, `ci`), using `cargo-nextest` when installed |
| `vendor_canary.py` | Uncredentialed vendor CLI release canary run daily by `.github/workflows/vendor-canary.yml` |
| `vendor_canary_local.py` | Local unscheduled credentialed vendor canary |
| `ringo_coder/` | Local model Modelfile, trace export and LoRA weight-space merge utilities ([README](ringo_coder/README.md)) |
