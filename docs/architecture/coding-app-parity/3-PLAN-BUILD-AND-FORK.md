# 3. Plan, build and fork

Before: [alerts and mentions](2-ALERTS-AND-MENTIONS.md) · [Back to the plan](../CODING-APP-PARITY-PLAN.md) ·
Next: [more agents and one MCP list](4-MORE-AGENTS-AND-MCP.md)

**Status:** built, except the parts under [Not built yet](#not-built-yet). **Needs:** nothing first, but see
[the desktop plan](#beside-the-desktop-plan).

**Goal:** the owner agrees to a plan before anything is built, agents can ask a real question, and a conversation can be
taken in a second direction without losing the first.

"Fork" here means a conversation. It has nothing to do with forking a repository.

## What was there before

| Thing | Where |
| --- | --- |
| Claude's `AskUserQuestion`, `EnterPlanMode` and `ExitPlanMode` are denied, because Ringo does not serve them | `cli/src/agent_command.rs` |
| Codex's question tool is off | `tools.experimental_request_user_input.enabled=false`, same file |
| Codex never asks in ask mode: its policy is `never`. In auto mode its own reviewer answers | `approvalPolicy`, same file |
| Codex's MCP tool approvals do reach the owner; any other request is refused | `tool_approval` in `cli/src/parse/codex.rs` |
| An answer goes to a job's oldest question | `Session::decide` in `cli/src/lib.rs` |
| A talk lives in memory only | `Talk` in `cli/src/tui/talk.rs` |

## Pull request 3.1: an answer names its question

`Session::decide` takes the id of the request it answers (`Permission::id`) and does nothing when that one is gone. The
desktop plan calls this `AskKey`. The 0.3 second guard stays. Do this first: everything below adds more questions.

## Pull request 3.2: questions with choices

One card, for one to four questions, each with its choices, "something else" as free text, and Esc to decline.

| Agent | Asks with | Answered with |
| --- | --- | --- |
| Claude | A permission request for `AskUserQuestion`: `questions`, each with `question`, `header`, `options` and `multiSelect` | Allow, with `updatedInput` holding the same `questions` and `answers`, a map from the question's text to the label ([reference](https://code.claude.com/docs/en/agent-sdk/user-input)) |
| Codex | `item/tool/requestUserInput`: `questions`, each with `id`, `header`, `question`, `options`, `isOther` and `isSecret` | `answers`, a map from the question's `id` |

- Known shapes: codex-cli 0.179.0 and 0.180.0 (`SUPPORTED_CODEX_QUESTION_VERSIONS`), whose schemas are the same here. Two
  questions with one name, or more than eight choices, are refused.
- Codex marks this as experimental. Read its shape from `codex app-server generate-json-schema` for each version that is
  supported, and turn the tool off for a version whose shape is not known.
- Refuse a question with `isSecret` until [file 5](5-SECRETS-AND-SCHEDULES.md) is built. Its answer would be in the
  conversation.
- An answer is not a permission. "Yes, delete it" in a card does not allow a command.
- Read mode, talks, helpers and peer questions do not get the tool.
- **Measure the cost before making it the default.** Turning Codex's tool off saved 425 tokens a call when it was last
  measured. Until measured again it is on only in a `/plan` turn.

## Pull request 3.3: Codex asks before it acts

In ask mode, start the thread with `approvalPolicy: "on-request"` and serve `item/commandExecution/requestApproval` and
`item/fileChange/requestApproval` through the prompt Claude uses.

- Always answer Codex with `accept` or `decline`. **Never `acceptForSession`:** Codex would then stop asking, and Ringo's
  always-ask rules would no longer be checked. Ringo keeps "for this session" itself, in its own list of allowed rules.
- Never answer with a policy amendment. Those outlast the session.
- A file change request carries only an `itemId`. Find that item among the events already read and show its files. When it
  cannot be found, decline.
- Auto mode keeps Codex's own reviewer. Read mode keeps `never`.
- Codex's sandbox stays on. A yes covers one action outside it.
- Codex sends a command as `/bin/zsh -lc 'sudo ls'`. The always-ask rules read what is inside the quotes, for every agent.
- An approval for a host, for typing into a program that runs, or for deleting a file says so and has no "for this
  session". One of a kind that Ringo does not know, that leaves out a file or a host, or that names another thread or
  turn is declined.
- Codex 0.180.0 may let its own reviewer answer unless told otherwise, so ask mode also sends `approvalsReviewer: "user"`.
- Check whether a turn that waits a long time keeps its connection. This has not been tried.

## Pull request 3.4: plan, approve, build

| Typed | Result |
| --- | --- |
| `/plan TEXT` | A read-only turn that writes a plan: goal, files, steps, risks, how it will be checked |
| `/plan` | Shows the plan and its state |
| `/plan edit` | Opens it in the owner's editor |
| `/plan TEXT` while one is open | The agent changes the plan |
| `/plan build [@agent]` | Approves it as it is now, and starts a turn that builds it |
| `/plan drop` | Puts it away |

- The plan is a file in Ringo's state, not in the project. When a task is selected it belongs to that task.
- Approval holds the digest of the text that was on screen. If the text changed since, show it again. A yes to a warning
  covers what the warning named, not what changed after it.
- Building uses the session's mode and never raises it. In read mode, say so and start nothing.
- If the project changed since the plan was written, name the files of the plan that changed, and ask. A plan that was
  approved before can be built again, after a yes: a build can fail half way.
- An agent's plan never goes over one that another shell or the editor wrote since that agent began.
- A plan of no task's goes on with its conversation after a restart.
- Any agent can build another's plan. The approved text is sent whole.
- `ringo check` decides whether it is done, not the plan's own list.

## Pull request 3.5: fork

`/fork N` starts a second conversation that ends with turn N. `/fork N edit` ends before turn N and puts its message in
the input. The first conversation is kept and is in `ringo --resume`.

| Agent | How |
| --- | --- |
| Codex | `thread/fork` with `threadId` and `lastTurnId` (in the schema of codex-cli 0.179.0). `Note::Turn` already brings both ids, which must now be kept for finished turns |
| Claude, at its last turn | `--resume ID --fork-session` (Claude Code 2.1.357) |
| Claude, earlier; any other agent | A fresh conversation from Ringo's record up to turn N, which already exists for fresh starts |

- The agents share one conversation, so each one's thread is forked at its own last turn that is not after N.
- **Files do not go back.** Say so on screen, and tell the agent in one line that files may have changed since. `/undo`
  goes back in files.
- Do not count tokens twice. Codex reports a thread's total so far, so the fork must start from the total at the fork
  (`usage_so_far` in `cli/src/lib.rs`). When that is not known, the first turn is unknown, not zero.
- Approvals given "for this session", a plan's approval and queued lines do not come along. A plan of no task's comes
  along as a draft. A plan of a task's is the task's: every shell that selects the task sees the same one, a fork too, and
  building it a second time asks first.
- Turns are numbered again after a restart. When that changes a number, the shell says which became which.
- A failed fork leaves the first conversation in use.
- Copies that wait to be applied stay with the first conversation, and the shell names them. A fork is refused while a
  yes or no, a check, a git command or a background command of the conversation is open: they name its jobs by number.

## Pull request 3.6: a talk survives a restart

Keep the order, whose turn it is, the count, the limit, the agreements and the owner's lines in `resume.json`. After a
restart say that a talk is open and go on only when told. A turn that was running is shown as interrupted and is not
started again by itself.

## Beside the desktop plan

The [desktop plan](../DESKTOP-APP.md#taking-the-core-out-of-the-terminal) moves the conversation rules out of
`cli/src/tui.rs`. New rules in this file go in `cli/src/lib.rs` or a module of their own, with only drawing and keys in
`tui.rs`. If that move has started, build on it.

## Tests

- Offline stand-ins for both agents, replaying each request, with answers that are right, late, repeated, and for a
  request that was withdrawn.
- An always-ask command under Codex asks again after "for this session".
- A plan edited after it was shown, a project changed since, two shells approving one plan.
- A fork at the first, a middle and the last turn, with two agents that spoke at different times. Then the first
  conversation is byte for byte what it was.
- Token totals after a fork equal the sum of the turns.
- A restart at each step of a talk.

## Not built yet

- The cost of the question tools was not measured, so they are on only in a `/plan` turn.
- No question and no command approval has come from a real turn of either agent. They were tried with stand-ins that
  follow the schemas. `thread/fork` was tried with the real codex-cli 0.180.0 and a copy of a saved conversation: the fork
  had two of its three turns, and the first was unchanged. `--fork-session` was not tried for real.
- How long Codex waits for an answer is not known.
- The shell draws nothing while Codex forks a conversation. It took 1.6 s here, and is given up after 10.
- The first turn after a fork from a turn whose total was not kept is unknown, as planned.

## What I will check

- [x] A late key press cannot answer a newer question
- [x] The always-ask list holds for Codex, also after "for this session"
- [x] What is built is the text that was approved, and approval raises no permission
- [x] A fork changes neither the first conversation nor any file, and counts nothing twice
- [ ] The cost of the question tools is measured and written down before they are on for every turn
