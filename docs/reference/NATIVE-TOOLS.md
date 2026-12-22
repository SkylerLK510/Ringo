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

**Status: experimental, off by default.** It has been compared offline only (see [Measuring it](#measuring-it)). How
well a live model uses it, and what that saves on a real task, is not measured yet.

## Turning it on

Claude Code file rules and hooks do not cover this MCP tool. Ringo keeps Claude’s built-in tools when it detects permissions or hooks in user or project settings. Leave the feature off if you rely on managed policies or custom settings outside those files.

- **In the shell**: start Ringo with `RINGO_NATIVE_TOOLS=1` (`true`, `yes` and `on` work too). Claude and Codex then get
  the tool as the MCP server `ringo_work`, and `@ollama` gets it in place of its older JSON tools. Without the variable
  every agent is started with exactly the arguments and prompts it had before.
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

## The steps

| Step | What it does |
| --- | --- |
| `show TARGET...` | A file (its outline when it is long), a folder, `path:10-40`, `path:1-9,40-60`, `path#name`, `path#a,b,c`, or only the name of a function or type |
| `find TEXT [in PATH...]` | Literal text, or `/regex/`. Each hit comes with the function it is in. With <code>&#124; show</code> at the end, those functions are printed |
| `refs NAME [in PATH...]` | Where a name is declared and what uses it, code before tests before prose |
| `edit TARGET OLD ==> NEW` | Changes one place. `TARGET` narrows it to a file, a symbol or lines |
| `edit TARGET <<END` | The lines up to `END` replace the symbol or the lines named, or hold the old text, a line `==>` and the new text |
| `after TARGET <<END`, `before TARGET <<END` | Inserts |
| `write PATH <<END` | A new file, or a full rewrite |
| `delete TARGET`, `move A B`, `undo` | `undo` takes back the last call that edited something |
| `diff` | What differs from the last commit |
| `run COMMAND` | A shell command. Long output is kept whole as `@N` and shown cut; `show @3:50-90` prints the rest |

The parser also accepts what models already write: `*** Begin Patch` envelopes, unified diffs, SEARCH/REPLACE blocks,
and `cat`, `rg`, `grep` and `sed -n 10,20p` as steps.

## What it promises

- **Text goes in as written.** Two things are changed, each with a note in the reply: a method replaced by name keeps
  its indent when it was sent at column zero, and a `\n` typed in the *code* of a one-line edit (where it means
  nothing) is a line break. Inside a string it stays two characters.
- **Line numbers keep their meaning.** A number is the line it was shown on, also after edits above it. Ringo's own
  edits are followed by an exact record; changes made by others by comparing the texts. When the line itself is gone
  the edit is refused, and the refusal shows the lines that are there now.
- **An edit stays where it was sent.** Text that is not in the lines or the symbol named, but somewhere else in the
  file, is not changed: the refusal says where it is.
- **Good edits land though another fails.** The reply names the one to send again. A `run` after a failed edit is not
  started.
- **Nothing is left out silently.** What does not fit is named by the address that shows it, and a step there was no
  room for is named as not done. A reply takes about 24 KB; code asked for by name or lines may take it to 38 KB, below
  the size at which Claude Code and Codex cut a result.
- **On systems with /bin/bash, Ringo checks the last pipeline.** `run cargo test | tail -3` says that `cargo test` failed, though `tail` ended well. Earlier pipelines and other shells rely on the final exit status. A search with no matches and a pipe closed by its reader are allowed.

## What it may touch

- `show`, `find`, `refs` and `diff` stay inside the folder. What Git ignores is left out unless its path is named.
- Edits need `--edit`. They stay inside the folder, never follow a link out of it, never touch `.git`, and are refused
  for a path an always-ask rule names. In the shell a turn gets `--edit` exactly when it may edit.
- Commands need `--run`, or `--allow RULE` for each kind of command. Through the shell:

  | Agent | `run` |
  | --- | --- |
  | Claude | Only commands the owner allowed for the session (`Bash(...)` rules); its own Bash asks for the others |
  | Codex | Never: the server is outside Codex's sandbox, so Codex uses its own shell |
  | `@ollama` | As its `run_command`: auto mode with `RINGO_LOCAL_COMMANDS=1` |

- With the tool on, Claude's `Grep` and `Glob` are taken away, and `Edit` and `Write` in a turn that edits, so that one
  set of tools does the work. `Read` stays (images, PDFs, notebooks), and so does `Bash`.
- Mounting the server takes Claude's read turns out of `--safe-mode`, as any MCP server does.

## Limits

- Claude's subagents share the conversation's server, and with it the memory of what was shown. After a subagent
  edited, `show` again before going by line numbers.
- A file is compared with what was read right before it is replaced, not locked: a change another program makes in that
  same moment can still be lost.
- Symbols are found by patterns, not by a compiler. `refs` can miss a macro-made use, and says "perhaps another type's"
  where a method name alone does not tell.
- Antigravity (`@agy`) does not get the tool.
- State (saved output, undo copies, shown lines) is kept in the session's folder outside the repository, private to the
  owner.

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
