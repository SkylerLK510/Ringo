# Contributing to Ringo

[Project home](README.md) · [Documentation](docs/README.md) · [Roadmap](ROADMAP.md)

Bug reports, documentation improvements, small fixes and carefully measured experiments
are welcome. Start with the problem a person encounters and the behavior you want to improve.

## Report a problem or propose an idea

Use the [issue chooser](https://github.com/SkylerLK510/Ringo/issues/new/choose).
For a bug, include reproduction steps, expected/actual behavior, operating system, terminal,
Ringo commit/version and agent CLI version. For a feature, explain the workflow and how
you would judge the result. A larger architectural change benefits from an issue before a PR.

Redact credentials, personal paths, prompts and private code from logs and screenshots.
Report a vulnerability privately as the [security policy](SECURITY.md) describes, not in a
public issue.

## Repository map

| Location | Responsibility |
| --- | --- |
| `cli/src/` | Rust terminal UI, agent sessions and native pipeline runtime ([module map](cli/README.md)) |
| `cli/tests/` | Engine, shell, runtime parity and scenario integration tests |
| `ringo.py` | Python entry point for pipelines, `wait` and release commands |
| `src/` | Python runtime, release tooling and experimental turn runners ([module map](src/README.md)) |
| `local_worker/` | Standalone local inference worker ([reference](docs/reference/LOCAL-WORKER.md)) |
| `plans/`, `prompts/` | Pipeline configuration and instructions |
| `install.sh` | Prebuilt-release installer |
| `scripts/` | Standalone benchmarks, canaries and research utilities ([inventory](scripts/README.md)) |
| `examples/` | Starter task specs |
| `tests/` | Python tests, including the documentation link check |
| `docs/` | Guides, reference, architecture, evaluation and research ([index](docs/README.md)) |
| `skills/` | Agent skill used for substantive work in this repository |
| `adapters/` | External benchmark integration |
| `.github/` | CI, release workflow, issue and pull request templates |

The top-level runtime layout is a compatibility contract, not just a convention. The
updater in already-installed binaries accepts a release bundle only when it has `ringo.py`,
`prompts/`, `plans/` and `local_worker/` at its root (`cli/src/updates.rs`), and updates a
source build by building `cli/Cargo.toml`; `ringo.py` finds the runtime by putting `src/` and
`scripts/` on its import path, and the release workflow packages exactly these paths. Moving
any of them needs a migration path for existing installs, not only a code change.

Keep structural refactors separate from presentation cleanup so imports, release
inventories and entry points can be reviewed and tested together.

## Conventions

- Formatting follows [`.editorconfig`](.editorconfig): UTF-8, LF line endings, a final
  newline, no trailing whitespace, 4-space indentation and 120-column lines for Python and Rust.
- Rust is formatted by `rustfmt` with [`cli/rustfmt.toml`](cli/rustfmt.toml) and linted by
  `clippy -D warnings`; CI pins the toolchain it uses for both (see the `rust-style` job).
- Python keeps to the standard library at runtime and to the style of the surrounding code.
  CI runs `ruff check` with [`ruff.toml`](ruff.toml), which enforces pyflakes errors only
  (undefined names, unused imports and variables); run `ruff check .` before pushing.
- Documentation pages are named in `UPPER-KEBAB-CASE.md` and live in the `docs/` folder
  that fits them; [the documentation index](docs/README.md#adding-a-document) explains each folder.

## Work on a change

Use a branch from current `main` and keep changes focused. The Python runtime requires
Python 3.11+ and uses only the standard library. The Rust crate uses the 2024 edition;
build it with a current stable toolchain. Runtime instructions for coding agents live in
[AGENTS.md](AGENTS.md).

Run the checks that cover the change from the repository root:

```sh
# Fast local loop (lint when installed, regressions, deterministic fuzz, Rust lib/bin tests)
python3 scripts/run_tests.py quick

# Python runtime changes: parallel offline suite, no provider inference
python3 scripts/run_python_tests.py

# Rust changes: engine, shell and parity/scenario gates (or `cargo nextest run --profile ci --locked --all-features`)
cargo test --manifest-path cli/Cargo.toml --locked --all-features --no-fail-fast

# Extended deterministic fuzz/property tests across Rust and Python
python3 scripts/run_tests.py fuzz --iters 25000
```

CI also runs scheduled nightly property fuzzing and standalone coverage-guided `cargo-fuzz` targets under
[`cli/fuzz/`](cli/fuzz/README.md) (see `.github/workflows/fuzz.yml`). Use `python3 scripts/run_tests.py regression`
for the sabotage/runtime/parity regression slice and `python3 scripts/run_tests.py ci` to mirror the offline suite locally.

The Rust parity gates compare the Rust runtime with Python's own behaviour, which changes between patch releases
(for example, Python 3.14.4's json scanner and argparse error texts differ from 3.14.7 and later). They run the
interpreter named by `RINGO_PYTHON` (an absolute path to one program), else `python3` (`python` on Windows); CI's
Rust jobs use the latest Python 3.14. If your `python3` is
older, point `RINGO_PYTHON` at a current 3.14 (for example one installed with `uv python install 3.14`) for the cargo
run.

CI runs Python on macOS, Linux and Windows with Python 3.11/3.14; Rust on all three
platforms; and a separate Linux containment job. Docker-dependent tests can skip when
their pinned images are absent. Native replay and scenario coverage also need the
corresponding images and binary; see [live-pilot offline acceptance](docs/evaluation/LIVE-RRSI-PILOT.md#offline-acceptance).
A local pass with skips does not replace those CI checks.

For documentation-only changes, check relative links, heading anchors, code examples
and the rendered Markdown. Runtime suites are appropriate when behavior or executable
examples change. For terminal UI changes, also inspect the running shell and record
the terminal, interactions and visual result.

## Keep evidence trustworthy

- Keep credentials, private tasks, hidden tests and raw run traces outside the checkout.
- Live evaluation and improvement campaigns need declared scope and numeric budgets.
  Running ordinary offline tests does not authorize inference.
- Preserve protected checks, held-out splits, release integrity and human adoption gates.
- Record measured improvements in `docs/evaluation/improvements/log.json` with redacted, pinned
  evidence, then run `python3 src/improvement_log.py --write`. The generated log must agree
  with that evidence. Put non-improvements in their own experiment reports.

## Open a pull request

Explain the problem, resulting behavior and validation. Include a concrete before/after
example when it helps. State skipped checks or platform limits plainly. For measured
performance claims, include the comparison, task scope and complete accounting.

Keep private run logs outside the repository. Link public evidence or attach redacted
screenshots as appropriate. Let CI finish and resolve findings before merge.
