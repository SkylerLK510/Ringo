# 5. Secrets and schedules

Before: [more agents and one MCP list](4-MORE-AGENTS-AND-MCP.md) · [Back to the plan](../CODING-APP-PARITY-PLAN.md) ·
Next: [other machines and other clients](6-REMOTE-AND-CLIENTS.md)

**Status:** built, except the parts under [Not built yet](#not-built-yet). **Needs:** 2.1 (alerts) and 3.1 (an answer names its question). 5.5 needs 1.1 too. The two halves do
not need each other.

**Goal:** an agent can use a password without ever seeing it, and work can start later, also with Ringo
closed.

## What is there today

- `OUT_OF_TURN_TOOLS` in `cli/src/permissions.rs` denies 15 of Claude Code's own tools. **They stay denied.** What is built
  here is Ringo's own. It covers what the timing tools were for (`CronCreate`, `CronDelete`, `CronList`,
  `ScheduleWakeup`), and alerts cover `PushNotification`. The rest, such as `EnterWorktree` and `SendMessage`, act on
  things that are not the turn's and get no replacement.
- `agent_env` takes API keys out of every agent's environment, and `looks_secret` finds names that look like secrets.
- What a terminal hides, such as a typed password, is already left out of replies and logs in
  [native tools](../../reference/NATIVE-TOOLS.md#typing-into-a-program).

## Secrets

### The rule that shapes it

A value an agent can read is a value in the conversation, on the vendor's servers. A file with tight permissions does not
help, because the agent runs as the same user and can print it. So **Ringo runs the command, and the agent never gets the
value**, the variable or the file.

That needs Ringo's own tool. With `RINGO_NATIVE_TOOLS` on, a step names the secret and the command together. Without it
there is no way to keep the promise, and the step says so instead of giving a weaker one.

### Pull request 5.1: one command, one secret

A step in `do`: `run --secret NAME: COMMAND`. The owner sees the whole command, the name, why it is wanted, whether it has
the network, and one hidden box.

- The value goes to that one process: on its input where the program reads it there (`sudo -S`), else as a variable.
  Never as an argument.
- It is kept in memory for that command and is written nowhere. `/restart` drops it.
- The value is taken out of the output before the agent, the log, `events.jsonl` or the screen gets it: as it is, and in
  base64 and URL form, also when it falls across two reads. Values under 6 characters are refused, since hiding them would
  spoil ordinary text.
- **State the limit:** a command that changes the value in another way can still show it. So the exact command needs a
  yes every time. There is no "for this session".
- The command and the owner's yes go together. If the command changes, it is a new request.
- Full mode does not skip the question. Read mode, helpers, peers and schedules cannot ask at all.
- Refuse what would sign in to a provider (`claude auth`, `codex login` and the like). Ringo never holds a login, and
  those have their own way in `/setup`.
- `actions.jsonl` gets the name, the command and the answer. Never the value or its length.

### Pull request 5.2: from a password manager

`op://vault/item/field` through 1Password's `op read`, and `keychain:SERVICE/ACCOUNT` through macOS `security`. Ringo calls
the tool after the owner's yes, and the tool asks for its own unlock. Ringo keeps the reference, never the value. MCP
servers from [4.3](4-MORE-AGENTS-AND-MCP.md#pull-request-43-one-mcp-list) can name such a reference in place of a variable:
`--env LINEAR_TOKEN=op://VAULT/ITEM/FIELD`. The agent then starts `ringo mcp-start`, which reads the value and becomes the
server, so the agent's own environment does not hold it. `security` is asked with `-g`, since `-w` prints a password that
is not plain ASCII as bare hex.
`op` is not installed on the machine this was written on, so it needs a real try.

## Schedules

### Two steps

Decided by the owner on 24 December 2026: a schedule runs also when Ringo is closed. 5.3 and 5.4 make schedules work while a
shell is open. 5.5 adds the rest. Until 5.5 is there, the screen says that Ringo must be open.

**When the time passed** while the machine slept or was off: run it once when it can, marked as late, if that is within 12
hours and before its next time. Else show it as missed. Several missed times are one run.

### Pull request 5.3: later, once

`/schedule in 30m TEXT`, `/schedule at 09:00 [@agent] TEXT`, `/schedule` to list, `/schedule drop N`.

- Kept in Ringo's state for the folder it was made in, and written before the screen says it is set.
- The loop's own deadlines wake it (`next_poll_wait` in `cli/src/tui.rs`). No thread sleeps. An idle shell with a schedule
  wakes no more than one without, until it is due.
- Work by the clock on the wall, so that sleep and a changed time zone do the right thing. A time that daylight saving
  skips runs at the next minute that exists, and one that comes twice runs once.
- When it is due and the agent is busy, it waits in the queue like any line. Lines the owner typed go first.
- With two shells open on one folder, one runs it. Mark it started under the lock *before* the call. After a crash there,
  show it as interrupted and do not run it again.
- It runs in the mode that was on when it was made, or the present one if that allows less. Never `full`. A question waits
  and alerts, and does not say yes to itself.

### Pull request 5.4: again and again

`/schedule every 1h TEXT`, `/schedule every weekday 09:00 TEXT`.

- Every one has an end: 10 runs or 7 days unless the owner says otherwise, and never without a limit.
- Runs do not pile up. When one is still going, the next is skipped and counted as skipped.
- Skip while the plan's limit is used up, and say so. Stop after 3 failures in a row.
- The list shows the tokens each one has used. Unknown stays unknown.
- An agent may *suggest* a schedule, with the step `schedule WHEN TEXT` of Ringo's own tool. It becomes one when the owner
  says yes to its text, time, end, agent and mode, in auto and full mode too, and never "for this session". Only a turn the
  owner asked for can suggest one: no helper, peer, schedule or read mode.
- `AGENTS.md` asks that every new way to make calls has a bound, and a test that pins the count.

### Pull request 5.5: with Ringo closed

**The system's own timer starts Ringo, which runs what is due and ends.** launchd on macOS, a systemd user timer on Linux,
Task Scheduler on Windows. T3 Code keeps a service running for this. Ringo needs no such thing: with a timer, nothing of
Ringo is in memory between runs, and there is no port to secure.

- One entry for all schedules, set to the earliest due time and set again after each run. When no schedule is left, it is
  removed. It starts `ringo schedule run`, which does nothing when nothing is due.
- Ask once, before the first one: show the file that will be written and where. It is for this user only, never root.
  `/schedule closed off` removes it. So does uninstalling Ringo.
- **It never works in the owner's folder.** A schedule that may edit works in a copy of its own (`@agent!`), which 1.1
  keeps. The next shell in that folder shows what ran and offers `/diff` and `/apply`. It applies, pushes and opens nothing.
- **Nobody is there to answer.** A question gets a no, the result says "needed you" with what was asked, and the owner is
  told. Never `full` mode, and no secrets.
- The terminal bell cannot ring here. Use `osascript` or `notify-send`, with the same rule on what the text may say as in
  [2.1](2-ALERTS-AND-MENTIONS.md#pull-request-21-alerts).
- A timer gives a bare environment. Keep the full paths of the agents and the `PATH` from when it was made, and no other
  variable. An API key is not in it. So a schedule on an agent that bills a key (4.4) runs only while a shell is open. That
  holds for a key in a password manager too, which could ask to be unlocked with nobody there.
- The lock from 5.3 decides between the timer and an open shell. An open shell on that folder goes first.
- 30 minutes for one run unless the owner says otherwise, and then its whole process group is stopped.
- Refuse to make, change or run a schedule under `RINGO_CHILD` and `RINGO_PIPELINE_CHILD`. An agent must not plant one.
- `/schedule check` starts the real timer once, a minute from now, without a model call, and says what works: Ringo
  started, the folder can be read, git runs, each agent is signed in.

What each system does, to say on screen when it is turned on:

| | When it runs | What stops it |
| --- | --- | --- |
| macOS | While the owner is logged in. After sleep, launchd starts it on waking (`man launchd.plist`) | Logging out. T3 Code's docs say a program started this way may need Full Disk Access to read Desktop, Documents or Downloads |
| Linux | With `Persistent=true`, a missed time runs when the timer is back | Logging out, unless lingering is on. Show the command for that. Do not run it |
| Windows | While the owner is signed in | Signing out |
| WSL | While WSL runs | Windows ends an idle WSL. Say so |

None of them wakes a sleeping machine. Only the macOS line on sleep and the Linux line on `Persistent` were read in the
systems' own manuals. The rest needs a real try.

Not here: a web address that others call to start work. It would open a port and take orders from outside.

## Not built yet

- With Ringo closed on Windows: Task Scheduler was not tried, so `/schedule closed on` says that Ringo has to be open.
  `run --secret` needs a Unix socket, so it is not there either.
- An agent can suggest a schedule only where Ringo's own tool asks the owner. In any other turn the step gives back the
  line for the owner to type.
- With Ringo closed, a turn goes without a server whose secret a password manager holds, since nobody is there to unlock it.
- A closed run knows that a plan is used up from the usage log. When the log has nothing about it, the run finds out
  itself and is then counted as skipped.
- The macOS timer was tried for real, with a stand-in agent: it set itself again between two runs and was gone after the
  last. Sleep past a due time, the Linux timer and `op` were not. How macOS `security` answers was read from a real keychain,
  made for that and deleted.

## Tests

- A secret with quotes, a line break, `$` and characters outside ASCII; printed whole, in base64, and in two halves. Then
  look for it in every file under the state folder, in the replies and in the process list.
- Cancel, a time limit, a crash and a restart while the box is open.
- A clock that is given, not real: both daylight saving changes, sleep past a due time, the clock set back.
- Two processes and one due schedule: one run. A crash on each side of "started": no second run.
- The exact number of calls for a schedule that repeats.
- 5.5 on a real macOS and a real Linux: shell closed, sleep past the time, an agent that is signed out, a question, a run
  that never ends, Ringo updated between two runs, and an entry left behind by a deleted folder.
- The owner's folder has the same files and the same git state before and after a run with Ringo closed.

## What I will check

- [ ] No value is in any file, log, argument, reply or prompt, and a test looks for it
- [ ] The promise is made only where Ringo runs the command
- [ ] Nothing here can sign in to a provider or turn on API billing
- [ ] No schedule runs twice, runs without an end, or runs with more rights than when it was made
- [ ] With Ringo closed, no run touches the owner's folder, and nothing of Ringo stays in memory after it
- [ ] The timer's entry was agreed to, is for one user, holds no secret, and goes away with the last schedule
- [ ] Idle wake-ups are the same as before
