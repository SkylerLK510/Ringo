# How to use Ringo

Type `/usrman` (or `/help`) in Ringo to see this guide again, or `?` for just the keys. The full reference, with what each mode
allows and what it was measured to cost, is [docs/reference/SHELL.md](../reference/SHELL.md).

## Start

1. Open a terminal in the folder you want to work on: the project itself, not your home folder. In the project,
   `/undo` works, the project's own instructions load, and the agent does not have to search for what you mean.
2. Type `ringo`.
3. The first time, Ringo looks for the AI coding agents on your computer (Claude Code, Codex, Antigravity) and helps
   you sign in to them. It uses your own subscription logins, and an API key only
   for an agent you [choose one for](../reference/SHELL.md#an-api-key-in-place-of-a-plan).
4. Ringo fills the window. The conversation is at the top, you type in the box at the bottom, and the line under the
   box shows the folder, the mode, which agent you are talking to, and how many tokens you have used.

## Ask for what you want

Type it in your own words and press Enter. For example:

```
explain what this project does
fix the failing test
add a dark mode switch to the settings page
```

- The agent you are talking to (Claude, or Codex when Claude is not set up) reads the files in this folder, changes
  them if that is what you asked for, and answers.
- Its reply appears as it is written, a word at a time, and what you have read does not move: a table shows once
  it is whole (one line counts its rows until then). Each step it takes shows as a line in plain words ("run the
  tests"), and each edit shows the lines it changed: removed in red, added in green. Reading and searching files are
  counted on one line ("read 6 files, searched 4 times"); `/show N` lists each one.
- While it works, the row above the box (or the side panel, in a wide window) shows its time, the tokens it has used
  and what it is doing now, as it happens: "thinking · Planning the fix · ~1.3k tokens" while it thinks (the
  headline of its reasoning when the agent shows one, as Codex does), the tool it is calling as soon as it starts one,
  and a big file's size as Claude writes it. Press Esc to stop it.
- Its reasoning stays in the conversation: each stretch of thinking that says something, or takes 3 seconds or more,
  leaves a row such as "✻ thought for 12s · Reading the parser → Planning the fix", and the turn's last row adds up
  its thinking ("thought 40s"). Claude Code shows no reasoning text to programs that drive it, so Claude's rows say
  only how long it thought and about how many tokens it spent. The session trace keeps up to 32 stretches per Claude or Codex turn,
  including short ones the transcript skips. It records how long it lasted, the headlines the CLI showed, and the reasoning-token count.
  Codex and agy report that count. Claude's print stream often has no text, so the trace keeps the duration and
  Claude's own token estimate and labels the count as an estimate. Under `/tier quick` or `/tier deep` the turn's header
  names the effort the agent was asked for ("xhigh effort").
- "a read there was refused" under a step means the agent could not look somewhere (on a Mac, its privacy protection
  keeps apps out of other apps' data and some personal folders). What it could not see may still be there, so check
  before you believe "it isn't set up".
- You can write to it while it works: Claude and Codex read your message at their next step, as they do in their
  own apps, and Ringo says `↳ #3 takes this as it works`. A message that comes as the turn is ending, or one for agy
  (which cannot take one mid-turn), waits under the box and goes next.
- The agent remembers the conversation, so you can follow up with "now add a test for it" or "why did you do that?".
  `/clear` starts a new conversation.
- A long conversation costs more with every call, because the agent reads all of it again each time, though mostly
  from the provider's cache at a fraction of the price. When it grows long (`/compaction` chooses when; by default
  Ringo decides from what it costs), the next turn starts fresh from Ringo's own record of it instead: your messages word for word, each
  reply, the steps taken, the files changed and the change itself. No extra call writes it, and the turn's log says
  when it happens. Within one turn, the agents' own compaction is held back until the turn nears the
  model's limit, unless `/compaction` names a window, which they then compact within. Your explicit native overrides (Claude's
  `CLAUDE_CODE_AUTO_COMPACT_WINDOW` or `DISABLE_AUTO_COMPACT`, Codex's `model_auto_compact_token_limit`) take precedence. `/compact` compacts any agent with zero model calls (starting a fresh thread from Ringo's ground-truth handoff; `/compact llm` runs Claude's native summary), `/handoff @AGENT` hands the conversation over to another agent with Ringo's record of it (bounded, with the whole record linked) at zero model cost, `/context` shows live fill, cache warmth, adaptive next-turn status, and session savings, and `/trace` (alias `/coverage`) shows thread lineage, compaction/handoff splits, and recorded turns across restarts, including which ran on the active native thread, how many peer turns are pending in this shell, and how many reasoning stretches each recent turn recorded.
- Point at a file with `@`: `@src/app.rs` tells the agent which file you mean, `@src/app.rs:40-80` sends those lines,
  `@src/` names what is in the folder, and `@diff` sends the uncommitted changes. Quote a name with spaces
  (`@"my file.rs"`). The menu lists files after the agents. An agent's name always wins, so write `@./codex` for a file
  called `codex`. A line under your message says what was added.
- `/use [NAME] [TASK]` (also `/skills` or `/workflows`) auto-discovers your existing Claude Code skills (`.claude/skills`), commands (`.claude/commands`), agents (`.claude/agents`), and Codex skills (`.codex/skills`)—both project-local and user-home—and lets you run any of them on any connected subscription (e.g. `/use @codex my-claude-skill fix auth`).
- To give every Claude turn your own rules (how you push, what never to do), write them in `rules.md` in Ringo's
  state folder (`~/.local/share/ringo/rules.md`). Keep it short: every line is read on every call.

## Send an image

Send screenshots to `@claude` or `@codex`:

1. Type `/attach PATH` with an image file. Quotes and paths with spaces work. You can also drag one image file into
   the input if your terminal supports bracketed paste.
2. Look for an `[image:…]` marker in your draft.
3. Add your question and press Enter.

You can copy a screenshot and press Ctrl-V, or use `/attach clipboard`. Typing `/attach` with no path also
uses the clipboard. On Linux that needs `wl-paste` or `xclip`; on Windows and WSL, PowerShell.

Attaching alone starts no agent call. Delete the complete marker to remove an image. You can attach a screenshot
while an agent is working too.

Supported formats: PNG, JPEG, GIF and WebP. Each message can have up to eight images, up to 20 MiB each. Ringo keeps
a private copy outside your project, so moving or deleting the original does not break a queued message or a retry.
Other agents and `/ask` do not accept images yet.

## Take back a change

When a turn changes files, its last line says which ones, for example `changed app.py (/undo takes it back)`.
Type `/undo` to put those files back as they were before that turn. Each `/undo` goes one turn further back. If you
edited any of those files yourself since then, Ringo leaves everything as it is and says so.

`/undo` takes back the files the agent said it edited. Other files may change while a turn runs: a command the agent
ran wrote them, or you saved them yourself. Ringo cannot tell those two apart, so `/undo` leaves them, names them, and
the turn's last line lists them with `/undo all`. Type `/undo all` to take back everything that changed during the turn,
your own saves included; Ringo then says where it kept what those files held. If you and the agent both changed the
same file during a turn, `/undo` puts the whole file back.

`/undo` works in any folder. In a git project Ringo keeps each turn's before and after with git; anywhere else,
such as a class folder, it keeps them in a store of its own, and your folder is left as it is. A few places are left
out: your whole home folder; a folder with a git project inside it (start Ringo in that project instead, where
`/undo` works); and a folder with more than 5,000 files or 200 MB in it (not counting installed packages and caches),
where typing `git init` in a terminal there once turns `/undo` on. In those, Ringo says `/undo` is off when it starts.

## Answer when an agent asks

In `ask` mode (the default), the agent changes files in this folder on its own, but asks you before anything else:
running a command, using the network, a connector such as Jira, a push or a PR. A box takes the place of the input
and shows exactly what it wants to do:

| Answer | Key |
|---|---|
| Yes, this once | `1`, `y` or Enter |
| Yes, and the same for the rest of this session | `2` or `a` |
| No; it carries on without it | `3`, `n` or Esc |

Up and Down move between the answers too. If you were typing when the box appeared, send or clear your line first.
Some actions always ask, even in `auto` mode: `sudo`, disk tools, force pushes, publishing a release, and editing an
agent's settings.

## Choose how much agents may do

| Mode | Agents may, without asking |
|---|---|
| `ask` | read, and change files in this folder |
| `auto` | act on their own; only what their safety review flags waits |
| `read` | look only: no changes, no commands (with `RINGO_NATIVE_TOOLS=1` or `strict`, commands that can write nothing here and have no network) |
| `full` | run any command on your machine, except those an always-ask rule names |

Shift-Tab cycles the first three, `/mode ask|auto|read|full` sets one, and `/auto` turns auto on (never off: `/mode ask` does). A new mode
applies to the turns started after it and is remembered for next time. This mode is the one that counts: what you
allowed for good in an agent's own app does not carry over ([how, agent by
agent](../reference/SHELL.md#modes-and-permissions)). Grok runs only as `@grok!` in `auto` mode. Its tools run
with automatic approval inside the job's worktree.

`full` is never remembered and has to be typed. It works when Ringo was started with `RINGO_NATIVE_TOOLS=1`, where
agents have Ringo's own tool beside theirs. The access is that tool's: Ringo passes each command, keeps a record of it, and
Shift-Tab ends it at once, also for a turn already running. See [Full access](../reference/NATIVE-TOOLS.md#full-access) for what it does
not protect from.

Started that way, Codex can ask you too, in `ask` and `full` mode. In the other modes the commands that go through Ringo's tool run in a sandbox of Ringo's on
macOS and Linux, which hides your private files from them ([what is
private](../reference/NATIVE-TOOLS.md#what-is-private)); on Windows each command waits for you. Agents can leave a command
running and type into it (`/show claude@3` shows its output, `/kill claude@3` stops it), and give parts of their work to
helpers, which you see as jobs. `/undo` also takes back [what a turn changed outside the
project](../reference/NATIVE-TOOLS.md#undo-outside-the-project). [Native tools](../reference/NATIVE-TOOLS.md#beside-an-agents-own-tools)
has the details.

## Choose how hard agents think

| Tier | What it does | Tokens |
|---|---|---|
| `quick` | agents think less (low effort) | fewer |
| `standard` | each agent's own default | as before |
| `deep` | agents think more (extra-high effort) | more, and slower |
| `ultra` | `deep`, then Ringo reviews each change a turn makes here; when the review finds defects, the agent gets one turn to fix them | one review (about 70,000) and at most one more turn |

`/tier deep` sets one; `/tier` alone shows the one in use. It applies to turns started after it, for this session
only: Ringo starts in `standard` every time, so a tier that spends more is never left on by accident. The top line
names the tier when it is not `standard`. In `ultra`, lines you send while the review runs wait for it (Esc stops the
review and gives them back), and nothing follows the one fixing turn. Ringo's own measurements found that higher effort alone did not change results on the
tasks it was tried on, while one review and one fix did, so `ultra` is the tier for work you want checked.

`ultra` works in any folder where `/undo` does, git project or not. The review runs on Codex; when Codex's plan has
used up a limit, it runs on Claude instead. Ringo checks both plans as the turn starts (no tokens), and when neither
has room it says so then, so you can stop the turn or let it run without a review.

## Choose which model does what

Each agent runs on its own default model until you choose another, from those your own plan includes:

| You type | What happens |
|---|---|
| `/model` | who runs on what now, and the models your Codex plan offers |
| `/model` and a space | a list to pick from: Up and Down move, Enter sets it |
| `/model claude` | that agent's models to pick from (Enter opens the list) |
| `/model opus` | that model, for the agent it belongs to: `fable`, `opus`, `sonnet`, `haiku` or a model's full name for Claude, any name `/model` lists for Codex |
| `/model billing opus` | says whose: for an agent of your own, or when Ringo asks |
| `/model claude default` | back to the agent's own default; its conversation starts again from Ringo's record of it |

Ringo remembers your choice, and each turn's first line names the model at work (` claude  #3 · claude-opus-5-5`).
If your plan does not include a model, the turn says so when it starts, and Ringo says which choice it came from.
`/ask`, `/review`, `/design` and `/research` run on the backend, which takes a model too: `/backend claude@opus`. So
one model can write the code and another can review it. agy takes a model from its own list (`agy models`), and the effort is part
of that name (`/model agy gemini-helium-high`).

## Bring an agent of your own

If you or your team wrote a specialist (a file that says what it knows and how it works, such as an agent made for
Claude Code), it can work in Ringo under its own name:

| You type | What happens |
|---|---|
| `/agent` | your own agents, and the agents you made for Claude Code that Ringo found |
| `/agent add billing ~/notes/billing.md` | `billing` is an agent here: Claude with that file as its standing instructions |
| `/agent add billing ~/notes/billing.md codex` | the same specialist, on your Codex plan |
| `/agent add shop-billing` | an agent you made for Claude Code, by its name (`.claude/agents/shop-billing.md` here or in your home folder) |
| `/agent add billing FILE skills` | on Claude, its turns also load your Claude Code skills, plugins and connectors (not in read mode) |
| `/agent remove billing` | it is gone from Ringo; the file is yours and stays |

Then `@billing why is the invoice late?` talks to it, as to any agent. It keeps a conversation of its own, hears what
the other agents did and is heard by them, shows in the side panel, and takes a model (`/model billing opus`). Edit
the file and its next turn has the change. If the file opens with a `model:` or a `tools:` line, as an agent made
for Claude Code can, a specialist on Claude runs on that model (until `/model` names another) and is offered only
those tools.

It costs what the file holds: its text is read on every call of that agent's turns, and with `skills` so are the
lists of your skills and connectors. Only that agent's turns pay for it; `@claude` stays as lean as before.

## See what you have used

`/usage` shows, as gauges (green, amber past 60% used, red past 85%):

- the tokens this session has used, by agent;
- the last 24 hours and the last 7 days, from a record Ringo keeps of every job it runs;
- how much of each plan's limits is used and when each starts over: Claude's five-hour and weekly limits, Codex's
  five-hour and weekly ones and the full resets you have left. Ringo asks Claude and Codex directly; that takes
  about a second and no tokens.

If some lines of that record cannot be read (a torn or hand-edited line), `/usage` says how many; they are left out of the sums.

While an agent is working, Ringo keeps your computer from going to sleep (so a laptop lid timer or idle sleep does not
cut a paid turn off mid-way), and lets go a minute after the last turn ends or while it is waiting for you to answer.
Set `RINGO_KEEP_AWAKE=0` before starting Ringo to turn this off. If the computer slept during a turn anyway, the job's
log says so and the record notes how long, so you can tell that from a backend failure.

Claude and Codex stay running between your turns in the folder, so the next message starts sooner. Ringo starts a
fresh one whenever anything about the turn changes (mode, tier, model, connectors, your rules or the project's
instructions), after the computer slept or after 30 idle minutes. Set `RINGO_WARM=0` before starting Ringo to start
every turn fresh.

On a wide terminal the side panel keeps a small gauge for each limit too, so you can see how much is left while you
work.

When a turn runs into a limit it says so ("usage limit reached — resets at 15:38 (local)", "rate limited",
"overloaded"), and `/usage` lists the latest limit each agent hit in the last day and when it starts over. When
another configured agent still has room after a failed usage/rate-limited turn, Ringo offers to hand off the turn to
the next-best agent that can take it: send `y` to hand it off, or `n` (or any other message) to drop the offer. It
never sends the work to another agent by itself, and a message that only starts with y or n is not taken as the
answer.

`/stats` shows each agent's verified pass rate and priced mean cost per task kind (`docs`, `tests`, `config`, `code`,
`mixed`) from past `ringo check` receipts (groups with fewer than 5 receipts are hidden, and unpriced receipts are kept
separate from priced mean cost). `@auto TASK` routes a turn to the available agent with the best verified pass rate
per dollar (or pass rate when unpriced) once at least 20 receipts exist, falling back to your default agent below 20. A Codex turn that only keeps retrying for 10 minutes is stopped with
the last error instead of waiting for ever. If your repository's `CLAUDE.md` is just `@AGENTS.md` (or imports other
files inside the repository), Claude now gets those files' text: Ringo expands the imports itself, since Claude's own
loading of `CLAUDE.md` is off in its turns. If Claude's saved conversation is gone, the next turn starts again from
Ringo's record of the conversation instead of failing the same way.

## Talk to a different agent

Put its name first: `@codex why is this slow?`. The rest of the conversation goes to Codex too, until you pick another
with `@claude` (on its own, `@claude` just switches). When an agent writes to you, your next plain line goes to it, so
an answer to Codex's question reaches Codex even if you last spoke to Claude. The box you type in always starts with the
name of the agent your line goes to (` claude ❯ `), and a line waiting for its turn says whose it is. It is one
conversation: Codex is told what you said to Claude, what Claude answered and what it
changed, so `@codex take it from here` carries on the same work.

The agents work side by side: while Claude works, `@codex write the README` starts at once. Codex is told what Claude
is still doing and which files it has edited so far, so it leaves that alone, and each hears how the other's turn
ended at its next one. Each agent still takes one turn at a time: a message for a busy agent goes into its turn.

## Let the agents talk it over

Instead of asking each agent in turn and carrying the answers between them yourself, let them talk:

| You type | What happens |
|---|---|
| `/discuss should we split the parser first?` | the agents that work in this folder talk it over, one at a time: each reads what the others said and answers it |
| `/discuss` | they talk over the last turn: the other agents answer the one that took it |
| `/discuss @claude @codex TOPIC` | only those agents talk |

- You read along as they write. A line you type joins in: the next agent to speak hears it, and each may answer
  once more. Esc stops them.
- A talk looks and does not touch: its turns run in read mode, whatever your mode is. When it is over, say what you
  want done (`@claude do it`): every agent has heard the whole talk.
- It ends when a round adds nothing (an agent with nothing to add says AGREED) or when each has spoken twice.
  `/discuss` again goes on with it.
- It costs a turn of each agent's a round, on that agent's own plan. The talk's last row counts its turns, time and
  tokens.
- A talk is saved in `resume.json`: after a restart it opens paused (with an interrupted turn marked) and continues
  only when you type `/discuss`, or ends when you type `/discuss stop`.
- An agent of your own (`/agent`) takes part like any other.

For one question and not a whole talk, name the agent to consult in your message:
`@claude would you move the timeout into config.rs? ask codex first`. Claude asks Codex in the middle of its turn,
Codex's answer shows under its own name, and Claude goes on with it. The turn it asks for looks and does not
touch, and one turn asks at most three times.

## Hand work directly to a peer

To pass work along, try `@claude diagnose the parser bug, then hand it to Codex to implement and test the fix`.
Once Claude finishes successfully and Codex is free, the shell checks sign-in. Codex continues in this folder
with its own conversation and Claude’s brief. Its changes use the ordinary review and undo workflow.

To split the work, try `@claude implement the parser and use handoff_agent with parallel=true for Codex to write the tests`.
Codex starts in a private Git worktree while Claude keeps editing. The copy includes uncommitted files at launch.
Later changes stay separate. Review the result with `/diff N` (or the GUI Changes panel, which reads the patch saved at turn end), then use `/apply N` to bring it back or `/drop N`
to discard the copy. A conflicting patch stops for your attention.

- Name a peer to enable the tools on a Claude or Codex turn. Start with `RINGO_TEAM=1 ringo` to make them
  available on ordinary shared-folder turns without naming anyone. This lets agents spend peer turns on
  your configured plans. Private worktree turns and peer responses cannot delegate.
- Use `ask_agent` for one question or `ask_agents` for independent questions to different peers in parallel.
  Each peer gets a separate result, including busy or capacity errors. Only a handoff waits for a busy peer.
- The three tools share a budget of three peer turns per sender, including at most one queued handoff.
  Handoffs target signed-in Claude or Codex agents in this shell. The stricter shell mode at sender launch,
  queueing and dispatch applies. Read mode keeps continuations read-only and blocks parallel editing.
  The recipient uses its own command policy. In ask mode Claude asks before shell commands, while Codex
  can run commands inside its workspace sandbox without a prompt. A handoff does not copy provider permissions.
- Your runnable messages go first. Handoffs wait in order per recipient for up to 15 minutes. Stopping the
  sender cancels a pending transfer. An already running private job continues independently. Stopping the busy recipient cancels its queue. Clearing the conversation
  or exiting the shell drops pending transfers. Use `/handoff @AGENT` for a manual switch with no model call.

## Give each agent its own task

Type `/separate`, then give each agent its task: `@claude fix the login bug`, then `@codex write the README`
(`/separate @claude fix the login bug` does both in one line). They work at the same time, each in its own
conversation, and neither is told what the other does, so their turns read less. Each still takes one turn at a
time, and your next message to a busy agent goes into its turn. The top line says `separate` while it is on.
`/together` puts them back in one conversation. Esc stops the latest turn; `/kill N` stops a given one.

`/undo` (or `/undo all`) still takes back one turn at a time. When two agents worked here at once, a turn's undo
leaves out any file the other agent also changed, and every file when the other ran a command (Ringo cannot tell what
a command changed); the turn's log says which. So one agent's work is never taken back with the other's. Using two
agents at once also uses both plans at once: `/usage` shows how much each has left.

## Compare agents

- `@claude! TASK` gives the task to Claude in its own copy of the folder, so your files are not touched.
- `@claude @codex TASK` gives the same task to both, each in its own copy, and `@all TASK` to every agent you set up.
- When a copy is done, its line says `change ready`. `/diff 2` lists its files with lines added and removed (renames appear as two rows naming each other), `/diff 2 PATH` shows one file's numbered hunks, and `/diff 2 --all` prints the whole patch.
- `/apply 2` applies all that is left, `/apply 2 PATH...` applies those files, and `/apply 2 PATH:1,3` applies those hunks of one modified text file (new, deleted, renamed, binary, and mode-changed files go whole; if the copy changed since `/diff 2 PATH`, Ringo refuses and shows it again; guardrails check only what is being applied; a patch that does not fit leaves your folder, index, and job untouched).
- `/note 2 PATH:LINE TEXT` saves a comment on a line beside the job, `/note 2` lists comments, and `/note 2 send` sends them back in one turn in the same copy and conversation.
- `/commit 2 [NAME]` shows the message and branch (`ringo/NAME`), asks, then commits job 2's change starting from the commit HEAD was on when the job began without touching your index, files, branch, or stash, without uncommitted work from then (refusing conflicts), using your git name, email, and signing setting with no trailer and no commit hooks run.
- `/push 2` shows the remote, full branch ref, and commits, asks, then pushes without force and never to the default branch (no push hooks run).
- `/pr 2` shows title, text, and base, asks, then opens a pull request via `gh` (or shows state, reviews, and checks afterwards). `/pr 2 logs` shows the tail of failed step logs, `/pr 2 fix` sends failed logs and open review comments (marked untrusted, with no `{#N}` or `@file` expansion) back to the agent in the same copy, `/pr 2 rerun` asks then reruns failed jobs, and `/pr 2 watch` checks every 30s slowing to 5m (stopping when checks end, the PR closes, 2 hours pass, or you quit). Merging stays on GitHub.
- `/drop 2` refuses when changes were not applied; `/drop 2 --force` removes it anyway. An unchanged copy goes at once.
- Copies that were not applied survive `/restart` and `ringo --resume` (shown with `(was #N)`), are not counted in `/usage` again, and `/quit` names any waiting copies without blocking.
- When two copies change the same file, their lines say so before you apply either.
- To hand one job's answer and change to another agent, write `{#1}` in the message: `@codex check this: {#1}`.
- To point at a file, write `@src/lib.rs`. The agent is told the path and how many lines it has, not the file's text.
  `@src/lib.rs:40-80` also sends those lines. `@src/` lists the names in that folder. `@diff` sends the uncommitted
  changes. An agent's name wins over a file of the same name; `@./codex` is the file. The line under your message
  says what was added.

Copies need a git project.

## Plan, build and fork

Agree on a plan before changing files, or take a conversation in another direction without losing the first:

| Command | What it does |
|---|---|
| `/plan TEXT` | run a read-only planning turn (may ask questions with choices); if a plan is open, revise it |
| `/plan` | show the open plan and its state |
| `/plan edit` | open the plan file in `$VISUAL` or `$EDITOR` |
| `/plan build [@AGENT]` | approve the exact plan text shown on screen and build it in the current mode (`ringo check` decides done) |
| `/plan drop` | put the open plan away |
| `/fork N [edit]` | fork the conversation into a new sibling session through turn `N` (`edit`: stop before `N` and put its message in the input) |

- Plans live in Ringo's state (scoped to the selected task when one is open), never in your project. Read mode refuses
  `/plan build`, and building asks first if files named in the plan changed since it was written, or if it was approved before.
- Forking keeps the first conversation intact for `ringo --resume` and never rolls back files (`/undo` goes back in
  files). Session approvals, plan approvals, active talks, queued lines and copies waiting to be applied do not come
  along. A plan comes along as a draft; a task's plan stays the task's, shared by every shell that selects it.

## Keep a task

A task outlives the conversation: its objective, constraints, decisions, next action, artifacts, unresolved issues,
and the agent jobs attached to it. Ringo keeps it in its private state, outside the repository, and binds it to this
repository, so another folder cannot select it. Ordinary chat never reads or writes a task, so a damaged task file
cannot stop a conversation.

| Command | What it does |
|---|---|
| `/task` | list this repository's tasks, newest first |
| `/task create OBJECTIVE` | make a task and select it |
| `/task inspect [ID]` | show the selected task, or `ID`, concisely |
| `/task select ID` | select a task; the conversation remembers it |
| `/task resume [ID]` | put its next action (or objective) in the input; no agent starts |
| `/task check run REQUEST_ID SECONDS COMMAND` | run an explicit Unix Git check, with durable results and zero model calls; reuse the request ID to inspect rather than repeat |
| `/task check cancel CHECK_ID` | cancel a check launched in this shell; progress reports its final outcome |
| `/task progress` | the effective worker/reviewer/design assignments, operation state, checks, review, next action, and each attached job's usage (unknown stays unknown) |
| `/task start` | run the worker's next action (or the objective) as exactly one turn by the assigned agent and model; unavailable work refuses and starts no call |
| `/task assign worker\|reviewer\|design AGENT [MODEL]` | record the owner's choice for one role; no agent is started |
| `/task unassign worker\|reviewer\|design` | clear one role; other roles are untouched |
| `/task capabilities [AGENT]` | what each agent, or one, can do here and now: installed, sign-in, roles, editing, cancellation, context, usage coverage, and why it is unavailable; also the local worker's refusal |
| `/task attach #N` | attach job N's durable answer and evidence references |
| `/task update objective TEXT` | change the objective |
| `/task update next TEXT` | set the next action |
| `/task update constraint add TEXT`, `constraint remove N` | add or remove a constraint |
| `/task update constraint replace N TEXT` | correct constraint N in one revision (or not at all: a bad N, empty text, or a stale revision changes nothing); a thread that already had the old text gets a delta naming the removed and added text, a fresh thread only the new one. Ringo never extracts corrections from chat on its own |
| `/task update decision accept TEXT`, `decision propose TEXT`, `decision remove N` | record an owner decision |
| `/task update issue add TEXT`, `issue remove N` | record or clear an unresolved issue |
| `/task update artifact add REF [IDENTITY]`, `artifact remove N` | store an artifact reference |
| `/task graph load PATH` | load an HTN graph onto the selected task; no agent starts |
| `/task graph plan` / `status` | show the next dispatch plan and node states |
| `/task graph dispatch` | create isolated worktrees for the planned nodes; no model call |
| `/task graph complete NODE` | scan that worker's diff, record the interface digest, and mark it verified or failed |
| `/task graph merge` / `undo` / `prune` | merge verified workers, undo the last merge, or prune retired clean worktrees |

Each update is read at one revision and written only if that revision is still current, so two shells cannot silently
overwrite each other; repeating a request is safe. `/task resume` only prepares the input: Enter sends it through the
same agent conversation as ordinary chat, and no agent is started by the command itself.

Assignments are manual and explicit: Ringo never recommends one, switches provider, or treats one agent's failure as
another's turn. An assignment's model wins over the shell's `/model`, which wins over that agent's own default. A model
belongs to the agent assigned to the role, and an agent that takes no model from Ringo is refused. `/task start` is the
only task command that runs a turn, and it starts exactly one; an unassigned or unavailable worker refuses with the
reason and the action that changes it, before any model call. Routing reviewer and design assignments to execution is
not wired yet: `/review` and `/design` remain the commands that run them.

## Run Ringo's pipelines

These run the models as workers, with checks Ringo runs itself, and one review:

| Command | What it does |
|---|---|
| `/review #N` | a second opinion on job N's change |
| `/review BASE [HEAD]` | review `BASE...HEAD` of this repository |
| `/design TEXT` | a design for `TEXT`, in one call |
| `/research TOPIC` | a web search; every quoted source is checked, and the answer cites only those |
| `/ask TEXT` | a quick answer from one cheap call that cannot see your files |
| `/work SPEC.json` | the checked work loop on a task spec |
| `/backend SPEC` | the backend for `/ask` and these pipelines |

## Keep track of jobs

Every turn and pipeline is a numbered job.

| Command | What it does |
|---|---|
| `/show N` | job N's log, and where its files are |
| `/kill N` | stop job N and everything it started |
| `/copy` | copy the last answer |
| `/export [PATH]` | export this conversation, token usage, and changed files to a Markdown file |
| `/name TEXT` | give this conversation a name |
| `/find WORDS` | search the saved conversations of every project (`ringo --resume WORDS` does it from the terminal) |
| `/alerts off\|bell\|notify` | a bell or a desktop notification when a turn ends or an agent waits for you, while you are in another window |

## Secrets and schedules

With `RINGO_NATIVE_TOOLS` on, an agent can ask for a password or token for one command. You type it into a hidden box, or
name it as `op://vault/item/field` or `keychain:SERVICE/ACCOUNT`; Ringo runs the command and hides the value from its
output. [What that covers and what it does not](../reference/NATIVE-TOOLS.md#a-command-with-a-secret).

| Command | What it does |
| --- | --- |
| `/schedule` | this folder's schedules, with their runs, skips and tokens |
| `/schedule in 30m [@agent] TEXT`, `/schedule at 09:00 [@agent] TEXT` | once |
| `/schedule every 1h [@agent] [--runs N] [--days N] TEXT` | again and again: 10 runs or 7 days unless you say otherwise |
| `/schedule every weekday 09:00 [@agent] [--runs N] [--days N] TEXT` | the same, Monday to Friday |
| `/schedule drop N` | takes one away |
| an agent's own suggestion | you see its text, time, end, agent and mode, and it is made only when you say yes |
| `/schedule closed on\|off` | also with Ringo closed (macOS and Linux), once you agreed to the timer entry it shows |
| `/schedule check` | starts that timer once, without a model call; a minute later `/schedule` says what works |

- A schedule runs in the mode it was made in, or the shell's present one if that allows less, and never in `full`. Each
  time is one turn: no retry, review or handoff follows it.
- A time missed by up to 12 hours, asleep or switched off, is run once, marked late. A run that was cut short is not run
  again.
- While a plan is used up, runs are skipped. After 3 failures in a row a schedule stops.
- With Ringo closed, an agent that may edit works in a copy, which the next shell in that folder offers for `/diff` and
  `/apply`. Questions get a no. `/connect`'s web and connector settings hold.
- Before you remove Ringo, run `ringo schedule closed off`.

## Keys

| Key | What it does |
|---|---|
| Enter | send |
| Shift-Enter, Ctrl-J | new line (so does `\` then Enter) |
| Esc | close the completion menu first; otherwise clear the input (Up restores it); with it empty, stop the turn |
| Up, Down | move between lines, then through earlier messages; Down past the newest restores your unfinished line and cursor |
| `/` or `@` | a menu of commands, agents, or files: Up and Down choose, PgUp/PgDn page, Tab or Enter completes; the input shows your position in the list. When scrolled up, page keys keep scrolling the conversation |
| PgUp, PgDn | scroll the conversation (the mouse wheel does too); what you are reading then stays where it is while agents write, and the box counts the rows below |
| Home, End | with nothing typed, the conversation's start and end |
| drag | in the conversation, select and copy text; in the input, select text to edit or copy |
| Shift-arrows, Shift-Home, Shift-End | select text in the input; add Ctrl/Alt to Left/Right to select by word |
| Ctrl-Shift-A | select the whole input |
| Ctrl-C, Ctrl-X with text selected | copy or cut the input selection; Delete/Backspace removes it, typing or pasting replaces it |
| Ctrl-A, Ctrl-E | the start or end of the line; Ctrl-U and Ctrl-K cut to either |
| Alt-Left, Alt-Right | a word back or on (also Alt-B, Alt-F); Ctrl-W cuts the word before |
| Shift-Tab | change the mode |
| ? | with nothing typed, these keys at once (a `?` inside a line is text) |
| Ctrl-C | copy selected input; otherwise clear a typed line (Up restores it); with the input empty, stop the turn; with nothing running, twice to quit |

A paste keeps its lines and is not sent until you press Enter. Shift-Enter works where the terminal can report it
(iTerm2, kitty, WezTerm, Ghostty); Ctrl-J works in terminals that cannot distinguish Shift-Enter, including Windows/WSL terminals.
AltGr characters such as `@`, `\` and `{` work on international Windows keyboard layouts. When you quit, the conversation is saved as a text
file and Ringo prints where.

To go on with a conversation later, after you quit, a crash or a closed terminal, run `ringo --resume` (or `ringo -r`)
in the same folder. It lists that folder's conversations, newest first, by your latest message; Enter takes the
newest. `ringo --resume WORDS` and `/find WORDS` search every project's saved conversations. `/name TEXT` names the
present one. A conversation from another folder is named with that folder; Ringo does not change folder. Each agent
goes on with its own conversation as if Ringo had only restarted. Ringo keeps the conversation after every turn, so a
crash loses at most the turn it cut short.

When a turn ends or an agent waits for a yes, Ringo rings the bell if you are not looking at the terminal.
`/alerts off|bell|notify` chooses; the default is the bell. The alert never includes the task, a reply, a command
or a file name.

## Settings

| Command | What it does |
|---|---|
| `/setup` | connect, re-sign in, or remove an agent |
| `/connect [NAME\|web yes\|no]` | manage connected services (GitHub, Git, ClickUp...) and web access yes/no |
| `/check auto on\|review\|off` | run `ringo check` after each turn that edits files, for this project (off by default). `on` runs the project's checks only (0 model calls); `review` also has a model from another vendor review a passing change (paid, at most $0.50 and 300 s a review). A failed check or review defects go back to the agent, at most twice a turn; anything Ringo can't decide is reported to you, not the agent |
| `/check last` | inspect the last verification gate verdict, its receipt, and the review summary |
| `/mcp`, `/mcp add NAME COMMAND` | MCP servers for Claude, Codex and ACP agents, on one list. A turn you start gets one when your line names it; helpers get none. One that a project suggests starts only after you say yes to its command |
| `/billing` | what each agent bills: your plan, or an API key with a limit for each day, when you choose that. The key can stay in [a password manager](../reference/SHELL.md#an-api-key-in-place-of-a-plan) |
| `/doctor` | check connected subscriptions, billing hygiene, unknown vendor event canary, and Python/git readiness |
| `/status` | alias for `/doctor` |
| `/env [COMMAND]` | SSH, Docker and Podman run agents and edit files on the selected target. Cloud adds prompt context only. Remote turns support in-place edits and checks. Copies and automatic model review require a local workspace |
| `/dev` | toggle prompt-assembly diagnostics |
| `/update` | switch Ringo to the published release and update the agents that are out of date, with no tokens; `/update auto on` installs only tested versions with a version-pinned package manager when Ringo opens. If you use releases, it also checks whether the pipelines' release is behind this Ringo |
| `/update check` | re-check Ringo, connected agents, and pipelines for updates right now |
| `/update status` | show current Ringo and connected agent versions and update status |
| `/update approve` | move the pipelines to the release `/update` checked |
| `/restart` | start the updated Ringo: it updates itself in the background and says when this applies it (quitting applies it too); the conversations go on |
| `/tier NAME` | how hard agents think: quick, standard, deep or ultra (above) |
| `/compaction [CHOICE]` | when a long conversation starts fresh from Ringo's record: `adaptive` (the default), a window as Claude offers one (`200k`, `400k`, `600k`, `800k`, `1m`, or any size between), or `off`. Alone, it shows the rule in use. Saved for next time |
| `/usage` | what you have used, and how much of your plans is left |
| `/theme NAME` | colours: siamese, siamese-light, pink, midnight or mono |
| `/quit` | leave. If jobs or task checks are active, use `/quit --force` to confirm stopping them |

Long conversations start fresh from Ringo's record between turns, and `/compaction` chooses when:

- `adaptive`, the default: Ringo's cost model starts one fresh when that saves more than the record costs, and soon
  after the provider's cache has gone cold. It weighs tokens by price: while the cache is warm, carrying a
  conversation is cheap, so a warm one mostly resumes until it nears the size limit. Until it has measured an agent, a conversation past 160k starts fresh, and so does one over 24k whose cache has gone cold.
- a window, as Claude Code offers one: `200k`, `400k`, `600k`, `800k` or `1m`, or any size between (`350k`). A
  conversation past four fifths of it starts fresh (160k for 200k, 800k for 1m), and the agents are told the window
  too, so a single turn that outgrows it is compacted by the agent within it. An agent caps a window larger than its
  model's: Claude's `1m` needs a long-context model, such as `/model opus[1m]`.
- `off`: Ringo never starts an existing conversation fresh on its own, and each agent compacts on its own.

The choice applies from the next turn and is kept for the next shell; `/context` shows it beside each agent's fill.
`RINGO_CONTEXT=adaptive|static|off`, set before starting Ringo, overrides the saved choice for that shell. See
[One conversation](../reference/SHELL.md#one-conversation-and-a-fresh-start).

Prebuilt copies check for releases on startup and every five minutes. When the top line says
`↑ update ready · /restart`, restart after your jobs finish or quit to apply the update on exit.
If the header says `↑ update available · /update`, your build requires a manual update.
Use `ringo update --ringo-only` from your terminal to update just Ringo.

## What it costs

- A message: one agent turn, about 12,000 to 15,000 tokens before the agent starts, and far more when it searches
  many files. Claude Code measured about 50,000 for the same first turn. A narrow request keeps it low.
- `/ask`: one small call, about 1,300 tokens when measured, for a question that needs none of your files.
- `/research`: about 70,000 tokens, most of them search results.
- `/tier ultra`: a turn that changes files adds one review, about 70,000 tokens, and, when the review finds a
  defect, one more turn.
- `/usage`: no tokens.

## When something goes wrong

| You see | Do this |
|---|---|
| `nothing to undo` | no turn has changed files here yet |
| `FILE changed after #N, so nothing was undone` | you changed that file since; undo it by hand |
| `#N is working in this folder` | wait for it to end, or press Esc to stop it |
| `/undo is off here: ...` | start Ringo in the folder you work on (not your home folder, and inside a git project when it names one); for a very large folder, type `git init` in a terminal there once |
| `your files changed where #N edits them` | `/diff N` shows the change; apply it by hand, or commit yours and `/apply N` again |
| `needs a git project` | copies and `/review BASE` work only in a git project (`/review #N` works wherever `/undo` does) |
| `ultra: ... so #N's change will not be reviewed` | both plans have used up a limit; the line says when each starts over |
| `no agent NAME` | add it with `/setup` |
| `#N is running; /kill it first` | `/kill N`, then try again |
| a turn that seems stuck | Esc stops it; `/show N` reads its log |

Task checks retain at most 512 KiB per output stream. `/task progress` reports
truncation, missing output, stale source and unfinished records after restart.
A pass never accepts the task. See [task check limits](../reference/SHARED-TASK-TOOLS.md#task-checks-status).
