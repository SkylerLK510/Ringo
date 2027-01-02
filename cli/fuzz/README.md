# Coverage-guided fuzzing (`cargo-fuzz`)

This standalone crate is isolated from `cli/Cargo.toml` and `cli/Cargo.lock` so release builds,
`cargo install`, and `--locked` offline test runs never pull in `libfuzzer-sys`.

## Targets

| Target | Exercises |
| --- | --- |
| `fuzz_framing` | `ringo_cli::framing::FrameReader` strict/lossy framing, caps, and line terminators |
| `fuzz_parser` | `ringo_cli::parse::Parser` across all stream styles and `sanitize_event_type` |
| `fuzz_pyjson` | `ringo_cli::rt::pyjson::{loads, dumps_compact}` round-trip and depth/digit limits |
| `fuzz_redactor` | `ringo_cli::secrets::Redactor` streaming zero-leakage across arbitrary chunks |
| `fuzz_copy_patch` | `ringo_cli::copy_patch` diff parsing, hunk selection, and argument parsing |
| `fuzz_strip_ansi` | `ringo_cli::verify_gate::strip_ansi_and_controls` idempotence and control stripping |

## Run locally

Install a nightly toolchain and `cargo-fuzz`, then run from `cli/`:

```sh
rustup toolchain install nightly --profile minimal
cargo +nightly install cargo-fuzz --locked
cargo +nightly fuzz run fuzz_framing fuzz/corpus/fuzz_framing -- -max_total_time=60 -max_len=16384
```

Nightly CI runs all targets plus extended deterministic property fuzzing via
[`.github/workflows/fuzz.yml`](../../.github/workflows/fuzz.yml).

## Promote crashes to regressions

When a crash artifact is found:

1. Reproduce with `cargo +nightly fuzz run <target> <artifact-path>`.
2. Add a minimized deterministic regression test to `cli/tests/fuzz_properties.rs` or
   `cli/tests/sabotage_regressions.rs`.
3. Keep the minimized input under `cli/fuzz/corpus/<target>/` once fixed.
