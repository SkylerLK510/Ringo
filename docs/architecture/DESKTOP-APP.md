# Ringo desktop app

**Status:** design proposal, 23 December 2026. No app code exists yet. Code references are to `main` at `78649cd`.

Ringo gets a native Mac window that starts fast, stays quiet when nothing runs, and holds the same conversations as
the terminal. This page covers how it is built and in what order. How it looks is on the
[visual page](desktop-app/index.html), which is one HTML file: download it and open it in a browser. You can switch
coats, day and night, and what the agents are doing.

| Siamese, day | Pink, day |
| --- | --- |
| ![The Siamese window: cream centre, brown edges, two agents at work and Ringo on the message box](desktop-app/siamese-day.png) | ![The same window in Pink](desktop-app/pink-day.png) |

## Decisions

| Decision | Why | Turned down |
| --- | --- | --- |
| Draw with gpui, from Ringo's own fork, on Metal | A streaming frame costs about 0.5 ms of processor time, and the app carries no browser | Electron and Tauri. A web view brings its own processes and its own idle cost |
| Link `ringo_cli` into the app | No server, port or protocol between the window and the engine | A background service. It would keep turns alive through a window crash, but adds a second program to version and secure |
| Move the conversation rules into one shared core | A fix to queueing or handover reaches both front ends | Copying the rules into the window |
| Fill in the first screen for people, and sign in through each provider's own program | Someone with a working agent can type at once, and Ringo never holds a login | A form for keys or passwords, and a setup wizard with steps |
| Give each open thread one owner on its own background thread | Git and shutdown can block for longer than a frame | A shared lock. The window would wait on it during a git snapshot |
| Send the window the current picture, newest wins, and let it read finished entries from disk | Unread pictures cannot pile up, and a missed one never matters | Sending changes. They have to be merged, and a window that falls behind has to be rebuilt |
| Mac first, on macOS 14 or later | One platform makes the speed goals testable. From macOS 14, gpui can stop the display timer when nothing changes | Windows and Linux at the same time. gpui supports both, so they can follow |

## Connecting providers

The first launch is one screen that is already filled in. While the window opens, Ringo looks for the agents on the
Mac and checks who is signed in. If one is ready, the owner can type at once. The same screen sits in Settings, and
the list is the `agents.json` the terminal already uses, so agents set up there are ready here.

![The first launch: Claude is ready, Codex has a Sign in button and Antigravity an Install button](desktop-app/first-launch.png)

| What Ringo finds | The row says | One click |
| --- | --- | --- |
| Signed in | Ready, and the plan if the program reports it | Nothing to do |
| Installed, signed out | Sign in | Opens the provider's own page. The row turns ready by itself and Ringo comes back to the front |
| Not installed | Install | Shows the provider's own install command, runs it after a yes, then goes on to signing in |
| A local model | Optional | Picks a model. It is never chosen for the owner, as today |
| A program Ringo does not know | Add | Takes its command. It works only in its own copy of the folder, as today |

### How each one signs in

| Provider | Start | How Ringo knows it is done |
| --- | --- | --- |
| Codex | `account/login/start` on its [app server](https://learn.chatgpt.com/docs/app-server) returns the page to open | `account/login/completed`. At launch, `codex login status` |
| Claude | Ringo starts the unmodified `claude auth login`, which opens Anthropic's page. If it needs more, it opens in Terminal | The program ends, then `claude auth status` |
| Antigravity | `agy acp` lists its sign-in methods, and the [protocol](https://agentclientprotocol.com/protocol/authentication) has an `authenticate` call | The answer to that call. Signed out, it refuses a session with `Authentication required` |
| Grok | Its own first start, in Terminal | It cannot be asked. The row says so, and the first turn tells |
| Ollama | Nothing to sign in to | Its local server answers |

### Rules

- **Ringo never holds a login.** The contract has no field for a password, code, token or key. Anthropic
  [does not let other apps offer Claude.ai login](https://code.claude.com/docs/en/legal-and-compliance), but a
  person may sign in to the unmodified Claude Code with their own plan. So the Claude button reads "Open Claude Code
  to sign in", and nothing in the window looks like a Claude login.
- **The programs are found the way the terminal finds them.** An app opened from Finder or the Dock gets the search
  path `/usr/bin:/bin:/usr/sbin:/sbin`. With that path, none of the four agents installed on the test Mac was found.
  `installed` (`lib.rs:2033`) only reads that path, so the window would offer to install what is already there.
  Ringo asks the login shell for its path once, in the background and with a time limit, and also looks in the usual
  install folders. Agents get the same path, since they need `node` and `git` too.
- **Slow is not signed out.** Today a status check that takes over three seconds counts as "not signed in"
  (`lib.rs:7243`). It becomes `Trouble`, with a button to check again.
- **A line can go first.** A line for a provider that is not ready waits in the queue and goes out once it is. If
  the owner cancels, it comes back to the message box. It never goes to a different provider by itself.
- **It asks where it matters.** The `@` list shows providers that are not connected, with a Connect button. When a
  plan runs out and nobody can take over, the offer is to connect someone. When a login expires during a turn, the
  thread keeps the line and asks for a new sign-in.
- **Nothing installs quietly.** The exact command is on screen before it runs, and Ringo never asks for an
  administrator password.

```rust
/// One per app, shared by every thread. It has no field for a password, code, token or key.
pub enum ProviderCommand {
    Check(Agent),
    Install(Agent), // only after the owner has seen the command
    SignIn { agent: Agent, method: Option<String> },
    Cancel(Agent),
    Add { name: String, command: Vec<String> },
    Remove(Agent),
}
pub struct ProviderView { pub agent: Agent, pub state: ProviderState, pub methods: Vec<(String, String)> }
pub enum ProviderState {
    Checking,
    Missing { install: String },
    Installing { last_line: String },
    SignedOut,
    SigningIn,                      // the provider's own page is open
    Ready { plan: Option<String> },
    Unchecked,                      // no way to ask, so its first turn will tell
    Trouble { why: String },        // a check, install or sign-in failed, and why
}
impl Providers {
    pub fn send(&self, command: ProviderCommand) { todo!() }
    pub fn view(&self) -> Option<Arc<Vec<ProviderView>>> { todo!() } // complete, newest wins
}
```

## The shared core

`Session` already runs agents without a screen. The rules around it live in `App` in `cli/src/tui.rs`, next to the
drawing code. They move to `cli/src/conversation/`, and both front ends use the same type.

```text
agents -> Session -> Conversation -> Frame -> terminal, called directly
                                          -> Port -> window, on its own thread
```

This is the public contract. It type-checks against stand-ins for the existing types. Nothing behind it is written.

```rust
/// What a front end may ask for.
pub enum Command {
    /// A typed line, and the only route to `/mode full`.
    Send { text: String, images: Vec<PathBuf>, seen: Seen },
    Draft(String),
    Decide { ask: AskKey, decision: Decision },
    Handover { offer: OfferId, accept: bool },
    Stop(TurnId),
    Undo(TurnId), // refused unless it is `State::undo_next`
    Apply(TurnId),
    Drop(TurnId),
    ReleaseQueue { run: bool }, // after a restart: start the waiting lines, or give them back
    SetMode(SavedMode),
    SetTier(Tier),
    Close,
}
/// What was on screen when Enter was pressed. A plain line, `y` or `/undo` acts on these or does nothing.
pub struct Seen { pub to: Agent, pub offer: Option<OfferId>, pub undo: Option<TurnId> }
pub enum SavedMode { Ask, Auto, Read } // no Full, so no picker or saved file can turn it on

/// Names the request on screen, so a late click cannot answer the one behind it.
pub struct AskKey { pub turn: TurnId, pub request: String }

/// What a front end draws. A newer one replaces an unread one.
pub struct Frame {
    pub state: State,
    pub len: u64,               // entries in the thread
    pub live: Vec<Arc<Entry>>,  // the last 64, plus any older entry still growing
}
pub struct State {
    pub running: Vec<Running>,
    pub queue: Vec<(LineId, Agent, String)>,
    pub holds: Holds,
    pub ask: Option<Ask>,
    pub offer: Option<Offer>,
    pub talk: Option<TalkView>,
    pub background: Vec<String>, // commands an agent left running
    pub copies: Vec<TurnId>,     // finished work copies waiting for apply or drop
    pub undo_next: Option<TurnId>,
    pub agents: Vec<AgentView>,  // set-up agents, their models and plan limits
    pub addressee: Agent,
    pub mode: Mode,
    pub tier: Tier,
}
/// Why waiting lines are not starting. Several can be true, and lines start when none is.
pub struct Holds {
    pub restarted: bool,
    pub review: Option<TurnId>,
    pub updating: Option<String>,
    pub no_slot: bool,
    pub folder_busy: bool, // another thread is working in the same folder
    pub signing_in: Vec<Agent>, // lines for these wait until they are ready
}
/// Each choice has its label, so "for this session" always shows the rule it would allow.
pub struct Ask {
    pub key: AskKey,
    pub agent: Agent,
    pub tool: String,
    pub what: String,
    pub choices: Vec<(Decision, String)>,
    pub more_waiting: usize,
}
pub struct Offer { pub id: OfferId, pub from: Agent, pub to: Agent, pub why: String }

pub struct Entry {
    pub id: EntryId,
    pub turn: Option<TurnId>,
    pub by: Option<(Agent, Arc<str>)>, // agent and model
    pub revision: u32,
    pub growing: bool,
    pub body: Body,
}
pub enum Body {
    Owner(String), Reply(Text), Thought(Text), Step(String), Output(Text), Meter(Meter), Notice(Notice), End(TurnEnd),
}
/// Blocks of 4 KB at most, shared by pointer. Only `open` grows. A final reply that differs replaces them all.
pub struct Text { pub settled: Vec<Arc<str>>, pub open: Arc<str> }

/// What only a front end can do, or asked for. Queued, never replaced.
pub enum Effect {
    GiveBack(Vec<Returned>), Insert(String), Copy(String), Theme(String), Setup, Update, Restart, Quit,
    Entries(Vec<Arc<Entry>>), Changes(TurnId, String), OpenFailed(OpenError), Closed,
}

pub struct Returned { pub to: Agent, pub text: String, pub images: Vec<PathBuf>, pub maybe_delivered: bool }

/// One per open thread, with one owner. The terminal calls it directly; the window gives it a thread.
pub struct Conversation<E: Engine = Session> {
    engine: E, journal: Journal, transcript: Transcript, queue: VecDeque<Queued>, talk: Option<Talk>,
}
impl<E: Engine> Conversation<E> {
    pub fn open(spec: OpenSpec, engine: E, wake: Waker) -> Result<Self, OpenError> { todo!() }
    pub fn apply(&mut self, seq: Seq, command: Command) { todo!() }
    pub fn poll(&mut self, now: Instant) { todo!() }
    pub fn next_wake(&self, now: Instant) -> Option<Instant> { todo!() } // None: sleep until woken
    pub fn frame(&self) -> Frame { todo!() }
    pub fn effects(&mut self) -> Vec<Effect> { todo!() }
    pub fn close(self) { todo!() }
}

/// What the window holds. No call waits on git, disk, a child process or shutdown.
impl Port {
    pub fn send(&self, command: Command) { todo!() }
    pub fn frame(&self) -> Option<Arc<Frame>> { todo!() }
    pub fn effect(&self) -> Option<Effect> { todo!() }
    pub fn read(&self, what: Read) { todo!() } // answered by an effect
}
pub enum Read { Entries(Range<u64>), Changes(TurnId) }
```

### Rules the core keeps

- **Nothing on screen can go stale.** An entry leaves `live` only after its final version is on disk, and a finished
  entry never changes. So when the window sees a gap, or loses an entry it held as growing, it reads that entry
  back. In a simulation of 2,000 random runs where the window missed most pictures, it ended exactly right every
  time. The first draft had no such rule and was wrong every time.
- **One owner.** The queue, the end-of-turn rules and the journal are private modules. A front end sends a command
  and draws a frame. It cannot reach the session.
- **A line knows why it exists.** Today Ringo spots its own retries by comparing prompt text (`tui.rs:2535-2541`).
  An `Origin` on each line replaces that, so Ringo's own words can never be recorded as the owner's.
- **An answer names its question.** `Session::decide` answers a job's oldest request (`lib.rs:6507`). With `AskKey`,
  a late click on an old question does nothing. Each front end also ignores answers for 300 ms after it first draws
  the question, as the terminal does now. Only the front end knows when that was.
- **A line carries what the owner saw.** The addressee changes when another agent speaks (`tui.rs:2030-2036`).
  `Seen` names the agent, the offer and the turn to undo that were on screen, so a slow engine cannot send a line to
  the wrong agent, or apply `y` or `/undo` to something newer. Lines given back keep their agent and images.
- **An offer and a review can both be open.** This can already happen, because the limit branch does not look for a
  running review (`tui.rs:2657-2686`). The rule becomes: accepting the offer puts the task first in the queue, and
  it starts when the review ends.
- **Nothing runs, nothing wakes.** Today the loop finds agent output and finished checks by polling (`tui.rs:79`,
  `3390`). Every reader and background worker puts its result in a channel and then calls one waker: agent output,
  checks, plan and model reads, and an agent slot that frees up in another project. In that order, because a worker
  that wakes the core before its result is ready would never be looked at again. With nothing running and no timer
  set, `next_wake` returns `None`.
- **The app points at the `ringo` binary.** `Session` starts the current executable as its tool server
  (`lib.rs:2287`). Left alone, the window would start a second copy of itself.

### Several projects

One `Session` covers one folder, so each open thread has its own. The app shares the plan limit readings and two
caps: how many agents run, and how many idle ones stay warm. The warm processes themselves stay with their thread. A
warm process holds one conversation and answers one turn at a time, and today's pool does not check whether it is
busy (`warm.rs:374-412`), because within one session it never is.

Three turns per thread stays the limit. The app-wide caps get their numbers from measured agent memory in phase 3. A
line waiting on a cap says so, and is woken when a slot frees up.

Two threads in the same folder never run turns there at the same time. The second one waits or works in its own
copy. Ringo decides which edits belong to a turn by looking at the other turns in the same session
(`lib.rs:5190-5207`), so with two sessions `/undo` could take back the other thread's work. Two terminals in one
folder have that problem today, and the app does not fix it for them.

### What a crash costs

Each thread has a folder that outlives its sessions, and one process at a time may hold it. A small intake thread
writes each sent line and the draft there before the core gets them, so a slow git call cannot delay the save. The
core notes in its journal which lines it has handled.

| What | Today | With the core |
| --- | --- | --- |
| Line just sent | Lost if it was queued | In the queue if the core had taken it, otherwise back in the message box |
| Draft, waiting lines, handover offer | Lost | Back. Waiting lines stay put until the owner releases them |
| Reply being written | Raw vendor output only | Back up to the last finished block |
| Running turn | Not shown | Marked interrupted, with a warning if its process may still be alive |
| Open permission question, full access, unhandled Stop or answer | Gone | Gone, on purpose |
| Undo for earlier turns | Gone | Gone in the first version |

Each journal record is one line, and a record that moves work from one state to another is a single record.
Accepting an offer and queueing its task cannot be split by a crash. A turn's start is written before its agent
launches, and an interrupted turn is never launched again by itself, so no turn starts twice. A line sent into a
running turn is noted before and after it is sent. If the crash falls between, it comes back marked as maybe
delivered, and the owner decides. Owner lines and the start and end of a turn are synced to disk. Anything else may
be lost if the power goes.

## Speed

One frame at 120 Hz is 8.3 ms. A release that misses a goal does not ship.

| Goal | Limit | What is known today |
| --- | --- | --- |
| Open, ready to type | 250 ms | Not measured. Compiling the graphics code at start took 201 ms the first time (5 of 5 runs), so it ships compiled |
| Every provider row filled in, after the window appears | 250 ms | Checks took 15 ms for Codex, 52 ms for Claude and 65 ms for Antigravity, and run side by side. Reading the shell's path took 38 ms. The window never waits for them |
| Key press to screen | 16 ms, 99 of 100 | Not measured. Needs a real window |
| Switch to a 10,000-entry thread | 50 ms | Drawing it: 2.4 ms processor, 0.7 ms graphics. Reading the last 64 KB: 0.2 ms from a warm cache |
| Scroll that thread | 120 fps, 99 of 100 | Not measured |
| Idle, focused | under 1% CPU, under 5 wake-ups a second | Same limits as [idle efficiency](IDLE-EFFICIENCY.md) |
| Idle, hidden | under 0.2% CPU, no graphics work | Same |
| Memory, ten threads open | 150 MB, app only | Not measured. The core keeps only what is still changing and pages the rest from disk |
| App on disk | 40 MB | The terminal program is 5.7 MB |

### Measured so far

gpui's own `realistic_ui` benchmark, on an Apple M4 Pro at 1728 × 1080 and 2x scale, without a visible window. Three
runs each. Times are milliseconds, middle value then 99th percentile.

| Case | Processor | Graphics |
| --- | --- | --- |
| Streaming into 24 messages | 0.53 / 0.91 | 0.31 / 1.1 to 1.65 |
| Streaming into 10,000 messages | 0.50 / 0.95 | 0.31 / 2.1 to 2.5 |
| Switching to a 10,000-message thread | 2.39 / 2.65 | 0.72 / 0.75 |
| Resizing the side pane, 10,000 messages | 1.12 / 1.27 | 0.71 / 0.74 |
| Redrawing everything, nothing reused | 1.07 / 1.37 | 0.72 / 0.90 |
| One small change, a caret blink | 0.50 / 0.70 | 0.40 / 0.98 |

These use plain text held in memory. Formatted replies will cost more.

Two more checks shaped the core:

- **Handing pictures to the window.** A throwaway program pushed 3 million words, 23 MB, through the design in 2.3
  seconds. The window drew about 230 of 280 pictures and ended with exactly the text that was sent. In four idle
  seconds the engine thread never woke. It tests the handoff only, not real agents or a real window. Lines typed
  while the engine was stuck were on disk within 10 ms (three runs).
- **Git snapshots.** They run on the engine's thread at the start and end of a turn (`lib.rs:3871`, `5189`). They
  took 15 to 25 ms on four repositories of 30 to 959 files and 107 ms on a made-up one of 50,000. The worst case is
  a repository with nothing staged or committed yet, where git has no index to reuse: about 1 s for 50,000 files.
  Outside git, undo is off above 5,000 files, so there is no snapshot to wait for. During a snapshot the window
  still draws and typing still works, but Stop waits and that thread's text pauses. This stays as a known limit. If
  the speed proof finds a real repository over 100 ms, snapshots move to a worker.

## Drawing rules

- Any change redraws the whole window. Only rows on screen are laid out, and unchanged text is not shaped again.
- A streaming token reshapes its whole paragraph, which is why the open block of a reply stops at 4 KB.
- gpui stops reusing drawn views while VoiceOver is on, so scrolling is measured with it on too.
- Ringo's sprite is scaled to whole pixels ahead of time, because gpui only smooths images. She moves at 10 frames a
  second, only while an agent works.
- The caret stops blinking after a few seconds. Blinking alone is an estimated 8 wake-ups a second, and the idle
  limit is 5.
- gpui does not report Reduce Motion, so the app reads that setting from macOS itself.
- gpui has no text selection, formatted-text view or multi-line input for every language. Selection and formatting
  are built on its text layout. The message box is a native `NSTextView` unless a gpui one passes the language
  tests.
- The sidebar reads an index file. One real state folder holds over 12,000 sessions, and listing them today reads
  each one.

## Build plan

Each phase ends with something to run and a gate. A failed gate stops the next phase.

| Phase | Result | Gate |
| --- | --- | --- |
| 0. Speed proof | One window replaying three recorded agent streams | Launch, key to screen, formatted text, scrolling with VoiceOver on, and idle all meet their limits. If plain text misses, the project stops |
| 1. Shared core | The ten moves below. The terminal gains crash recovery | Every existing check still holds after each move, and latency and idle results match the release before |
| 2. One good thread | First launch and providers, both coats, message box, live replies, questions, stop and undo, one agent at a time | On a new Mac account, opened from the Dock: with an agent signed in, the first message needs no setup click. Signed out, each provider needs one click and its own page. Then a day of real work without opening the terminal |
| 3. Every day | Several projects, sidebar, Changes pane, command palette, plan limits | Ten threads under 150 MB. The app-wide cap on agents is set |
| 4. Only in Ringo | Side-by-side lanes, handovers, the Done tag, `/discuss` | A handover and a crash in the middle of one both end with the right queue |
| 5. Finish | Icon, notifications, menu bar item, signed updates | All goals measured on the signed app |

Phases 0 and 1 do not depend on each other. Building gpui needs the full Xcode, because the command line tools have
no Metal compiler. The fork is pinned to one commit, and Ringo's screens stay out of it.

### Taking the core out of the terminal

The terminal looks the same after every move unless the table says otherwise. Many of its tests read private fields
of `App`. When a field moves, those tests move with it and keep what they assert. The new tests in move 1 go through
a small helper that reports what was said, queued, offered and started, so they survive every later move unedited.

| Move | What goes | What proves it |
| --- | --- | --- |
| 1. Tests first | Nothing. State tests for every branch of `after_end`, including the limit offer, which no test reaches today | The new tests pass on the old code |
| 2. End-of-turn order | `after_end` becomes `rules::after_turn`, which returns a list | Move 1's tests, `ultra_reviews_a_change_and_gives_one_turn_to_fix_it_and_no_more` |
| 3. Queue | `must_wait`, `waits`, `talk`, `dispatch`, `stop`. `Origin` replaces matching text | `a_line_waits_while_it_cannot_start`, `a_returned_line_keeps_its_owner_words_apart_from_what_it_inlined` |
| 4. Discuss, checks, reviews, limits | `Talk`, `verify_done`, `quota_done`, `reviewer`, `plans_done` | `the_agents_talk_a_topic_over_among_themselves`, `a_blocked_check_queues_ringos_own_retry_which_keeps_the_root_turn`, `the_review_goes_to_a_plan_with_room` |
| 5. Entries without styles | `feed`, `job_end`. The terminal turns entries into rows | `a_reply_grows_as_it_is_written_and_the_whole_one_replaces_it`, `rows_already_written_do_not_change_as_a_reply_grows` |
| 6. Journal | `save`, `keep`. After a crash the terminal newly shows an interrupted turn, and asks whether to start the held lines (`y`) or give them back (`n`) | `a_restarted_conversation_keeps_colours_markdown_and_reflows`, a new test that cuts the journal at every byte, and one that stops a fake engine between each record and the act it records |
| 7. Commands | `submit`, `send`, `run`, `parse` | `parses_routes_and_commands`, `full_mode_is_typed_shown_and_not_kept`, and new tests of what each command changes, since the first only covers parsing |
| 8. Answers | `answer_key` sends `Decide` | New test: a key for an old question does nothing |
| 9. Host | `set_waker`, `Port`, the intake, engine and reader threads | New tests: idle gives no wake time, a check that ends while idle still queues its retry, two threads never overlap in one folder, and a window that skips pictures ends with the right text |
| 10. Providers | `found`, `connect` and `save` from `setup.rs` become `ringo_cli::providers`. The terminal keeps its questions | New tests with stand-in programs that are missing, signed out, slow, cancelled and ready, and one with the Dock's search path |

Old saved conversations keep opening through the current code until move 6 has shipped for a release.

## Not proven yet

- Launch, key press to screen, scrolling, memory and battery. They need a real window, which is what phase 0 is for.
- The cost of formatted replies with code blocks and tables.
- How much memory a long `Session` holds per finished turn.
- Several `Session`s in one process. The code has no obvious blocker, and nobody has run it.
- Any sign-in started from an app. The Codex and Antigravity calls are documented and present in the installed
  versions, but none was run. Whether `claude auth login` works without a terminal is unknown, which is why Terminal
  is the way back.
- How Anthropic's rules apply to an app that starts Claude Code for its owner. They also say products that offer
  Claude Code may not restrict its sign-in methods, while Ringo turns away Console and API key logins today. Settle
  both with Anthropic before a release.
- That moving the rules is the larger half of the work. It is a guess.

## Not in the first version

Windows and Linux, a built-in browser, code editing, a phone app, voice and a theme editor.

API keys are left out too. Ringo removes them from every agent it starts, so a turn cannot quietly bill one. People
who only have a key would need that decision changed.
