# Ringo

**Your coding agents, together in one terminal.**

[![Offline runtime tests](https://github.com/SkylerLK510/Ringo/actions/workflows/tests.yml/badge.svg)](https://github.com/SkylerLK510/Ringo/actions/workflows/tests.yml)
[![License: Apache 2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)

Ringo brings Claude Code, Codex and other coding agents into one terminal workspace.
Ask one agent to explore a project, hand the conversation to another for a second
opinion, and see their edits and token usage as they work. You can also run repeatable
review, design, work and research jobs from a script.

## Peer messaging (Deepiri Polylogue)

Ringo vendors [deepiri-polylogue](https://github.com/Team-Deepiri/deepiri-polylogue) under `vendor/deepiri-polylogue` for Claude-Code-style agent messaging over MCP.

```sh
git submodule update --init --recursive
./scripts/setup-polylogue.sh    # vendor/.venv + deepiri-polylogue-mcp
```

Then in the shell: `/mcp` lists tools; `/message @claude hello` sends a live peer message.
Release staging and `ringo.py release update` also refresh submodules when `.gitmodules` is present.

## Quick start

Install git, [stable Rust](https://www.rust-lang.org/tools/install), Python 3.11+,
and a supported agent CLI such as [Codex](https://github.com/openai/codex) or
[Claude Code](https://code.claude.com/docs/en/setup).

```sh
git clone https://github.com/SkylerLK510/Ringo.git
cd Ringo
cargo install --locked --path cli
```

Make sure Cargo's bin directory is on your `PATH` (`~/.cargo/bin` on macOS and Linux).
Open a terminal in a project you want to work on and run `ringo`. First-run setup
helps you select agents and sign in. Keep the Ringo checkout available for prompts,
plans and the Python runtime. The [setup guide](docs/GETTING-STARTED.md#use-a-prebuilt-binary)
also covers prebuilt binaries.

Try asking an agent to explain the project. If both agents are configured, ask a
second one to check the explanation.

```text
@codex explain how this project is organized
@claude check that explanation against the code
/usage
```

Sending work uses the selected agent's account allowance. By default, the shell
starts in `ask` mode, which lets agents read and edit project files. The
[setup guide](docs/GETTING-STARTED.md) covers platform details and troubleshooting.
See the [user guide](docs/USER-GUIDE.md#choose-how-much-agents-may-do) to choose
what agents can do.

## Run a pipeline

From the checkout, with Codex installed and signed in, try the example below.
The Python runtime uses the standard library and works without a Rust build.

```sh
python3 ringo.py work --spec examples/v3-codex.json --out ~/ringo-runs/first-run
```

Ringo asks Codex to implement a small `slugify` function, runs the example's checks,
and reviews the result. Use a fresh output directory outside the checkout for each
run. Look in `report.json` for checks and usage and in `final/` for files that passed
the checks. The [first-run guide](docs/GETTING-STARTED.md#first-run) also has a Claude
Code example.

## Experiments

See the [research and experiments guide](docs/RESEARCH.md#experiments) for results,
failed ideas and what still needs testing.

## Learn more

- [User guide](docs/USER-GUIDE.md) for handoffs, permissions, images, undo and session recovery.
- [Pipeline reference](docs/CLI.md) for commands, backends, limits and accounting.
- [Documentation](docs/README.md), [roadmap](ROADMAP.md) and [contributing](CONTRIBUTING.md).

Ringo is named after one of my three beloved cats.

[Apache License 2.0](LICENSE).
