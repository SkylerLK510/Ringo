# Coding app parity plan

**Status:** 24 December 2026. Files 1 to 5 are built, except what each lists
under "Not built yet". File 6 is a plan. Every claim about Ringo was checked against
`main` at `a669e01`, before any was built. What other coding apps offer comes from the earlier draft and was not checked again.

The aim is for Ringo to cover the whole of a coding day, as T3 Code, Cursor, the Codex app and Claude Code Desktop do,
while keeping what only Ringo has: several vendors' agents in one conversation, on the owner's own subscriptions, with
"done" decided by code. The [desktop app](DESKTOP-APP.md) is a separate plan. What is built here goes in the shared
engine, so both front ends get it.

## What is missing

Ringo runs agents and judges their work well. The gaps are mostly in what happens before a turn (saying what to look
at, agreeing on a plan) and after it (reviewing part of a change, getting it to a merged pull request).

| Gap | What Ringo has today | What is missing |
| --- | --- | --- |
| **A change cannot reach a pull request** | `/diff N`, `/apply N`, `/drop N`. An agent can run `git` and `gh` itself. `gh` is called only to sign in and to fetch releases | **Built** (file 1): commit, push, open a PR, read its checks and failing logs, answer its reviews |
| **A change is taken whole or not at all** | `/diff N` prints the raw patch. `/apply N` applies all of it | **Built** (file 1): a view by file, taking some files or hunks, and comments on a line that go back to the agent |
| **Finished copies are lost on quit** | A copy (`@agent!`) is known only to the running shell. `/quit` and `/restart` warn about running work only | **Built** (file 1): copies that can be applied after a restart, and a warning. The files stay on disk, but no command reaches them |
| **`/drop N` does not ask** | It runs `git worktree remove --force` | **Built** (file 1): a question when the copy holds a change that was not applied |
| **No way to point at a file** | `@` completes agents, `@auto` and `@all`. `{#N}` hands over a job's reply and change | **Built** (file 2): `@file`, `@dir` and `@diff`, with completion |
| **No going back in a conversation** | `/undo` for files, `/clear`, `/handoff` | **Built** (file 3): fork from an earlier turn, or edit a message and run it again |
| **No plan to approve** | Read mode, and `/design` for one call. Claude's own plan tools are turned off because Ringo does not serve them | **Built** (file 3): plan, approve, then build, with the approved plan kept |
| **Agents cannot ask a question with choices** | Permission prompts only. Claude's and Codex's question tools are turned off | **Built** (file 3): one question card for Claude and Codex, in a `/plan` turn |
| **Codex cannot ask for permission by default** | In ask mode it is told never to ask, so what its sandbox refuses fails. Its MCP tool approvals reach the owner, and in strict mode every call does | **Built** (file 3): its command and file approvals, brought to the owner |
| **No sign that a turn ended or waits** | A row on screen | **Built** (file 2): a terminal bell or notification |
| **Finding an old conversation** | `ringo --resume` lists the newest ten for this folder | **Built** (file 2): search, names, and a view over all projects |
| **Pasting a picture** | macOS only | **Built** (file 2): Linux and Windows. `/attach PATH` worked there |
| **`/env` does not run anything remotely** | It saves SSH, Docker and cloud targets and tells the agent about them | Running a turn there |
| **Only Claude, Codex and agy have real adapters** | Grok and added agents give plain text, with no usage and no permission prompts | **Built** (file 4): an [Agent Client Protocol](https://agentclientprotocol.com/) adapter, which works in copies only |
| **MCP servers are managed elsewhere** | `/connect` pauses known services and the web | **Built** (file 4): one list, for Claude, Codex and ACP agents |
| **An agent cannot use a password safely** | API keys are taken out of every agent's environment | **Built** (file 5): a way for Ringo to run a command with a secret that the agent never sees |
| **No timed work** | Vendors' scheduling tools are turned off | **Built** (file 5): a schedule Ringo owns, which also runs with Ringo closed |
| **Someone with only an API key cannot use the shell** | Keys are removed, and an agent signed in with one is turned away | **Built** (file 4): a choice for Claude and Codex to bill an API key, off until the owner turns it on |
| **No other program can join a conversation** | One shell, in one terminal | A protocol for other clients |

## What the draft had wrong

| The draft said | What is true |
| --- | --- |
| Three nightly tests need fixing first | They pass in a normal environment (623 of 623). The nightly run puts `TMPDIR` inside the home folder. Pull request #237 covers it, so it is not part of this plan |
| Move `worktree.rs` to branches | That file serves the task graph (`ringo orchestrate`), and its cleanup skips a worktree that is on a branch, so a switch would leave them all behind. The copies people use are made in `Session` (`cli/src/lib.rs`). Only those change |
| Delegation is limited to three questions and one handoff | That is peer asking. In strict mode a turn can also start up to twenty [helpers](../reference/NATIVE-TOOLS.md#helpers), four at once, on any agent, in the background |
| Dev servers and logs are missing | `start`, `wait @N for TEXT`, `show @N` and `stop @N` do this in [native tools](../reference/NATIVE-TOOLS.md#commands-in-the-background). A saved launch file is what is missing |
| Permission requests from Codex are all refused | MCP tool approvals are forwarded. In ask mode the others are never sent, because Codex runs with the policy `never` |
| ACP brings token counts | It reports how full the context is, not the tokens of a turn |
| The session list must be indexed for speed | A scan of one real folder with 15,046 sessions took 0.06 s with a warm cache, for the 21 that can be resumed. Search is the reason for an index, not speed |
| `full` mode might work without strict mode | Refusing is deliberate: outside Ringo's own tool, nothing could stop or record what runs. It stays |
| Phase 2 is ACP, but is built after phase 3 | The six files are numbered in the order of building |

## Rules every file keeps

1. No Chromium or Electron. Idle costs stay within [idle efficiency](IDLE-EFFICIENCY.md).
2. Ringo takes on no new provider login (`ringo login openai` is the one it has), and never handles a Claude one. It bills
   an API key only for an agent the owner chose that for, never as a fallback, and the screen says so.
3. `ringo check` decides in code. An unknown count stays unknown, never zero.
4. `RINGO_CHILD` and `RINGO_PIPELINE_CHILD` keep stopping Ringo inside Ringo.
5. State stays outside the project, is written whole and renamed, and is refused when it cannot be read.
6. Nothing polls while idle. GitHub offers a local shell no push, so watching a PR is a timer in the host that slows
   down, has an end, and runs only when asked for.
7. A change to shared runtime behaviour keeps the Python and Rust gates passing. Files 1 to 3 are shell only.
8. Text from outside (PR comments, CI logs, a mentioned file, a repository's hook file) is data. It is shown as such to
   the agent, is limited in size, and never approves anything.

## The six files

Each is a brief for whoever builds it: what is there today, the pull requests in order, the tests, and what the review
will check.

| | File | What the owner gets | Size | Risk |
| --- | --- | --- | --- | --- |
| 1 | [Safe copies and pull requests](coding-app-parity/1-SAFE-COPIES-AND-PULL-REQUESTS.md) | Finished work is never lost, can be taken in parts, and gets to a pull request | Large | Medium |
| 2 | [Alerts and mentions](coding-app-parity/2-ALERTS-AND-MENTIONS.md) | A bell when an agent ends or waits. `@file`, `@dir`, `@diff`. Search over old conversations | Small | Low |
| 3 | [Plan, build and fork](coding-app-parity/3-PLAN-BUILD-AND-FORK.md) | A plan to approve, real questions, a second direction from an earlier turn | Large | Medium |
| 4 | [More agents and one MCP list](coding-app-parity/4-MORE-AGENTS-AND-MCP.md) | New agents without a new parser. MCP servers set up once. An API key for those who need one | Medium | Medium |
| 5 | [Secrets and schedules](coding-app-parity/5-SECRETS-AND-SCHEDULES.md) | A password used but not seen. Work that starts later, also with Ringo closed | Large | High |
| 6 | [Other machines and other clients](coding-app-parity/6-REMOTE-AND-CLIENTS.md) | Turns over SSH and in containers. Later, other programs | Large | High |

**Start with 1.1**, which stops work from being lost today. File 2 can be built beside file 1. After that:

- 3.1 (an answer names its question) comes before the rest of 3, and before 4 and 5.
- 1.1 comes before 5.5 (schedules with Ringo closed) and before 6.
- 4.4 (API keys) needed nothing first. It is built.
- 6.5 waits for the desktop plan's shared core, and for a decision.

## How a pull request is reviewed

1. One numbered pull request at a time, from `main`, with its tests. It says what it leaves out.
2. `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test` and `python3 -m unittest tests.test_docs` pass, and the
   parity gates where shared runtime behaviour changed. The output is in the pull request.
3. No test is weakened or skipped to pass. A changed expectation is named, with why.
4. The review goes through "What I will check" in the file, against the code and not the description.
5. A place where the brief is wrong is said in the pull request and corrected in the file. It is not worked around.
6. No paid model call without the owner's word. What was not tried for real is listed as not tried.

## Decisions

| Question | Taken here | Who decides |
| --- | --- | --- |
| Branch or detached copy | Detached, and a branch when it is committed | Settled in 1.4 |
| `gh` or GitHub's API | `gh`. No token in Ringo | Settled |
| How a secret reaches a command | Ringo runs the command. The agent never gets the value | Settled in 5.1 |
| API keys | Available to those who need them, off by default, chosen for each agent (4.4) | Owner, 24 December 2026 |
| Schedules when no shell is open | They run, started by the system's own timer (5.5) | Owner, 24 December 2026 |
| Steering one conversation from a phone or a second app, and turns that go on after the window closes | Not built. It needs a program that is always running, which the [desktop plan](DESKTOP-APP.md#decisions) turned down. Schedules do not need it | **Owner**, only if it is wanted, before 6.5 |
| Starting Claude Code from Ringo | [As T3 Code does](#how-claude-code-is-started) | Owner, 24 December 2026. The Commercial Terms are still to be read |

## How Claude Code is started

The owner asked for T3 Code's way. Its source and docs were read at `4f83dee4`, and
[Anthropic's page](https://code.claude.com/docs/en/legal-and-compliance) on 24 December 2026.

| What T3 Code does | Ringo |
| --- | --- |
| Runs the Claude Code that the user installed, unmodified | The same today |
| Sign-in is Claude Code's own, in the browser. It never asks for the password | The same today |
| Offers both a Claude subscription and Anthropic Console, and takes API keys | The subscription, and an API key or a Console login when the owner chooses it (4.4) |
| Resells nothing. Each person pays their own provider | The same today |

The third row matters beyond convenience: Anthropic says a product that runs Claude Code may not "remove, disable, or
restrict any authentication method built into it". The page also asks for these:

- **Agreement to Anthropic's Commercial Terms** for "preinstalling or running Claude Code in your products or services".
  The owner reads and accepts these, not a builder. The page does not say whether a free tool that starts a copy the user
  installed counts, so ask Anthropic if in doubt. T3 Code's FAQ says it stays within the terms. That is its own word.
- No "Claude Code" or Anthropic name or logo in the product's name or logo. Saying in plain text that it runs Claude Code
  is fine.
- Pro and Max limits "assume ordinary, individual usage". The page does not say whether a schedule counts as that.

## Not wanted

A preview browser, voice and a language-server bridge for now. A resold or hosted plan, a model's word in place of
`ringo check`, a repository's hooks running without a yes, provider logins or secrets in transcripts, and an editor of
Ringo's own. The [IDE](https://github.com/SkylerLK510/Ringo-IDE) is a separate client.
