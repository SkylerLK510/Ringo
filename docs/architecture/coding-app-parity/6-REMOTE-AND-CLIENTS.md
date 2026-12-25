# 6. Other machines and other clients

Before: [secrets and schedules](5-SECRETS-AND-SCHEDULES.md) · [Back to the plan](../CODING-APP-PARITY-PLAN.md)

**Status:** not built. **Needs:** 6.1 to 6.4 need 1.1 (copies survive). 6.5 needs an owner decision and the
[shared core](../DESKTOP-APP.md#the-shared-core) of the desktop plan.

**Goal:** `/env use NAME` makes turns really run there, and later another program can show and steer the same conversation.

These are two projects. The first is useful without the second.

## What is there today

- `cli/src/workspace.rs` saves SSH, Docker, Podman and cloud targets, finds hosts and containers, and asks Docker or Podman
  whether a container runs. For SSH it says "reachability unknown".
- `/env use` adds a few lines to the prompt (`prompt_context`). Agents still start on this machine, in this folder.
- Every vendor's stream already goes over the child's input and output, which SSH and `docker exec -i` can carry.
- Undo and copies run git through `SnapshotStore::git_command` in `cli/src/snapshot.rs`. That is one place to change, but
  not the only one: `git()` is called directly in many others.

## Part one: run it there

**The agent's own program runs on the other machine**, installed and signed in there by its owner. Ringo here sends the
turn and reads the stream. Ringo never copies a login or a token to it. The other way, an agent here whose commands run
there, would need every file tool to be Ringo's own.

### Pull request 6.1: one place that starts programs

Agents, git and checks start through one type that says where they run. Only "here" exists yet, and nothing changes:
the same programs, arguments, environment and folders, which a test records before and after. This is the largest and
dullest part. It must not be mixed with the others.

### Pull request 6.2: containers

`docker exec -i` and `podman exec -i`, in a container that is already running. Turns, `/undo`, `/diff` and stop.

- Pass arguments as they are, without a shell. Name each variable that goes in. No others go.
- Ending `docker exec` does not end the program inside. Start it so that its process group can be ended there, and check
  that it is gone.
- Say once that the container is the owner's: an agent in it can do what the container can, also to mounted folders.
- Ringo starts, stops and builds no containers.

### Pull request 6.3: SSH, read mode

- Use the owner's `ssh` with their settings and keys, with `BatchMode=yes` so it never asks on the terminal, and a time
  limit. **Never turn off the host key check.** For a new host, say to connect once by hand.
- SSH joins its arguments into one line for a shell over there. Quote each one, refuse a host that starts with `-`, and
  test names with spaces, quotes and `$`.
- `/env probe NAME`, which exists, connects for SSH too and reports: reached, folder found, git version, which agents are installed and signed in.
- When the line drops, the turn is *lost*, not failed: it may still be running. Say so, look again on reconnect, and never
  start it a second time by itself.

### Pull request 6.4: SSH, edits

- `/undo`, `/diff`, `/apply` and copies work on the files there. Ringo's state and records stay here.
- The first version leaves out what needs a `ringo` over there: peer questions, `do`, its sandbox and strict mode. The
  agent's own sandbox and prompts are used. When strict mode is on, refuse and do not quietly go without it.
- `/env use` is shown at the head of the screen the whole time. A line typed for one place never goes to another: if the
  place changed after it was typed, it waits and asks.
- `ringo check` there runs the project's checks there, and the receipt names the place.
- Conversations belong to a place. An agent's thread on one machine is not resumed on another. It starts from the record.

Cloud targets stay as notes. They have nothing to connect to.

## Part two: other clients

### A decision comes first

The desktop plan [turned down a background service](../DESKTOP-APP.md#decisions): it is a second program to version and
secure. Reasons to look at it again are a phone or web client, or a turn that goes on after its window closes. Schedules are
no longer a reason: the system's timer runs them ([5.5](5-SECRETS-AND-SCHEDULES.md#pull-request-55-with-ringo-closed)). If
neither is wanted soon, stop after 6.4.

### Pull request 6.5: `ringo serve --stdio`

One client, one message a line, over input and output. It ends when they close.

- It carries the desktop plan's `Command`, `Frame` and `Effect`, and no second set of rules. So it cannot start before
  that core exists.
- The first message holds the protocol version. One that is not known is refused with both versions named.
- A frame replaces the one before. A client that was away gets the present one and asks for the entries it missed.
- From another machine it is `ssh HOST ringo serve --stdio`. SSH does the encryption and the sign-in, so **Ringo opens no
  port and invents no pairing code.**
- `/mode full` stays something a person types at that machine. A client cannot send it.
- An answer to a question names it. With several answers the first counts, and the others are told.
- It does not start under `RINGO_CHILD`.

Only after that, and on its own decision: a socket for one user on the same machine, so that several clients attach and
turns go on without any. A web or phone client needs its own security design and is not part of this file.

Dev server files, a language-server bridge, a preview browser and voice were in the draft. They stay out. Commands in the
[background](../../reference/NATIVE-TOOLS.md#commands-in-the-background) already run a dev server and wait for its output.

## Tests

- 6.1: the recorded starts are the same for every agent and mode, and the parity gates pass.
- A real container and a real `sshd` on this machine, in a job that is skipped where they are missing and says so.
- The line cut before, during and after an edit; the other machine's disk full; git missing there; a wrong host key.
- After a stop, no process of the turn is left there.
- For 6.5: a client that is too old, sends half a line, never reads, and leaves in the middle of a turn.

## What I will check

- [ ] No login, token or key goes to the other machine
- [ ] A lost line never means a turn that runs twice, or one shown as stopped that still runs
- [ ] The place is always on screen, and no edit can land in the wrong one
- [ ] The host key check is on everywhere
- [ ] 6.1 changes no behaviour, and is a pull request of its own
- [ ] No port is opened
