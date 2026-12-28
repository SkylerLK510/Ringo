# Ringo

**Your coding agents, together in one terminal.**

[![Offline runtime tests](https://github.com/SkylerLK510/Ringo/actions/workflows/tests.yml/badge.svg)](https://github.com/SkylerLK510/Ringo/actions/workflows/tests.yml)
[![License: Apache 2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)

Ringo brings Claude Code, Codex and other coding agents into one terminal workspace.
Ask one agent to explore a project, hand the conversation to another for a second
opinion, and see their edits and token usage as they work. You can also run repeatable
review, design, work and research jobs from a script.

## Quick start

Install git, Python 3.11+, and a supported agent CLI such as
[Codex](https://github.com/openai/codex) or [Claude Code](https://code.claude.com/docs/en/setup).
Then, on macOS (Apple silicon) or Linux (x86-64):

```sh
curl -q -fsSL --proto '=https' --proto-redir '=https' https://raw.githubusercontent.com/SkylerLK510/Ringo/main/install.sh | sh
```

With [GitHub CLI](https://cli.github.com/) installed, Ringo verifies that the official release manifest
was signed by this repository's release workflow. Without it, the archive checksum relies on the
release host. The installer checks SHA-256 and puts `ringo` in `~/.local/bin`
or updates your existing Ringo binary in place. If needed, it prints a command to
add the directory to your `PATH`. Run `ringo` to get started.

**Updates download automatically.** The prebuilt shell checks at startup and every
five minutes. When you see `↑ update ready · /restart`, type `/restart` to continue
your conversation on the new version, or quit to apply it for next time.
To update just Ringo from your terminal, run `ringo update --ringo-only`.

To build from source instead, also install [stable Rust](https://www.rust-lang.org/tools/install):

```sh
git clone https://github.com/SkylerLK510/Ringo.git
cd Ringo
cargo install --locked --path cli
```

Keep that checkout: the installed binary uses its prompts, plans and Python runtime.
A build of your own does not replace itself; `/update` (or `git pull` and the same
`cargo install`) moves it to the release.

Open a terminal in a project you want to work on and run `ringo`. First-run setup
helps you select agents and sign in. If `ringo` is not found, add `~/.local/bin`
(installer) or `~/.cargo/bin` (source build) to your `PATH`.

Try asking an agent to explain the project. If both agents are configured, ask a
second one to check the explanation.

```text
@codex explain how this project is organized
@claude check that explanation against the code
/usage
```

Sending work uses the selected agent's account allowance. By default, the shell
starts in `ask` mode, which lets agents read and edit project files. The
[setup guide](docs/guides/GETTING-STARTED.md) covers platform details and troubleshooting.
See the [user guide](docs/guides/USER-GUIDE.md#choose-how-much-agents-may-do) to choose
what agents can do.

## Check that it's done

When an agent says it is finished, ask Ringo to prove it:

```sh
ringo check --test "python3 -m pytest -q"
```

Ringo runs your checks, has a model from another vendor than the author review the change, and prints one receipt:
`done`, `not_done`, `needs_attention`, `unverified` or `blocked`, with the evidence and what the review cost. The
verdict is decided in code, not by a model. `ringo check --demo` shows a receipt with no sign-in. See
[checking a change](docs/reference/CLI.md#check-that-a-change-is-done).

## Run a pipeline

From the checkout, with Codex installed and signed in, try the example below.
The Python runtime uses the standard library and works without a Rust build.

```sh
python3 ringo.py work --spec examples/v3-codex.json --out ~/ringo-runs/first-run
```

Ringo asks Codex to implement a small `slugify` function, runs the example's checks,
and reviews the result. Use a fresh output directory outside the checkout for each
run. Look in `report.json` for checks and usage and in `final/` for files that passed
the checks. The [first-run guide](docs/guides/GETTING-STARTED.md#first-run) also has a Claude
Code example.

## Architecture

Ringo pairs a Rust terminal workspace and conductor (`cli/`) with a zero-dependency Python 3.11+
reference runtime (`ringo.py`, `src/`). Differential tests (`cli/tests/gate_*.rs`) verify that
ported Rust pipeline modules produce the same bytes and exit behavior as their Python originals.

```mermaid
flowchart LR
    U["Terminal user"] --> TUI["Terminal UI (run ringo without arguments)"]
    TUI --> S["Session conductor"]
    S --> A["Official CLIs (claude, codex, agy)"]
    S --> L["Local worker (local_worker/ & local_agent.rs)"]
    S --> C["ringo check (checks + cross-vendor review)"]
    S --> RT["Native runtime (cli/src/rt/)"]
    PY["Python reference runtime (ringo.py, src/)"] -. "parity gates" .-> RT
    S --> E["Evidence, usage & state ledgers"]
```

- **Where edits happen** — Ordinary shell turns can edit your working folder directly.
  In a Git project, use [`@claude! TASK`](docs/guides/USER-GUIDE.md#compare-agents) to work
  in a private worktree. Review the changes with `/diff ID` and bring them into your folder
  with `/apply ID`.
- **Deterministic verdicts** — `ringo check` runs project checks and a separate-vendor review, then decides the receipt verdict in code.
- **Release layout** — Prebuilt releases bundle `ringo.py`, `src/`, `prompts/`, `plans/`,
  `local_worker/` and `scripts/bench_latency.py` alongside the binary. Source builds use
  `cli/Cargo.toml`.

Browse module maps for [`cli/`](cli/README.md), [`src/`](src/README.md), [`scripts/`](scripts/README.md),
and the [architecture notes](docs/README.md#architecture-and-design).

## Experiments

See the [research and experiments guide](docs/research/RESEARCH.md#experiments) for results,
failed ideas and what still needs testing.

## Learn more

- [User guide](docs/guides/USER-GUIDE.md) for handoffs, permissions, images, undo and session recovery.
- [Pipeline reference](docs/reference/CLI.md) for commands, backends, limits and accounting.
- [Documentation](docs/README.md), [roadmap](ROADMAP.md), [contributing](CONTRIBUTING.md) and [security policy](SECURITY.md).

Ringo is named after one of my three beloved cats.

[Apache License 2.0](LICENSE).
