# GUI fuzz fix handoff

This page is the pickup brief for defects found while fuzzing Ringo's interactive UI. The fuzz
pass did **not** change product behaviour. Fix one group at a time, un-ignore only the tests
named in that group's acceptance criteria, and leave the other ignored tests ignored.

`plans/` holds pipeline JSON (`plans/ask.json` and the rest), so this handoff lives with the
other architecture handoffs.

## What was tested

The native desktop crate named in recent pull requests (`ringo-gui`, GPUI, Changes tab) is **not
in this repository**. Pull request 268 says that crate was a separate uncommitted tree. What this
checkout ships is the full-screen terminal UI: `ringo` with no arguments, drawn by `ratatui` in
`cli/src/tui.rs`. That shell is the app this pass fuzzed.

Headless driver: `cli/tests/fuzz_tui.rs` starts the real `ringo` binary on a pty with a stand-in
`claude`, types keys, pastes, resizes, and reads the screen. Parser fuzz lives in
`cli/src/tui/commands.rs` (`parse_never_panics_on_adversarial_lines`).

```sh
cargo test --manifest-path cli/Cargo.toml --locked --test fuzz_tui -- --nocapture
cargo test --manifest-path cli/Cargo.toml --locked --bin ringo parse_never_panics -- --nocapture
```

Ignored tests are the reproducers. They assert the **expected** behaviour and stay ignored until
the matching finding is fixed.

## User-facing map

| Surface | What it is supposed to do |
| --- | --- |
| Input box | Type a line, edit with arrows / Ctrl-A/E/U/K/W, history, Shift-select, mouse drag |
| Enter | Send the line: a slash command, an `@agent` route, or a message to the current agent |
| Completion menu | While the line starts with `/` or a word starts with `@`, Up/Down/Tab choose a row |
| `?` | Show keys |
| Mouse | Wheel scrolls the conversation; drag selects and copies |
| Bracketed paste | Insert text; a pasted image path becomes an `[image:…]` marker |
| Resize | Reflow the conversation and input |
| Esc | Stop the running turn, or close the menu / selection |
| Ctrl-C / Ctrl-D | Clear the draft, or quit on a second press when the input is empty |
| Slash commands | See `COMMANDS` in `cli/src/tui/commands.rs`: help, undo, copy, export, attach, clear, compact, handoff, context, trace, compaction, separate, together, discuss, plan, fork, ask, mode, tier, model, use, agent, usage, stats, auto, review, design, research, work, task, show, diff, apply, note, commit, push, pr, drop, kill, setup, mcp, billing, connect, check, doctor, env, dev, update, schedule, restart, theme, alerts, find, name, backend, quit |
| Diff / undo / drop | `/diff N` reads the turn's saved `change.patch` after undo or drop (`cli/src/turn_patch.rs`, `Session::diff`) |

## Priority order

Fix group A first. It makes ordinary commands look dead and can turn the next line into a paid
`/ask`. Groups B–D are independent after that.

---

## Group A — completion menu eats Enter

These two findings share one cause: while the slash menu is open, Enter completes the highlighted
row and returns, even when the typed word is already a documented command.

**Hypothesis (verified in code):** `App::key` in `cli/src/tui.rs` around the menu block. Enter
runs only when `whole` is true. `whole` means some menu row's completion text equals the current
word. Rows whose usage contains a space complete to `"/cmd "` (trailing space), so the typed word
`/cmd` is never `whole`. Enter then calls `complete` and does not `submit`.

Relevant lines: `cli/src/tui.rs` `KeyCode::Enter` inside `if !entries.is_empty()`, and
`commands::menu` which appends a space when `command.usage` contains a space.

### A1. First Enter does not run bare commands that the docs say take no argument

- **Severity:** high
- **Observed:** Type `/mode` and press Enter once. The line stays in the input. The mode is not
  shown. The same happens for `/theme`, `/tier`, `/export`, `/plan`, `/task`, `/check`,
  `/alerts`, and `/attach`. A second Enter runs the command.
- **Expected:** One Enter runs a command that is valid with no further words. `/mode` shows the
  current mode, `/theme` shows the theme, `/export` writes the default Markdown file, and so on.
  Commands that still need a word (`/ask`, `/diff`, `/find`) may keep the menu, but Enter on a
  complete documented form must submit.
- **Repro:**
  1. Start `ringo` in a git project with a stand-in or real agent set up.
  2. Type `/mode` and press Enter once.
  3. Observe that the input still holds `/mode` and the conversation has no `mode:` line.
  4. Press Enter again: `mode: ask …` appears.
- **Ignored tests:**
  - `cli/tests/fuzz_tui.rs` `first_enter_runs_bare_mode_theme_export_plan_task_check_alerts_attach`
  - `cli/tests/fuzz_tui.rs` `incomplete_ask_does_not_consume_the_next_command`
- **Likely location:** `App::key` menu Enter branch, `cli/src/tui.rs`; `menu` in
  `cli/src/tui/commands.rs`. Hypothesis verified by reading those functions and by the pty repro.
- **Suggested fix (non-binding):** If the current line already parses as a complete command, Enter
  should submit. Completing on Enter is reasonable only while the word is still a prefix
  (`/mo`). Do not treat a trailing space in the completion text as "the command is unfinished"
  when `parse_in` already accepts the line.
- **Acceptance:** Un-ignore
  `first_enter_runs_bare_mode_theme_export_plan_task_check_alerts_attach` and
  `incomplete_ask_does_not_consume_the_next_command`. Both pass. Existing menu tests still pass:
  Tab still completes, and `/help` still runs on the first Enter.

### A2. A leftover `/ask` turns the next line into a paid ask

- **Severity:** high
- **Observed:** Type `/ask`, press Enter once (A1 leaves `/ask` in the input), then type `/help`
  and Enter. The shell sends `/ask /help` as an ask question and starts a `ringo ask` job.
- **Expected:** `/help` opens the guide. An unfinished `/ask` must not silently become the prefix
  of the next command.
- **Repro:**
  1. Type `/ask`, Enter.
  2. Type `/help`, Enter.
  3. The conversation shows `/ask /help` and an ask job, not the guide.
- **Ignored test:** `incomplete_ask_does_not_consume_the_next_command`
- **Likely location:** same menu Enter path as A1. The leftover draft is ordinary input, so the
  next keystrokes append to `/ask`.
- **Suggested fix (non-binding):** Fix A1 so the first Enter submits `/ask`. Pair with B1 so the
  submit reports ask usage instead of "unknown command".
- **Acceptance:** The ignored test above passes after A1 (and preferably B1) land.

---

## Group B — parser messages and leftover words

### B1. Empty `/ask` is reported as an unknown command and suggests `/task`

- **Severity:** medium
- **Observed:** `/ask` with no text, once it is actually submitted (second Enter today), prints
  `unknown or incomplete command /ask — did you mean /task?`.
- **Expected:** A message that `/ask` needs a question, for example `/ask TEXT`.
- **Repro:** Type `/ask`, Enter, Enter. Read the error.
- **Ignored tests:**
  - `cli/tests/fuzz_tui.rs` `empty_ask_reports_ask_usage_not_unknown_command`
  - `cli/src/tui/commands.rs` `empty_ask_is_an_incomplete_ask_not_an_unknown_command`
- **Likely location:** `parse_in` in `cli/src/tui/commands.rs`. The arm is
  `"ask" if !tail.is_empty()`. An empty tail falls through to the unknown-command branch, and
  `closest_match("ask", …, 2)` returns `task`. Hypothesis verified by reading `parse_in` and by
  the pty repro.
- **Suggested fix (non-binding):** Match `"ask"` with an empty tail and return the ask usage
  string. Do the same audit for other `if !tail.is_empty()` arms (`find`, `name`, `design`,
  `research`, `work`, `backend`) so a missing argument names that command.
- **Acceptance:** Both ignored tests pass. `/ask hello` still parses as `Cmd::Ask`.

### B2. `/mode`, `/theme`, and `/tier` ignore extra words

- **Severity:** medium
- **Observed:** `/mode ask extra` sets ask mode. `/theme mono extra` sets the theme. `/tier quick
  extra` sets the tier. `/alerts off extra` correctly rejects the extra word.
- **Expected:** Extra words are rejected with the command's usage, the same way `/alerts` and
  `/check` already do.
- **Repro:** Submit `/mode ask extra` (today this needs care because of A1; type the full line).
- **Ignored test:** `extra_arguments_on_mode_theme_and_tier_are_rejected`
- **Likely location:** `parse_in` arms `"mode"`, `"theme"`, `"tier"` read one word with
  `words.next()` and never check that the iterator is empty. Hypothesis verified in
  `cli/src/tui/commands.rs`.
- **Suggested fix (non-binding):** After reading the allowed words, reject a leftover token with
  the existing usage error.
- **Acceptance:** The ignored test passes. `/mode ask`, `/theme mono`, and `/tier quick` still
  work. `/alerts off extra` still errors.

---

## Group C — export paths

### C1. Quoted `/export` paths keep the quote characters

- **Severity:** medium
- **Observed:** `/export "out dir/session.md"` reports success and writes
  `project/"out dir/session.md"` (a directory whose name begins with `"`). The unquoted form
  `/export out dir/session.md` correctly writes `project/out dir/session.md`.
- **Expected:** Quotes are shell-style grouping, as they already are for `/attach` and
  `/diff`. The file is `out dir/session.md`.
- **Repro:**
  1. `/help` so the conversation is non-empty.
  2. `/export "out dir/session.md"` (press Enter until the line submits).
  3. List the project directory.
- **Ignored test:** `export_quoted_path_with_spaces_writes_the_unquoted_file`
- **Likely location:** `Cmd::Export` in `App::run`, `cli/src/tui.rs`. The path is
  `PathBuf::from(&p)` with no unquoting. `/attach` already unquotes through
  `ringo_cli::images::path`. Hypothesis verified by the pty repro and by reading the export arm.
- **Suggested fix (non-binding):** Reuse the same unquote / `split_words` path used by attach and
  diff. Keep unquoted paths with spaces working.
- **Acceptance:** The ignored test passes. `/export` with no path still writes
  `ringo-session-<stamp>.md`. `/export ../escaped.md` is a separate policy question: this pass
  saw it write beside the project; do not change that unless the owner asks.

---

## Group D — diff view bounds

### D1. `/diff N --all` draws a replaced huge or binary saved patch in full

- **Severity:** medium
- **Observed:** After a turn writes `change.patch`, overwrite that file with 200_000 `A` bytes
  plus a binary prefix, then run `/diff 1 --all`. The shell stays up, but the conversation fills
  with those bytes. `Session::diff` uses `String::from_utf8_lossy`, so binary data is also shown
  as replacement text.
- **Expected:** The diff view refuses, truncates, or summarises a patch that is binary or larger
  than a documented bound, and says that it did so. It does not paint hundreds of kilobytes into
  the transcript.
- **Repro:** See `diff_all_bounds_or_rejects_a_huge_binary_saved_patch` in
  `cli/tests/fuzz_tui.rs`.
- **Ignored test:** `diff_all_bounds_or_rejects_a_huge_binary_saved_patch`
- **Likely location:** `Session::saved_patch` / `Session::diff` in `cli/src/lib.rs`, and the
  `DiffTarget::All` arm in `App::run`. Hypothesis: the loader returns the whole file and the TUI
  prints it. The unbounded draw was observed on the pty; the exact truncation point was not
  measured beyond "the screen filled with `A`".
- **Suggested fix (non-binding):** Cap the bytes shown by `/diff N --all`, detect binary patches,
  and point at the saved file. Keep `/diff N` summary working.
- **Acceptance:** The ignored test passes. A normal text patch still shows in full when it is
  under the cap. Undo still leaves `/diff N` able to show `made.txt`.

---

## Not bugs, or not verified as product defects

- **Native `ringo-gui`:** not in the checkout, not on any fetched branch, and not in the owner's
  public repositories. Desktop screens, the Changes tab, settings coats, and GPUI resize/focus
  were not exercised.
- **`/theme pink` reporting `theme: mono`:** this VM sets `NO_COLOR=1`. `Theme::named` returns
  mono when depth is mono. The harness unsets `NO_COLOR`. Re-check on a colour terminal before
  filing a theme bug.
- **`systemd-inhibit` / `Broken pipe` on `/usage`:** the stand-in `claude` does not implement
  the plan-limit probe. Not treated as a UI defect.
- **Deleting `change.patch`:** `/diff 1 --all` still rebuilt the patch from snapshots. That
  matches `Session::saved_patch`. Corrupting `turn.json` after the patch was already gone
  produced `#1 has no saved patch`.
- **`/diff 1 made`:** correctly refused a filename prefix (`#1 did not change made`).
- **Resize to 1×1, 5_000-character paste, unknown commands, missing jobs, Esc during a turn,
  Ctrl-C twice:** the shell stayed up. No crash was found in those paths.
- **Parser fuzz:** `parse` did not panic on the seeded adversarial lines in
  `parse_never_panics_on_adversarial_lines`.

## Areas not exercised

- The uncommitted GPUI desktop app, including its Changes tab, coats, first-launch, and search.
- Real Claude / Codex / signed-in quota cards, permission prompts from a live agent, and image
  clipboard paste (`wl-paste` / `xclip` were not driven).
- Windows and macOS terminals; this pass ran on Linux ptys only.
- Concurrent GUI + terminal sessions on the same state folder.
- VoiceOver / accessibility.
- `cargo-fuzz` coverage-guided runs; this pass used deterministic pty and parser fuzz only.

## How to close a finding

1. Read the ignored test and this page.
2. Change product code only for that group.
3. Un-ignore the named tests and run them.
4. Run `python3 -m unittest discover -s tests -t . -q` and
   `cargo test --manifest-path cli/Cargo.toml --locked --test fuzz_tui`.
5. Leave every other ignored finding ignored.
