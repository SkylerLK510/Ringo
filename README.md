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

Install git, Python 3.11+, and at least one supported agent CLI such as
[Codex](https://github.com/openai/codex) or [Claude Code](https://code.claude.com/docs/en/setup). Then, on macOS
(Apple silicon) or Linux (x86-64):

```sh
curl -fsSL https://raw.githubusercontent.com/SkylerLK510/Ringo/main/install.sh | sh
```

This installs the latest release's prebuilt `ringo` in `~/.local/bin` (SHA-256 verified) and its runtime in
`~/.local/share/ringo`. That copy keeps itself up to date: an open shell fetches each new release in the background and
says `↑ update ready · /restart`, and quitting applies it too.

To build from source instead, also install a current stable [Rust toolchain](https://www.rust-lang.org/tools/install):

```sh
git clone https://github.com/SkylerLK510/Ringo.git
cd Ringo
cargo install --locked --path cli
```

Keep that checkout: the installed binary uses its prompts, plans and Python runtime. A build of your own does not
replace itself; `/update` (or `git pull` and the same `cargo install`) moves it to the release. Make sure Cargo's
bin directory is on your `PATH` (`~/.cargo/bin` on macOS and Linux).

Then open a terminal in a project you want to work on and type `ringo`. First-run setup helps you select agents and
sign in. The [setup guide](docs/GETTING-STARTED.md#use-a-prebuilt-binary) covers prebuilt binaries in more detail.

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
