# Native tools: `do`

Ringo's own tools for a model that reads and changes code: **one tool, called with plain lines**. A call holds a whole
thought (look, change, prove) instead of one operation. Nothing is quoted or escaped, and the reply is one bounded
plain text.

```text
show src/parse.py#load,save
find timeout in src | show
```

```text
edit src/parse.py#load return None ==> return {}
after src/parse.py#load <<END
def save(x):
    return json.dumps(x)
END
run pytest -q tests/test_parse.py
```

**Status: experimental, off by default.** It has been compared offline (see [Measuring it](#measuring-it)). What the
standard mode below saves on a real task is not measured yet.

## Turning it on

Start Ringo with `RINGO_NATIVE_TOOLS` set. Without it no agent is given the tool.

| Value | Claude and Codex | `@ollama` |
| --- | --- | --- |
| `1` (`true`, `yes`, `on`) | **The standard.** Their own tools, and all of `do` beside them ([below](#beside-an-agents-own-tools)) | `do` in place of its older JSON tools |
| `choice` | The same as `1` | Its older tools |
| `cli` | Their own tools alone, without the MCP server ([below](#without-the-mcp-server)). Experimental | Its older tools |
| `strict` | `do` and nothing else ([Strict mode](#strict-mode)). For testing | `do` |
| `additive` | The file steps of `do`, in place of some of Claude's tools. What `1` was before, kept for comparisons | `do` |

- **By hand, or from any agent that has a shell**: `ringo do`, which works whatever the variable says.
- **In another MCP client**: `ringo do --mcp`, with `--edit` and `--run` when it may change files or run commands.

```sh
ringo do 'show src/lib.rs' 'refs load_config'
ringo do --edit --run <<'EOF'
edit src/lib.rs#limit 10 ==> 20
run cargo test limit
EOF
```

`ringo do` starts no model.

## Beside an agent's own tools

Two sets of tools can cost more than one: both are described in every request, and each step begins with a choice. So the
standard mode gives everything and says it in few words.

- **The agents keep their own tools, but for their subagents.** Claude has `Read`, `Edit`, `Write`, `Bash`, its search and
  the web, and Codex its shell, `apply_patch` and the web. Claude's `Agent` tool with its `Explore` and `Plan` types is
  off, and so are Codex's agents that write to each other. [Helpers](#helpers) take their place.
- **`do` is described in about 1.5 KB.** It names the steps that save rounds. The step `more` prints the others when they
  are needed: background commands, terminals, saved output, PDFs, helpers that edit or are other models.
- **The description is the same in `ask`, `auto` and `full` mode.** Tools are at the front of what a provider caches. With
  other words after Shift-Tab, the whole conversation would be paid for in full again.
- **The owner's plugins are off** in turns that load neither connectors nor skills, as they are without the tool. Their
  agents would be described in every request.

The first request of a turn that edits, recorded with a local stand-in for each API (Claude Code 2.1.357, Codex 0.179.0;
characters, no model):

| | Without the tool | Standard | |
| --- | --- | --- | --- |
| Claude, in all | 26,494 | 21,297 | 20% less |
| Claude, the part each new conversation writes to the cache | 4,514 | 2,976 | 34% less |
| Codex, in all | 56,866 | 50,279 | 12% less |

That is the size of a request. It does not say how many requests a task takes.

What the tool may do is held to the mode, as in [strict mode](#strict-mode), with these differences:

| | Claude | Codex |
| --- | --- | --- |
| `ask`, `full` | None | Its own shell stays in Codex's sandbox and cannot ask you for more, as without the tool in `ask` |
| `auto` | None | `do` stays in [Ringo's sandbox](#ringos-sandbox) and does not ask. Codex has one way to ask, and there it leads to its own reviewer, for its shell. What needs a yes goes through that shell |
| No sandbox of Ringo's (Windows, some Linux) | None | `do` has no commands and no helpers. Codex runs commands in its shell and keeps its own subagents |

Claude's own rules and hooks do not cover this tool. So Claude is not given it, and the turn's log says so, when a settings
file (yours, the project's or the project's local one) has `ask` or `deny` rules, cannot be read, or has hooks in a turn
that loads them. `allow` rules do not matter. Managed settings are not looked at: leave the tool off if you rely on those.

## Without the MCP server

`RINGO_NATIVE_TOOLS=cli` gives Claude and Codex no tool of Ringo's in their requests. They keep their own, and:

- Claude's `Agent`, `NotebookEdit`, `Monitor` and `McpTaskCheck` and Codex's subagents are off, so that they are not
  described in every request.
- A short hint is added to the instructions: read and search in batches, look at part of a large file, test before
  answering.
- The first message of a conversation starts with the names at the top of the project, 500 bytes at most.
- `ringo do` is on the `PATH`, set to this folder. Claude may run it in its own shell, under that shell's permissions.
  In Codex's sandbox it ends with an error and changes nothing, because it cannot write its state there.

Claude's turns that only read are as without the setting. `/mode full` does not work with it.

In a pilot of 12 tasks run once on each side (Claude Sonnet 5.6), it cost 14% less than Claude Code alone (95% interval 5
to 22%), and both solved all 12. An earlier form of the tool looked cheaper in a small pilot too and then lost a larger
test, so this one stays off by default until it is repeated.

## Strict mode

For testing the tool on its own. Beside its own tools a model tends to choose what it knows. With
`RINGO_NATIVE_TOOLS=strict` there is nothing to choose: files, commands and helpers go through `do`, and that is held by
how each CLI is started and not by asking the model.

| | Claude | Codex |
| --- | --- | --- |
| Built-in tools left | `WebSearch` and `WebFetch` when the web is on, and `ToolSearch` in a turn that names a connector | Its web search, and a JavaScript runner that reaches no files. It has no shell, image viewer or subagents. `apply_patch` cannot be turned off, so it is refused: Codex's own sandbox is read-only |

What the agent may do depends on the mode. On macOS and Linux commands run in [Ringo's sandbox](#ringos-sandbox):

| Mode | Files here | Commands |
| --- | --- | --- |
| `read` | Looked at only | In the sandbox: nothing is written, no network |
| `ask` | Edited at once | Claude: each waits for you, and runs without the sandbox. Codex: at once in the sandbox, no network |
| `auto` | Edited at once | At once in the sandbox, with network when the web is on |
| `full` | Edited at once | At once, no sandbox ([Full access](#full-access)) |

These wait for you in `ask` and `auto`, for both agents:

- a command an always-ask rule names, every time and in `read` too. Your yes does not take it out of the sandbox;
- `run! COMMAND`, which asks to run outside the sandbox;
- a change to a file outside the folder, an `undo` of one included, except in temporary folders;
- reading a file that is [private](#what-is-private), and in Claude's `ask` mode any file outside the folder;
- [typing](#typing-into-a-program) into a program that has more access than the turn has now.

"Allow for this session" covers a build or test command with other arguments too (`cargo test`, `pytest`, `npm test`
and the like, one plain command), and so `git status`, `log`, `show` and `diff`. Anything else is allowed exactly as it
was shown, and a command with a `*` in it only once. For a file outside, it covers the project that file is in, and
opens that project to commands in the sandbox too.

- The tool does not take Ringo's word for granted. Ringo notes each yes of yours, for that one call, and the tool looks
  for the note itself: a call that has none is held to what the mode lets through at the moment it runs. A yes opens what
  the call names, and not what a link in the project leads to.
- A turn that cannot be held to this is refused, with the reason, and not run on other tools: a Claude settings file
  with `ask` or `deny` rules, or with hooks in a turn that loads them.
- Not covered: a specialist whose file lists its own tools keeps those, and Antigravity cannot be given the tool.
- Codex gives an MCP server only a dozen variables of its environment. Ringo names the rest, so that a command finds your
  SSH agent and toolchains. Outside full access it leaves out what looks like a secret: a name with `KEY`, `SECRET`,
  `TOKEN`, `PASS`, `_PWD` or `CREDENTIAL` in it, or an address with a password. That is a guess by name, not a guarantee.

### Ringo's sandbox

It is around each command and the same for both agents: `sandbox-exec` on macOS, and `bwrap` (bubblewrap) on Linux, which
has to be installed there (`apt install bubblewrap`).

- **Written:** the folder, temporary folders, the caches of build tools (Cargo's, npm's and the like) and the projects you
  allowed for the session. Never Git's hooks and settings, or Ringo's own state.
- **Read:** the system and the project, but not what is [private](#what-is-private).
- **Network:** open in `auto` mode when the web is on. Otherwise a command reaches only this computer, and on Linux only
  what it started itself.
- **Refused:** starting apps, controlling other apps, looking at other programs or your open terminals, and the sockets of
  Docker, Podman and tmux, which would do the work outside it.
- **Taken back at once.** What a turn may do is read before each edit and command. After a switch to `read` a running
  turn only looks from its next step on, whatever you allowed before. A switch up does not reach a running turn.
- **Let out for good.** Commands that need to run outside, such as `docker`, can be named in `permissions.json` in
  Ringo's state folder: `{"allow": ["Bash(docker compose:*)"]}`. They then run at once and without the sandbox. An
  always-ask rule goes before it.
- **Hooks.** A Git hook or setting that a command makes where there was none is taken away again, and the agent is told.
  `git status` also runs what a repository linked in this one names. So when a command adds one to the index whose
  settings or hooks name a program, it is taken out of the index again, and its files stay. If you run Git inside a new
  repository that an agent made, its hooks run like any script it wrote.
- On Linux, abstract sockets (some X11 servers have one) stay in reach while the network is open.

Where there is no sandbox (Windows, or a Linux without a working `bwrap`), Claude's commands wait for you in `auto` mode
too, and in `read` mode it has none. Codex on Windows is held the same way. On such a Linux its commands run in Codex's
own sandbox (`codex sandbox`), which does not hide what is private, and an always-ask command is refused. A switch down of
the mode reaches both there too.

### What is private

A command that can read a file and reach the network can send it away. So your home folder is closed to commands and to
the steps that read, and what follows is open in it:

- the project, and the folder the project is in, since code often needs the code beside it. Not when that is your home
  folder, `Documents`, `Downloads` or the like, and never a `.env` file of another project;
- what build tools, version managers and agents' skills keep there (`~/.cargo`, `~/.npm`, `~/go`), Git's settings, and of
  `~/.ssh` the settings, known hosts and public keys;
- a file or folder you name by its full path in a message, and what you allowed for the session.

Keys, passwords, histories and conversations (`~/.ssh`, `~/.aws`, `~/.netrc`, `~/.zsh_history`, browsers' data, the
agents' own logins and more) stay closed inside a folder you opened as well, until you explicitly approve the file. Naming it in a message does not grant access. So do
other disks, the keychain, and variables whose name or value looks like a secret. A command that was refused something is
told what, and can ask you with `run!`.

What this does not do:

- **What is in the project can be sent**, a `.env` in it included, as with the agents' own tools. Turn the web off
  (`/connect web no`) where that matters.
- Outside your home folder and other disks everything on the system can be read.
- On Linux the sandbox checks neighboring folders for `.env` files up to 16 levels deep and 20,000 entries.
  It hides unchecked folders, including neighboring `.git`, `.venv`, `node_modules` and `target` directories.
  Explicit folder grants can reopen them.
- In `full` mode, and for a command you let out, nothing is closed.

## Commands in the background

`start COMMAND` returns after a second, and a `run` that takes longer than ten minutes goes on by itself. The command is
known by a number: `wait @3`, `wait @3 for listening on`, `show @3`, `stop @3`. One that ends is told with the agent's
next call. It goes on between turns, and ends with Ringo.

In the shell, the ones that run are listed below the jobs. `/show claude@3` prints the end of the output and
`/kill claude@3` stops one. When one ends while its agent is idle, the shell says so.

- They keep the access they were started with. One started in `full` mode goes on after that mode ends, and the shell
  names it then.
- What one writes after the turn that started it has ended is in no turn's `/undo`.
- What a command leaves running is stopped with it. On macOS and Linux a program that makes itself a session of its own,
  as daemons do, is not.
- Twelve may go on at once for one agent.
- `ringo do` run by hand has nobody to end with, so there a command is stopped after `--timeout` instead.

### Typing into a program

What `start` runs has an open input: `type TEXT` sends it a line, and the reply is what the program answered. `press
ctrl-c` interrupts it and `press ctrl-d` ends its input. On Windows, if the command is still running two seconds
after Ctrl+C, Ringo ends that command and its child processes.

`term COMMAND` starts a program in a real terminal of 120 by 40, for what asks questions, draws a menu or fills the
screen (`npm init`, `gdb`, `vim`, a REPL). The reply shows the screen as you would see it, then only what
changed. `press down*2 enter`, `press tab esc ctrl-c y` and so on send keys.

- A program that was started in the sandbox stays in it, whatever is typed, so typing needs nobody's yes. Into one that
  has more access than the turn has now, each line waits for you, or you allow that program for the session.
- A line that an always-ask rule names waits for you every time.
- `ctrl-c` and `ctrl-d` alone are always let through.
- What the terminal does not show, such as a password, is left out of the reply and the job's log. A program started with
  `start` has no terminal, so there it goes by the words of its question and command. When a line needs your yes, you see
  it whole.
- `term` is not there on Windows. `start` with `type` is.

## Helpers

`agent TASK` gives a part of the work to another turn, with a context of its own, and brings back its report. Several in
a row work at the same time. `agent! TASK` may change files, `agent @codex TASK` gives it to another agent that is set
up, `start agent TASK` leaves it in the background, and `agent @3 TASK` asks the same helper more.

A helper is a turn Ringo runs, so what holds for turns holds for it:

- It has no more access than the turn that asked. Without `!` it only looks. What it wants to do beyond that waits for
  you, in the same box.
- You see it as a job of its own (`claude (helper)`), `/show N` has its log, `/kill N` stops it, and its tokens are
  counted.
- What it changes belongs to the turn that asked, for that turn's last line and `/undo`.
- It ends when that turn ends. It has no helpers of its own.
- Four work at once for one turn, the others wait, and a turn may have twenty.

Not in a turn of `@ollama` or Antigravity, though Claude and Codex can ask those to look.

## Full access

`/mode full` lets the commands of both agents run at once, with no sandbox, on the whole machine and the network. The
access is given to `do`, not to Claude or Codex. Their own tools get no more than before: Claude's as in `auto` mode,
Codex's in its sandbox, and none in strict mode. So each command with full access passes through Ringo, which decides
about it.

| | In full mode |
| --- | --- |
| `run` | At once, as you: any folder, `.git`, the network, your environment |
| A command an always-ask rule names | Waits for you every time |
| `show`, `edit` and the other steps | In the folder, and outside it by the full path |
| Helpers | `agent!` has full access too; `agent` only looks |
| Connectors and other MCP servers | As in auto mode for Claude. For Codex, a tool of another server that needs a yes waits for you |
| Record | Every command, and what let it through, in `actions.jsonl` in the session's state folder |

- It needs the tool: `RINGO_NATIVE_TOOLS=1`, `choice` or `strict`. Without it `/mode full` changes nothing and says so:
  the agent's own shell would have to be unlocked, and what that runs Ringo cannot stop.
- It is typed each time. Shift-Tab does not reach it, it is not saved, and a new shell starts in the mode used before it.
- It can be taken back in the middle of a turn: after Shift-Tab or `/mode ask`, a running turn's next command waits for
  you, unless you allowed that command for this session. A command that already runs goes on (Esc stops the turn), but
  the ones after it in the same call do not start, nor does a call that full mode let through and that still waited. A
  turn started in another mode is never raised to it.
- It is one switch for every agent, as the other modes are: a turn that hands its work to another agent while the mode is
  full hands it on in full mode.
- An agent whose commands do not pass through Ringo (Antigravity, `@ollama`, a specialist whose file lists its own
  tools) runs as in auto mode, and the turn's log says so.
- **What it does not protect from.** An always-ask rule matches the words of a command. A script the model writes and
  then runs is not looked into, and [`/undo`](#undo-outside-the-project) covers outside the project only what a command
  names. Use it for work you would let the agent do in your own terminal.

## `/undo` outside the project

`/undo` takes back what a turn changed in the project and outside it as well. Ringo cannot look at the whole computer
before each turn, so it keeps a copy of a place when a turn is let into it:

- a file outside that a step edits, writes, moves or deletes;
- a project or folder you allowed for the session, which the sandbox then lets commands write in;
- the files and folders that a command outside the sandbox names (`cp a ~/x/b`, `cd ../other && make`), redirections
  included. In a Git project that is the whole project.

Of what Claude does with its own tools, that is what Ringo is asked about: `Edit`, `Write` and `Bash` calls that wait for a
yes, or that you allowed for the session. What Claude and Codex do outside without asking is not kept.

Before anything is put back, all of it is checked. If one of the files was changed since, nothing is undone, and the reply
names it. The turn's last line and `/undo` list what changed outside.

In such a project or folder, as in this one, `/undo` takes back the files the agent said it edited and names the
others that changed while the turn ran; `/undo all` takes those back too, and what you changed there yourself with
them. A file that one of Ringo's own `run` steps changed counts as one the agent edited. For individually tracked
paths outside the project, Ringo removes new folders only when empty. Other files added there during the turn survive.
A step that edits one file answers for that file alone.

Not covered:

- what a command outside the sandbox changes without naming it: a script's own paths, a global install, a database;
- commits and other history of another project, only its files;
- a file over 64 MB, or a folder that only a command names and that holds more than 2,000 files or 50 MB. The log says so
  when it happens;
- a place where another turn worked at the same time, for the same reason as in the project;
- what was sent over the network.

## The steps

| Step | What it does |
| --- | --- |
| `show TARGET...` | A file (its outline when it is long), a picture (PNG, JPEG, GIF, WebP, up to 3.5 MB a reply), a PDF (`a.pdf`, `a.pdf:3-5` for pages), a folder, `path:10-40`, `path:1-9,40-60`, `path#name`, `path#a,b,c`, or only the name of a function or type |
| `find TEXT [in PATH...]` | Literal text, or `/regex/`. Each hit comes with the function it is in. With <code>&#124; show</code> at the end, those functions are printed |
| `refs NAME [in PATH...]` | Where a name is declared and what uses it, code before tests before prose |
| `edit TARGET OLD ==> NEW` | Changes one place. `TARGET` narrows it to a file, a symbol or lines. Indentation in front of both OLD and NEW is read as the line's own and is not added again |
| `edit TARGET <<END` | The lines up to `END` replace the symbol or the lines named, or hold the old text, a line `==>` and the new text |
| `after TARGET <<END`, `before TARGET <<END` | Inserts |
| `write PATH <<END` | A new file, or a full rewrite |
| `delete TARGET`, `move A B`, `undo` | `undo` takes back the last call that edited something |
| `diff` | What differs from the last commit |
| `run COMMAND` | A shell command. Long output is kept whole as `@N` and shown cut; `show @3:50-90` prints the rest |
| `start COMMAND`, `wait [@N] [SECONDS] [for TEXT]`, `stop @N` | [Commands in the background](#commands-in-the-background) |
| `type [@N] TEXT`, `type [@N] <<END` | [Types](#typing-into-a-program) into what `start` or `term` runs |
| `term COMMAND`, `press [@N] KEY...` | The same in a real terminal, with any key |
| `run! COMMAND`, `start! COMMAND`, `term! COMMAND` | The same outside [Ringo's sandbox](#ringos-sandbox), once you say yes |
| `run --secret NAME: COMMAND` | [One command with a secret](#a-command-with-a-secret) that you type and the agent never sees |
| `schedule WHEN TEXT` | Suggests a [schedule](../guides/USER-GUIDE.md#secrets-and-schedules) (`in 20m`, `at 18:00`, `every 2h`), which exists once you say yes. The only step of its call |
| `agent TASK`, `agent! TASK`, `agent @NAME TASK`, `agent @N TASK` | [Helpers](#helpers), not with `additive` |
| `more` | Prints the steps that the short description leaves out |

A PDF is sent as its text, page by page. A page with little text on it, such as a scan, comes as a picture, up to three in
a reply. On macOS the system reads it, in the sandbox. Elsewhere `pdftotext` and `pdftoppm` (poppler) have to be there.

Among the languages whose functions and types it knows by name are OCaml and OxCaml (`.ml`, `.mli`; not what is defined
inside a function) and Rattle (`.rt`, read by the rules for Rust, whose syntax it has).

The parser also accepts what models already write: `*** Begin Patch` envelopes, unified diffs, SEARCH/REPLACE blocks,
and `cat`, `rg`, `grep` and `sed -n 10,20p` as steps.

## A command with a secret

`run --secret NAME [--why TEXT]: COMMAND` asks you for a password or token for that one command. Ringo runs the command,
not the agent. You see the name, the reason, whether the command has the network, and the whole command, and type or paste
the value into a hidden box, or name where it is: `op://vault/item/field` (1Password's `op`) or
`keychain:SERVICE/ACCOUNT` (macOS).

- The value goes in on the command's input where the program reads it there (`sudo -S`, `--password-stdin`), else as the
  variable `NAME`. It is never an argument, and Ringo writes it nowhere.
- Where `sudo` is set up to ask for no password, it leaves the password for the program it starts: `sudo -S tee FILE`
  would then write it to `FILE`.
- It is taken out of the output as it is, in base64 (also as a part of something longer, such as `curl -v` shows) and in
  URL form. A command that changes it in another way, saves it to a file or sends it on is not stopped from doing so: that
  is what the yes is about, and it is asked for each time, in full access too.
- It has to be the only step of its call. Read mode, helpers, questions from other agents and schedules cannot ask.
- Refused: values under 6 characters, commands that sign in to a model provider, and an API key for a model program.
- It needs a turn whose commands you are asked about, on macOS or Linux.

## What it promises

- **Text goes in as written.** Two things are changed, each with a note in the reply: a method replaced by name keeps
  its indent when it was sent at column zero, and a `\n` typed in the *code* of a one-line edit (where it means
  nothing) is a line break. Inside a string it stays two characters.
- **Line numbers keep their meaning.** A number is the line it was shown on, also after edits above it. Ringo's own
  edits are followed by an exact record; changes made by others by comparing the texts. When the line itself is gone
  the edit is refused, and the refusal shows the lines that are there now.
- **An edit stays where it was sent.** Text that is not in the lines or the symbol named, but somewhere else in the
  file, is not changed: the refusal says where it is. Up to three lines off is let pass when the text stands once in the
  file and in the same function, and the reply says so.
- **A wrong path is not guessed at in a change.** Where there is no `src/a.py`, `show src/a.py` prints `a.py`. A change
  goes there only when it names text that `a.py` holds.
- **Good edits land though another fails.** The reply names the one to send again. A `run` after a failed edit is not
  started.
- **Nothing is left out silently.** What does not fit is named by the address that shows it, and a step there was no
  room for is named as not done. A reply takes about 24 KB; code asked for by name or lines may take it to 38 KB, below
  the size at which Claude Code and Codex cut a result.
- **On systems with /bin/bash, Ringo checks the last pipeline.** `run cargo test | tail -3` says that `cargo test` failed, though `tail` ended well. Earlier pipelines and other shells rely on the final exit status. A search with no matches and a pipe closed by its reader are allowed.

## What it may touch

- `show`, `find`, `refs` and `diff` stay inside the folder. What Git ignores is left out unless its path is named.
- Except with `additive`, a file outside is reached by its full path, or by one that starts with `~/` or `../`
  ([when it waits for you](#strict-mode)). On Windows that is `C:/x` or `/c/x`, not a network share. The step `undo` and
  [`/undo`](#undo-outside-the-project) both cover it.
- Edits need `--edit`. They stay inside the folder otherwise, never follow a link out of it, never touch `.git`, and are refused
  for a path an always-ask rule names. In the shell a turn gets `--edit` exactly when it may edit.
- Commands need `--run`, or `--allow RULE` for each kind of command. Through the shell, with `additive`, and for `@ollama` always:

  | Agent | `run` |
  | --- | --- |
  | Claude | Only commands the owner allowed for the session (`Bash(...)` rules); its own Bash asks for the others |
  | Codex | Never: the server is outside Codex's sandbox, so Codex uses its own shell |
  | `@ollama` | As its [`run_command`](LOCAL-WORKER.md): asked for, or auto mode with `RINGO_LOCAL_COMMANDS=1` |

- With `additive`, Claude's `Grep` and `Glob` are taken away, and `Edit` and `Write` in a turn that edits.
- Mounting the server takes Claude's read turns out of `--safe-mode`, as any MCP server does.

## How it is used

`ringo do --report` says, for each agent, how many steps a call held, which steps failed and which words were tried that
are no step. That is what to go by when changing the tool: a call with one step gives up most of the gain, and a word
tried often is a step that is missing. Ringo's sessions add a line a call to `native-uses.jsonl` in its state folder,
with step names and sizes, never code, paths, commands or search text. It stops at about 8 MB.

## Limits

- Codex 0.179 defers MCP tools: its model was told only the name `mcp__ringo_work`. Ringo names the tool in
  `features.code_mode.direct_only_tool_namespaces`, so that it is described in every request. A Codex that does not know
  that setting refuses to start with the tool on.

- With `additive`, Claude's own subagents share the conversation's server, and with it the memory of what was shown.
  After one edited, `show` again before going by line numbers. Ringo's helpers each have their own.
- A file is compared with what was read right before it is replaced, not locked: a change another program makes in that
  same moment can still be lost.
- Symbols are found by patterns, not by a compiler. `refs` can miss a macro-made use, and says "perhaps another type's"
  where a method name alone does not tell.
- Antigravity (`@agy`) does not get the tool.
- State (saved output, undo copies, shown lines) is kept in the session's folder outside the repository, private to the
  owner.
- On Windows commands run in the `bash` that Git for Windows brings. This was tried under Wine with BusyBox's shell, not on
  a Windows computer.

## Measuring it

`scripts/bench_native_tools.py` replays real commits offline. A script that knows the change makes it with each set of
tools, and may only change lines it was shown. The files must end byte for byte as the commit left them, or the commit
counts as a miss. It prints rounds, tokens written, returned and carried, and the time a call takes:

```sh
cd cli && cargo build --release --locked && cd ..
python3 scripts/bench_native_tools.py --repo . --commits 50 --json /ABSOLUTE/PATH/OUTSIDE/REPO/bench.json
```

Every side gets its best case, so this compares tools, not models:

- *Rounds* are requests to the model, the last one (its answer) included.
- *Written* is what the model writes in calls, *returned* what tools send back, and *carried* what is sent again with
  every round, without the agent's own system prompt.
- Claude's tools are emulated: `Grep`, `Read` of 20 lines around each change, `Edit` with the shortest text that is
  unique, and `Bash`. Knowing those lines beforehand is more than a real model does. "One call a round" is what
  models mostly do with such tools; "batched" sends everything that does not depend on an earlier result together.
- The older worker tools have no edit: a file is read and written whole.

### Repeated failures in the usage report

With usage recording enabled, `ringo do --report` counts retries where consecutive
calls in the same reader failed with byte-identical scripts and text replies.
A success, changed input or output, picture, new reader or restarted process
breaks the sequence. A note that a background command ended is not part of the
reply compared. Only the boolean is logged. Older rows contribute no
retries. Timing differences can hide retries, and a deliberate retry can match.
This observation neither changes the reply nor stops a call or starts a model.
