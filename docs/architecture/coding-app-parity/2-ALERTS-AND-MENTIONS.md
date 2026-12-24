# 2. Alerts and mentions

Before: [safe copies and pull requests](1-SAFE-COPIES-AND-PULL-REQUESTS.md) · [Back to the plan](../CODING-APP-PARITY-PLAN.md) ·
Next: [plan, build and fork](3-PLAN-BUILD-AND-FORK.md)

**Status:** built. **Needs:** nothing first. Small enough to be built beside file 1.

**Goal:** the owner can look away and be called back, can point at a file instead of describing it, and can find an old
conversation.

## What is there today

- No bell and no notification. The only use of the bell character is to end the clipboard sequence (`cli/src/tui.rs`).
- `@` completes agents, `@auto` and `@all` (`menu` in `cli/src/tui/commands.rs`).
- `{#N}` is replaced by job N's reply and change (`Session::expand` in `cli/src/lib.rs`), and the shell shows what was
  added. Mentions follow the same pattern.
- `cli/src/imports.rs` already reads `@path` in a project's `CLAUDE.md`, and refuses links that leave the project.
- `ringo --resume` lists the newest ten conversations of this folder, by the owner's latest message (`kept` in
  `cli/src/lib.rs`).
- `clipboard` in `cli/src/images.rs` works on macOS only. `/attach PATH` works everywhere.

## Pull request 2.1: alerts

| It alerts when | It says |
| --- | --- |
| A turn ends, and no line waits to start | `Ringo: claude finished · my-project` |
| A turn fails or meets a limit | `Ringo: codex stopped · my-project` |
| An agent waits for a yes | `Ringo: claude needs you · my-project` |

- **Only when the owner is away.** Ask the terminal for focus events. While it has focus, stay quiet. A terminal that
  never reports focus counts as unknown: alert only for a turn that took 20 seconds or more, and always for a question.
- `/alerts off|bell|notify`, remembered. The default is `bell`.
- `notify` sends OSC 9, which [iTerm2 documents](https://iterm2.com/documentation-escape-codes.html). `OSC 9 ; 4` is a
  progress bar there, so the text must always start with a word. Where it is not known to work, ring the bell instead.
- **The text never holds the task, a reply, a command or a file name.** It can show on a locked screen. Control
  characters in the project's name are removed.
- Several within 2 seconds become one. Nothing is sent when output is not a terminal, or for helpers and peer questions.
- Turn focus reporting off again on quit, on a crash, and while sign-in or an update has the terminal.

## Pull request 2.2: `@file`, `@dir` and `@diff`

| Typed | The agent is told |
| --- | --- |
| `@src/lib.rs` | That the owner means this file, and its number of lines |
| `@src/lib.rs:40-80` | The same, and those lines' text |
| `@src/` | The names in it, 200 at most |
| `@diff` | The uncommitted changes: the text when it is small, else the files with counts |

- **An agent's name always wins.** `@codex` is the agent even when a file has that name; `@./codex` is the file.
- A word is a mention only when it stands after a space or at the start and names something that exists. So
  `me@example.com`, `@types/node` and `@Override` stay as typed.
- By default the **path** is sent, not the text. Agents read files with their own tools, and text sent twice costs twice.
  Whether sending short files whole saves tokens is a question to measure, not to assume.
- Only the owner's own typed words are expanded. Never a reply, a peer's question, a log, a review comment, or the text a
  `{#N}` or another mention brought in.
- Refuse, with the reason and before any call: a path outside the project after links are followed, a folder with a `.git`
  of its own, something that is not a file or folder, and what `sight::is_secret` names. Open first and check what was
  opened, as `imports.rs` does, so a link cannot be swapped in between.
- Everything mentions add to one line stays under 32 KB. What does not fit is named, not cut in silence.
- The line under the message says what was added and its size.

**The menu.** `@` lists agents first, then files that match. In a git project the names come from
`git ls-files --cached --others --exclude-standard`, read once off the drawing thread when `@` is first typed and again
after a turn changed files. Outside git, stop at the limit `fits_store` uses. Secret files are not offered.

## Pull request 2.3: paste a picture on Linux and Windows

- Linux: `wl-paste --type image/png`, else `xclip -selection clipboard -t image/png -o`. Windows and WSL: PowerShell.
- Keep the 5 second limit, the 20 MB limit and the check of the first bytes that macOS has. Stop reading at the limit.
- Say which tool to install when none is there. Read only on Ctrl-V or `/attach clipboard`.

## Pull request 2.4: find an old conversation

`ringo --resume WORDS` and `/find WORDS` search the saved text of every project's conversations, newest first, with the
project, the date and the line that matched. `/name TEXT` gives the present one a name.

- Search when asked. Do not keep an index until a search is measured to be too slow: one real folder holds over 15,000
  sessions, but only 21 that can be resumed.
- Choosing one from another project says which folder it belongs to, and how to open it there. It does not change folder.

## Tests

- Alerts: each event, with focus, without, and unknown; two at once; a project name with escape codes in it; no output
  when not a terminal.
- Mentions: every row above, an agent and a file with one name, a link out of the project, a link swapped after the check,
  a huge file, bytes that are not UTF-8, a name with spaces, and a message pasted with `@` words in code.
- A line without mentions is sent byte for byte as before.
- Menu: 50,000 files do not delay a key press. Idle wake-ups are the same as before (`scripts/bench_idle.py`).
- Search: a damaged file is skipped and counted, and a name with escape codes is shown clean.
- Pictures: stand-in tools that work, hang, are missing, and print something that is not a picture.

## What I will check

- [ ] An alert shows nothing private
- [ ] No file outside the project can be sent, also through a link
- [ ] Text the owner did not type is never expanded
- [ ] Existing uses of `@` still work, and an ordinary line is unchanged
- [ ] Nothing polls for focus, files or the clipboard
