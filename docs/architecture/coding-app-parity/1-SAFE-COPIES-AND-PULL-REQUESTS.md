# 1. Safe copies and pull requests

[Back to the plan](../CODING-APP-PARITY-PLAN.md) · Next: [alerts and mentions](2-ALERTS-AND-MENTIONS.md)

**Status:** not built. **Needs:** nothing first.

**Goal:** work an agent finished is never lost, can be taken in parts, and reaches a pull request from inside Ringo.

## What is there today

| Thing | Where |
| --- | --- |
| A copy is made detached, on a commit no branch points at, holding the folder *with* its uncommitted changes | `launch` path in `cli/src/lib.rs` (`"worktree", "add", "--detach"`), fields `Job::worktree` and `Job::base` |
| See, take, throw away | `Session::diff`, `apply_with_override`, `drop_worktree` in `cli/src/lib.rs`; `Cmd::Diff`, `Apply`, `Drop` in `cli/src/tui.rs` |
| A turn in the folder keeps the files before and after it as git trees | `Job::before`, `Job::after` |
| What a restart carries | `Session::keep` writes `resume.json`. It holds no jobs, so no copies |
| Protected paths | `Guardrails::protected_hits` in `cli/src/guardrails.rs` |
| `gh` sign-in | `connect_github_interactive` and `probe_github` in `cli/src/connect.rs` |

`cli/src/worktree.rs` is **not** part of this. It serves `ringo orchestrate`, and its cleanup skips a worktree that is on
a branch.

## Pull request 1.1: copies survive

- `resume.json` gains a list of copies that were not applied: folder, base, agent, title, how the turn ended, and which
  files were already taken. An older file without the list still opens.
- After `/restart` or `--resume` they are finished jobs again. Job numbers start at 1 in every shell and a job's number
  is its place in `Session::jobs`, so they get new numbers, and the screen says the old one: `#1 codex (was #4)`.
- They are not counted in `/usage` again, and add nothing to the record agents are sent.
- A copy whose folder or base is gone is named once and left out.
- `/quit` names the copies that wait and says that `ringo --resume` brings them back. It does not block.
- `/drop N` refuses when the change was not applied, and says `/drop N --force` does it. That is how `/quit --force`
  already works. A copy with no change goes at once.

## Pull request 1.2: take part of a change

| Typed | Result |
| --- | --- |
| `/diff N` | The files, each with lines added and removed |
| `/diff N PATH` | That file's change, its hunks numbered |
| `/diff N --all` | The whole patch, as `/diff N` prints today |
| `/apply N` | All that is left |
| `/apply N PATH...` | Those files |
| `/apply N PATH:1,3` | Those hunks of one file |

- `Job::applied` is a yes or no today. It becomes the set of what was taken, so a second `/apply N` takes the rest. The
  overlap warning uses the same set.
- List with `--no-renames --name-status -z`, and pass paths with `git --literal-pathspecs`, so `a*b` or a name with a
  space is only itself. A rename is two rows that name each other.
- Hunks are for text files that exist on both sides. New, deleted, renamed and binary files, and mode changes, go whole.
- The hunk numbers belong to the patch that was shown. If the copy changed since, refuse and show it again.
- Guardrails check what is being applied, not the whole change.
- Check first, then apply. A refusal leaves the folder, the index and the job as they were.

## Pull request 1.3: comments that go back

`/note N PATH:LINE TEXT` keeps a comment. `/note N` lists them. `/note N send` sends them all as one turn.

- Each is sent as the path, the line, the text of that line in the change, and the comment.
- The turn works **in the same copy** and goes on with the same conversation. Nothing does this today: only helpers go
  on with an earlier one (`going_on` in the launch path). This is the largest piece here, so it comes last of the three.
- Notes are kept beside the job and survive a restart.

## Pull request 1.4: commit

`/commit N [NAME]` puts job N's change on a new branch, `ringo/NAME`. The name defaults to a short form of the task.

1. The change is from `base` to the copy's files, or from `before` to `after` for a turn in the folder.
2. The branch starts at the commit the folder was on when the job began. A copy has it, as the parent of its base. A turn
   in the folder keeps only file trees today, so it must start keeping that commit too.
3. If the folder had no uncommitted changes then, the new commit holds the result's files.
4. If it had some, **they must not be in the commit.** Merge the change onto the job's starting commit with
   `git merge-tree --write-tree --merge-base=BASE HEAD_THEN RESULT` (git 2.40 or later). A conflict means the change
   depends on them: refuse, and name the files. When it works, say that the branch does not hold the uncommitted work.
5. Create the branch with `git update-ref` so that an existing one is refused. Do not touch the owner's index, files or
   checked-out branch.

- The commit is the owner's: their name and email, their signing setting, no added trailer. The message is shown first.
- **No commit hook runs.** A hook kept in the project, as husky does, is a file the agent can have changed, and it would
  run with the owner's rights. Say so on the result line.

## Pull request 1.5: push and pull request

| Typed | Result |
| --- | --- |
| `/push N` | Shows remote, branch and commits, asks, then pushes |
| `/pr N` | Shows title, text and base, asks, then opens it. Afterwards: its state, reviews and checks |
| `/pr N logs` | The failed steps' logs, cut to the last lines that fit |
| `/pr N fix` | Sends the failed logs and open review comments to the agent, as `/note` does |
| `/pr N rerun` | Asks, then runs the failed jobs again |
| `/pr N watch` | Tells when checks end or a review comes |

- Push the full name to the full name, never with force, and never to the default branch.
- `gh pr create` offers to push or fork when a branch is not on the remote. Always pass `--head`, which
  [stops that](https://cli.github.com/manual/gh_pr_create), with `--base`, `--title` and `--body-file`.
- Read JSON, never the printed table: `gh pr checks --json name,state,bucket,link`. `bucket` is `pass`, `fail`,
  `pending`, `skipping` or `cancel`. [Exit code 8](https://cli.github.com/manual/gh_pr_checks) means still pending, not
  failed. A value not on the list is shown as it came and counts as neither pass nor fail.
- Every call runs off the drawing thread, with no input, a time limit, `GH_PROMPT_DISABLED=1` and
  `GIT_TERMINAL_PROMPT=0`, and in a session of its own. Without that last part, ssh asks for a passphrase on the terminal
  and spoils the screen.
- Watching asks every 30 seconds at first and slows to every 5 minutes. It ends when the checks end, the pull request
  closes, 2 hours pass or the shell quits. It uses the loop's deadlines (`next_poll_wait`), not a thread that sleeps.
- Logs and comments are other people's text. They are marked as such for the agent, cut to a size, and `{#N}` or `@file`
  in them is not expanded.
- No merge command. That stays on GitHub.

## Tests

Real git in a temporary folder, and a stand-in `gh` on `PATH` that records what it was called with.

- A restart after each step of: finish, take one file, note, commit, push, open.
- The folder dirty at the start: the pushed commit does not hold those lines. **This is the most important test here.**
- Names with spaces, quotes, `*`, a leading `-` and characters outside ASCII. A rename, a binary file, an empty file.
- A patch that does not fit leaves every byte of the folder and index as it was.
- `gh` missing, signed out, slow, and printing something that is not JSON.
- With nothing being watched the idle wait is unchanged.

## What I will check

- [ ] No path loses a change without `--force`: quit, restart, drop, a failed apply, a crash after the copy was made
- [ ] Uncommitted work cannot reach a commit or a push, and a test proves it
- [ ] Nothing leaves the machine before a yes to the exact remote, branch and text
- [ ] The owner's index, branch and stash are the same before and after `/commit`
- [ ] No hook or program from the change runs
- [ ] `worktree.rs` is unchanged
- [ ] `SHELL.md`, the user guide and `/help` say what the commands now do
