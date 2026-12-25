# 4. More agents and one MCP list

Before: [plan, build and fork](3-PLAN-BUILD-AND-FORK.md) · [Back to the plan](../CODING-APP-PARITY-PLAN.md) ·
Next: [secrets and schedules](5-SECRETS-AND-SCHEDULES.md)

**Status:** 4.1, 4.3 and 4.4 are built, except the parts under [Not built yet](#not-built-yet). **Needs:** 3.1 (an answer
names its question).

**Goal:** a new agent joins with an entry in `agents.json` and no new parser, an MCP server is set up once for all, and
someone with only an API key can use Ringo.

## What was there before

| Thing | Where |
| --- | --- |
| Five adapters: `codex`, `claude`, `agy`, `local`, `plain` | `Adapter` in `cli/src/registry.rs`, `AdapterProtocol` in `cli/src/adapter.rs` |
| One parser for each kind of stream | `StreamDialect` in `cli/src/parse/mod.rs` |
| Tests that every adapter and stream must pass | `lsp_all_adapters_satisfy_protocol_invariants`, `lsp_all_stream_dialects_satisfy_contract` |
| Grok and added agents: plain text, own copy only, no usage, no prompts | `plain` in `cli/src/agents.json` |
| `/connect` pauses services Ringo knows. It does not add a server | `cli/src/connect.rs` |
| Ringo reads the names of servers in Claude's and Codex's own settings | `discover_configured_mcps` in `cli/src/base_prompt.rs` |

## The protocol, in short

The [Agent Client Protocol](https://agentclientprotocol.com/protocol/overview) is JSON-RPC 2.0 over the agent's input
and output, one message a line. That is the shape Codex's app server already has here. The facts below were read on
24 December 2026.

| Step | Message |
| --- | --- |
| Start | `initialize` with `protocolVersion` (1 in the published examples). If the agent answers with one Ringo does not know, stop |
| Sign in | `authenticate`, with a method the agent listed |
| Conversation | `session/new`, or `session/resume` or `session/load` when the agent has it |
| Turn | `session/prompt`. `session/update` messages come until its answer, which holds a `stopReason` |
| Permission | The agent calls `session/request_permission` with options of the kinds `allow_once`, `allow_always`, `reject_once`, `reject_always` |
| Stop | `session/cancel`, then answer every open permission request with `cancelled` |

Two limits matter for Ringo:

- **Tokens are not reported per turn.** `usage_update` gives how full the context is (`used`, `size`) and sometimes a
  cost. So an ACP turn's tokens are **unknown** in `/usage`. `used` may fill the context gauge and nothing else.
- **Nothing in it promises that an agent only reads.** A mode is the agent's own word.

## Pull request 4.1: the ACP adapter, in copies only

- `Adapter::Acp`, `Style::Acp` and `cli/src/parse/acp.rs`, with `"adapter": "acp"` allowed in `agents.json`. Every
  `match` that lists adapters gets its case. No wildcard arm.
- It works in its own copy, as plain agents do.
- Offer the agent no file or terminal service (`fs` and `terminal` left out of `clientCapabilities`), so there is one way
  to act. A call to one anyway is answered with "method not found".
- Updates that are not known are logged by name and skipped. A broken line, a wrong answer id or a missing `stopReason`
  fails the turn. `end_turn` is success. `max_tokens`, `max_turn_requests`, `refusal` and `cancelled` are not.
- Permissions go through the prompt that is there. Answer with `allow_once` or `reject_once`, **never `allow_always`**,
  for the reason in [3.3](3-PLAN-BUILD-AND-FORK.md#pull-request-33-codex-asks-before-it-acts). With no such option, decline.
- The environment is what every agent gets (`agent_env`): no API keys, and `RINGO_CHILD` set. 4.4 does
  not reach ACP agents until one was tried with a key.
- Try it on `agy acp`, which is installed here. Keep the `agy` adapter as it is.

## Pull request 4.2: work in the folder, once it is shown to be safe

`"read": true` for an ACP agent needs evidence for that agent and version, kept in the test notes: asked in read mode to
write a file, run a command and use an MCP server, it does none of them. Where the agent has nothing to hold it to that,
it stays in copies. Then the folder, resumed conversations, peer questions and `/discuss` follow.

Add Grok, OpenCode or Cursor to the shipped list only after each was run for real. None of the three is installed on the
machine this was written on, so whether each speaks ACP well enough is **not known**. Do not install from the
[registry](https://agentclientprotocol.com/get-started/registry) by itself: show the vendor's own command, as setup does.

## Pull request 4.3: one MCP list

`/mcp`, `/mcp add NAME COMMAND...`, `/mcp add NAME URL`, `/mcp remove NAME`, `/mcp on|off NAME [@agent]`, and the same as
`ringo mcp`.

- Kept in Ringo's state (`mcp.json`), written with `state_file::lock` and `replace`.
- A project can suggest servers in `.mcp.json`. **One from a project is off until the owner says yes** to that command, and
  is asked about again when it changes. A cloned project must not start a program. The yes repeats a code that stands for
  the command, its arguments, its variables and the files of the project that they name, and counts in that project alone.
- Given to Claude with `--mcp-config`, to Codex with `-c mcp_servers.ringo_x_NAME...`, and to ACP agents in `mcpServers`.
- **No secret in the file or in arguments.** Arguments can be read by other programs on the machine. The entry names a
  variable (`"env": ["LINEAR_TOKEN"]`). A value that looks like a secret (`looks_secret`) is refused, with how to do it.
- Say on the list that the *agent* can use what the server can do, and that the server sees the variable's value.
- Load a server only when the line names it or its service, as connectors do now. Every tool's description is read on
  every call: a trivial turn took 16,567 tokens without connectors and 27,522 with them when last measured.
- Mutating tools ask in ask mode. In read mode no server is loaded.
- The name `ringo` and names that start with `ringo_` are taken. A server that would start `ringo` itself is
  refused, beside the `RINGO_CHILD` guard.
- `/connect` stays the switch for services. When it says no, `/mcp` cannot say yes.
- Servers in Claude's and Codex's own settings are listed as theirs, and Ringo does not edit them.

## Pull request 4.4: an API key, for owners who need one

Decided by the owner on 24 December 2026. The subscription stays the default, and nobody who does not ask for a key sees
any change.

`/billing` shows what each agent bills. `/billing claude api` and `/billing codex api` change one agent, after a yes that
says each turn then costs money. `/billing claude plan` goes back. The choice is kept for the owner, not for a project, so
a cloned project cannot turn it on.

**What was there before.** `withheld` and `agent_env` in `cli/src/lib.rs` remove every key. `sign_in` turns away any login
but claude.ai and ChatGPT. The parser fails a Claude turn whose `apiKeySource` is not `none` (`cli/src/parse/claude.rs`).

**How each agent takes a key.** Tried here with a false key, an empty settings folder and no model call:

| Agent | Result | So |
| --- | --- | --- |
| Claude Code 2.1.357 | `ANTHROPIC_API_KEY` in its environment is used: `claude auth status` says `api_key`. Its [docs](https://code.claude.com/docs/en/authentication) rank it above the subscription, and `-p` never asks | Give that one variable to Claude and to nothing else |
| Codex 0.179.0, `app-server` | `CODEX_API_KEY` and `OPENAI_API_KEY` are **ignored** | Send `account/login/start` with type `apiKey` |
| Codex, that message by itself | It **writes the key to `auth.json`**, where the ChatGPT login is kept | Never send it without the next row |
| Codex with `-c cli_auth_credentials_store="ephemeral"` | The key stays in memory, and the saved login is neither used nor changed | Start Codex this way when it bills a key |
| `agy`, Grok, added agents | Not tried | Plan only, and `/billing` says so |

- **Ringo keeps the name of the variable, never the key.** It is read from the environment Ringo was started in. When 5.2
  is built, a password manager's reference can take its place. A key typed into the message box is refused.
- An agent signed in to Anthropic Console in its own way counts as `api` too, and needs no variable.
- `agent_env` still removes everything and then adds back the one variable. The other vendor's key, the endpoint
  overrides and the cloud switches stay out. For Codex nothing is added back: the key goes over its input.
- **Check it both ways.** A turn that should use the plan and reports a key fails, as now. A turn that should use the key
  and reports something else fails too. `account/read` tells this for Codex.
- **Never a fallback.** A plan that is used up does not move to the key. `@auto`, helpers and peers do not pick an agent
  that bills a key while one on a plan can do the work, and they say when they do.
- The footer shows `API` beside such an agent, and `/usage` keeps its tokens apart from the plan's. Claude's cost is shown
  as its own estimate. Codex's cost is unknown, and is shown as unknown.
- A limit for each day is asked for when it is turned on: dollars for Claude, tokens for Codex. When it is reached the next
  turn does not start. It is a stop between turns, so one long turn can go past it, and the question says so.
- **The agent's own commands could read the key.** Start Claude with `CLAUDE_CODE_SUBPROCESS_ENV_SCRUB=1`, which its
  [docs](https://code.claude.com/docs/en/env-vars) say takes credentials away from commands, hooks and local MCP servers.
  Prove it with a command that prints its environment. Codex never has the key in its environment.
- A turn that bills a key has a process of its own, so what Claude says it cost is that turn's alone.

Change with it: "never API keys" in the [user guide](../../guides/USER-GUIDE.md) and the
[shell reference](../../reference/SHELL.md), and `/doctor`, which reports "subscription-only".

## Pull request 4.5: the same choice for `ringo check` and reviews

These run through other code, in Rust and Python (`run_isolated`). A key can be used there already, with a `claude:COMMAND`
backend or the `codex` one. This pull request makes the shell's `/check` and reviews follow `/billing` without that. The
`claude` and `codex-chatgpt` presets keep their promise and stay on the plan. The receipt names what was billed. Both
languages change together, and the parity gates pass.

## Tests

- Keys: a stand-in agent that prints its environment gets the one variable, and the other vendor's agent gets none. The
  key is in no file, log or argument, and `auth.json` is the same bytes before and after.
- With nothing chosen, every start is the same as before, also with both keys set in the environment.

- A stand-in ACP agent that behaves, sends half a line, sends 20 MB, never answers, ends early, answers twice, asks for a
  file service it was not offered, and asks for permission while being cancelled.
- The two contract tests above cover the new adapter without a special case.
- The same server list gives the right arguments for all three kinds of agent, and a turn that names no server is
  started exactly as before.
- No secret's value is in `ps`, the state folder, the log or `events.jsonl`.

## Not built yet

- 4.2: no ACP agent works in the owner's folder. `agy acp` 1.5.27 was started and asked for a session here, with no
  prompt sent, so no ACP agent has taken a real turn yet.
- 4.5: `ringo check` and reviews stay on the plan. A first version was taken out again: it did not count toward the day's
  limit, and it wrote `api` on Codex reviews that had stayed on the plan.
- A login of Anthropic Console does not count as `api`: Ringo turns it away as before.
- A server or a key cannot come from a password manager's reference (5.2). Both name a variable.
- No turn was billed to a real key. How Claude and Codex take one was tried with false keys, and the rest with stand-ins.
- An agent whose Codex turn cannot ask uses only the tools that a server calls read-only (seen with codex-cli 0.179.0 and
  a stand-in for the model).

## What I will check

- [ ] An unknown count is never shown as zero
- [ ] No ACP agent works in the folder on its own word
- [ ] Adding an agent that speaks ACP needs no change in Rust
- [ ] A cloned project cannot start a server
- [ ] Nothing bills a key unless the owner chose it for that agent, and no failure or limit leads to it
- [ ] `agents_get_no_api_keys_and_cannot_start_ringo` still passes unchanged
- [ ] Turns that use none of this cost what they did
