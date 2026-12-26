# Ringo desktop app

**Status:** design proposal, 23 December 2026. The window was redesigned on 26 December 2026. No app code exists yet.
Code references are to `main` at `78649cd`.

Ringo gets a native Mac window that starts fast, stays quiet when nothing runs, and holds the same conversations as
the terminal. This page covers what the window does, how it is built and in what order. The
[visual page](desktop-app/index.html) shows all 18 screens in both coats, day and night, with Ringo's animations. It
is one HTML file: download it and open it in a browser.

| | Day | Night |
| --- | --- | --- |
| Siamese | ![Siamese by day: a cream thread bar, one open thread where Claude talks to Codex, and Ringo on the message box](desktop-app/siamese-day.png) | ![The same window in Siamese by night](desktop-app/siamese-night.png) |
| Pink | ![The same window in Pink by day](desktop-app/pink-day.png) | ![The same window in Pink by night](desktop-app/pink-night.png) |

## The window

### Threads

- **One main model per thread.** Its subagents work in the same thread. A message goes to the model or to one of them.
- **Models talk across threads.** The owner asks Claude to talk to Codex, and Codex works in a thread of its own, new or
  already open. Both models and their subagents can write to each other. Each thread shows the talk, and both can be
  open side by side.
- **They go on until they are done.** Checking in is an option: both threads pause every 10 messages and ask. It can be
  set for one talk, or in Settings for all of them. Nobody has to choose before starting.
- **The bar on the left shows who needs the owner.** A ring turns while a model works, a blue dot asks for an answer, a
  clock marks a thread that starts by itself, and a strand joins two threads that talk.

![Two threads side by side: Claude's thread on the left, and the thread where Codex and the subagents talk on the right](desktop-app/side-by-side.png)

![A check-in: both threads are paused after 10 messages, with three ways on](desktop-app/check-in.png)

### Normal and Experimental

A thread uses Normal features unless the owner picks Experimental: in Settings for new threads, or in the model menu for
one thread. An Experimental thread says so at the top, where the same choice opens, and has a flask in the bar. Nothing
else in the window changes. A change starts with the next message, so a turn that is running keeps what it began with.
[GUI modes](GUI-MODES-ARCHITECTURE.md) says what belongs in each. The choice stays hidden until there is something
experimental to try, which is step 4 there.

![An Experimental thread, with its label open: Normal, or Experimental, which can use more of the plan](desktop-app/experimental.png)

### When a model runs out

The dark card shows what is left of each plan and when it is full again. The model menu shows the same, and says when a
model that is out comes back. When that happens in a thread, its work is saved and it offers three ways on: another
model of the same plan in this thread, another vendor in a new thread, or waiting. A thread that waits starts by itself
after the reset, as long as Ringo is open and the computer is awake.

![Opus is out until Friday. The thread offers Sonnet, Codex or waiting](desktop-app/model-ran-out.png)

### Search

Search looks at what was said and which files changed, in every thread. It can be narrowed to a file, a model, or what
is working now.

![Five threads that mention a queue, with the word marked in each](desktop-app/search.png)

### Look

- Rust is Claude and green is Codex, in both coats. A blue dot means something needs the owner. A name always stands
  beside a colour, so nothing depends on colour alone.
- Siamese is the first coat, and Pink is in Settings. Day and night follow the computer unless the owner picks one.
- The words on screen say "computer" and not "Mac", so the same screens fit Windows and Linux later.
- Every setting has an answer from the start, so the first launch asks only for a folder.

![Settings: coat, day or night, how models talk, permissions, features and providers](desktop-app/settings.png)

### Ringo

Ringo sits on the message box and is the status light. She hunts while a model works, plays with yarn in both models'
colours while two threads talk, waves when something needs an answer, and pushes an empty bowl over when a plan runs
out. She sleeps while a thread waits for a set time, hops when the checks pass and jumps when one fails. The visual page
shows all of it. Her drawing is 46 pixels high, shown at twice that size, and one setting keeps her still.

An artist is drawing the app icon, so there is none here. It needs:

- 1024 × 1024, with the background and the cat on separate transparent layers, and square corners.
- A normal, a dark and a single-colour version, and one for Pink.
- Ears and eyes that still read at 16 pixels.
- A written agreement on whether the art falls under the repository's Apache 2.0 licence or stays the artist's.

### Coming from the terminal

| In the terminal | In the window |
| --- | --- |
| `@claude`, `@codex` | Name the model in the message, or pick it under the message box |
| `/discuss` | Two threads that talk |
| `/handoff` | One of the ways on when a model runs out |
| `/diff` | The Changes panel, with who changed what |
| `/mode`, Shift-Tab | Under the message box. Full access is still typed each time and never remembered |
| `ringo check` | A receipt at the end of the thread: what passed, and who reviewed it |
| Everything else | The same commands, typed |

Not drawn yet: a sign-in or an install while it runs, taking back a waiting line, applying or dropping a work copy,
undoing a single turn, copying a Normal thread into an Experimental one, the question before a sign-out, and the held
lines after a crash.

### What this changes further down

The contract in [The shared core](#the-shared-core) was written for one conversation that several agents share. These
parts no longer fit. They have to be settled before the build plan's phase 1 moves the code behind them.

| Contract | What the window needs |
| --- | --- |
| `Seen::to`, `State::addressee`: any agent, changing as they speak | The thread's main model or one of its subagents. A line for another model goes to another thread |
| `State::talk`: a talk inside one conversation | A link between two conversations. It counts the messages and knows whether to check in. A pause stops both sides, and a crash may not deliver a message twice |
| `Offer`: a handover inside one conversation | Another model of the same plan stays in the thread. Another vendor gets a new thread with the request and the changed files |
| `OpenSpec`: what a thread is opened with | Its features (`ExecutionProfile`), and a change to them that waits for the next turn |
| `Holds`: why lines wait | Two more reasons: a check-in, and a set time |
| [Two threads in one folder](#several-projects) never run at the same time | Threads that talk usually share a project. The second one works in its own copy, and its files have to join the first one's changes. When that happens, and what a conflict looks like, is open |
| `State::running` | Subagents as rows of their own, with a name, a state and a time |
| `Read`: entries of one thread | A search over all of them |
| `ProviderCommand` | Signing out, which the provider's own program does |

## Decisions

| Decision | Why | Turned down |
| --- | --- | --- |
| Draw with gpui, from Ringo's own fork, on Metal | A streaming frame costs about 0.5 ms of processor time, and the app carries no browser | Electron and Tauri. A web view brings its own processes and its own idle cost |
| One main model per thread, and threads that talk | It is always clear who gets a message, and each model keeps its own context | Several models answering in one conversation |
| Talk until done, with check-in as an option | It works without a choice, and whoever wants a say can have one | Asking the owner to pick each time |
| Link `ringo_cli` into the app | No server, port or protocol between the window and the engine | A background service. It would keep turns alive through a window crash, but adds a second program to version and secure |
| Move the conversation rules into one shared core | A fix to queueing or handover reaches both front ends | Copying the rules into the window |
| Fill in the first screen for people, and sign in through each provider's own program | Someone with a working agent only picks a folder, and Ringo never holds a login | A form for keys or passwords, and a setup wizard with steps |
| Give each open thread one owner on its own background thread | Git and shutdown can block for longer than a frame | A shared lock. The window would wait on it during a git snapshot |
| Send the window the current picture, newest wins, and let it read finished entries from disk | Unread pictures cannot pile up, and a missed one never matters | Sending changes. They have to be merged, and a window that falls behind has to be rebuilt |
| Mac first, on macOS 14 or later | One platform makes the speed goals testable. From macOS 14, gpui can stop the display timer when nothing changes | Windows and Linux at the same time. gpui supports both, so they can follow |

## Connecting providers

The first launch is one screen that is already filled in. While the window opens, Ringo looks for the agents on the
Mac and checks who is signed in. If one is ready, the owner picks a folder and starts typing. The same rows sit in
Settings, and the list is the `agents.json` the terminal already uses, so agents set up there are ready here.

![The first launch: Claude is ready, Codex has a Sign in button, Antigravity an Install button, and anything else can be added](desktop-app/first-launch.png)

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
  Ringo asks the login shell for its path once, in the background, and also looks in the usual install folders. Agents
  get the same path, since they need `node` and `git` too.
- **The shell cannot hold it up.** The login shell runs without a terminal and with its input closed, so nothing in a
  profile can ask a question. It prints the path between two markers made up for that run, and anything outside them,
  such as a greeting, is ignored. It has its own process group, which is ended whole after two seconds. Then the usual
  folders have to do. They include the ones version managers use, because some people set their path only in the file
  for interactive shells, which this does not read.
- **Slow is not signed out.** Today a status check that takes over three seconds counts as "not signed in"
  (`lib.rs:7268-7272`). It becomes `Trouble`, with a button to check again.
- **A line can go first.** A line for a provider that is not ready waits in the queue and goes out once it is. If
  the owner cancels, it comes back to the message box. It never goes to a different provider by itself.
  [What a waiting line does](#what-a-waiting-line-does) covers every state.
- **Every wait ends.** A check has three seconds. A sign-in has ten minutes, since closing the browser tab tells Ringo
  nothing. An install has ten minutes without a new line of output. Past that, Ringo ends the program it started and
  the row turns to `Trouble`. These are starting values, to be set in phase 2.
- **A late answer changes nothing.** Each provider has a private attempt number. An install, a sign-in, a cancel and a
  removal each start a new one, and so does a check when none of them is running. A result that carries an older
  number is dropped, so a slow check from before a sign-in cannot turn the row back to `SignedOut`.
- **Signing out is the provider's own too.** Settings starts the provider's own sign-out. That signs out the terminal as
  well, so Ringo says so and asks first.
- **It asks where it matters.** The model menu shows providers that are not connected, with a Connect button. When a
  plan runs out and nobody can take over, the offer is to connect someone. When a login expires during a turn, the
  thread keeps the line and asks for a new sign-in.
- **Nothing installs quietly.** The exact command is on screen before it runs, and Ringo never asks for an
  administrator password. `Install` carries the command that was shown, and is refused if it is not the one Ringo would
  run now.
- **One list, two programs.** The app and the terminal both write `agents.json`. Both use the lock file and the rename into place
  that `save_agents_in` uses today (`lib.rs:7056-7080`), and change the file as it is then, not as they last read it.

```rust
/// One per app, shared by every thread. It has no field for a password, code, token or key.
pub enum ProviderCommand {
    Check(Agent),
    Install { agent: Agent, shown: String }, // the command that was on screen; any other is refused
    SignIn { agent: Agent, method: Option<String> },
    Cancel(Agent), // ends the install or sign-in; waiting lines belong to their threads
    Add { name: String, command: Vec<String> },
    Remove(Agent), // refused while one of its turns runs
}
/// All rows at once. `version` grows with every change, so each reader can tell whether it has seen this one.
pub struct ProviderList { pub version: u64, pub rows: Vec<ProviderView> }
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
    pub fn view(&self) -> Arc<ProviderList> { todo!() } // never waits, and reading it takes nothing from other readers
    /// Calls `wake` after each new version can be read, until the `Watch` is dropped.
    pub fn watch(&self, wake: Waker) -> Watch { todo!() }
}
```

Every open thread and the window watch the list. That is how a thread with nothing but a waiting line can sleep with
`next_wake` at `None` and still send it the moment a sign-in ends. It subscribes first and reads the list after, so a
change in between is not missed.

### What a waiting line does

The providers belong to the app and a waiting line belongs to its thread. So a cancel in Settings or in one thread never
empties the queue of another. Only removing a provider reaches the lines of every thread.

| The provider is | The line |
| --- | --- |
| `Checking` | Waits, shown as checking and not as signing in. At most three seconds |
| `Missing`, `SignedOut` | Waits, with Install or Sign in beside it |
| `Installing`, `SigningIn` | Waits, with Cancel beside it |
| `Ready`, `Unchecked` | Goes out. For `Unchecked` the turn itself tells whether it is signed in |
| `Trouble` | Waits, with the reason and Try again beside it |
| Removed | Comes back to the message box, in every thread, because nothing is left to wait for |

- Every waiting line also has Take back, whatever it waits for.
- Cancel beside a line ends the sign-in and takes back that thread's lines for the provider. Another thread that waits
  for the same one keeps its lines. They now say it is signed out, with Sign in and Take back.
- Cancel in Settings ends the sign-in and takes back no lines.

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
    Draft(Draft),
    TakeBack(LineId), // one waiting line, back to the message box; nothing if it has started
    Decide { ask: AskKey, decision: Decision },
    Handover { offer: OfferId, accept: bool },
    Stop(TurnId),
    Undo(TurnId), // refused unless it is `State::undo_next`
    Apply(TurnId),
    Drop(TurnId),
    StopBackground(BackgroundId), // ends a command an agent left running, with what it started
    ReleaseQueue { hold: HoldId, run: bool }, // after a restart: start the lines it holds, or give them back
    SetMode(SavedMode),
    SetTier(Tier),
    ShutDown, // ends the thread's engine. Closing a window sends nothing
}
/// What the message box holds. `returned` names the given-back lines that are in it, so saving it is the receipt.
pub struct Draft { pub text: String, pub images: Vec<PathBuf>, pub returned: Vec<LineId> }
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
    pub background: Vec<(BackgroundId, String)>, // commands an agent left running
    pub copies: Vec<TurnId>,     // finished work copies waiting for apply or drop
    pub undo_next: Option<TurnId>,
    pub agents: Vec<AgentView>,  // set-up agents, their models and plan limits
    pub addressee: Agent,
    pub mode: Mode,
    pub tier: Tier,
}
/// Why waiting lines are not starting. Several can be true, and lines start when none is.
pub struct Holds {
    pub restarted: Option<HoldId>, // new after each restart, so an old answer releases nothing
    pub review: Option<TurnId>,
    pub updating: Option<String>,
    pub no_slot: bool,
    pub folder_busy: bool, // another thread is working in the same folder
    pub not_ready: Vec<Agent>, // lines for these wait; `Providers::view` says why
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

/// The entry's place in the thread, from 0 up to `Frame::len`. It never changes and is never used again.
pub struct EntryId(pub u64);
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
    Entries { asked: Range<u64>, found: Result<Vec<Arc<Entry>>, ReadError> },
    Changes { turn: TurnId, from: u64, found: Result<Page, ReadError> },
    OpenFailed(OpenError), Closed,
}
/// Part of a diff, 256 KB at most. `next` is where the rest starts.
pub struct Page { pub text: String, pub next: Option<u64> }
pub enum ReadError { Gone, Disk(String) } // `Gone`: no such entry or turn. `Disk` can be tried again

pub struct Returned {
    pub line: LineId, pub to: Agent, pub text: String, pub images: Vec<PathBuf>, pub maybe_delivered: bool,
}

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
    pub fn shut_down(self) { todo!() }
}

/// What the window holds. No call waits on git, disk, a child process or shutdown.
impl Port {
    pub fn send(&self, command: Command) { todo!() }
    pub fn frame(&self) -> Option<Arc<Frame>> { todo!() }
    pub fn effect(&self) -> Option<Effect> { todo!() }
    pub fn read(&self, what: Read) { todo!() } // answered by an effect
}
pub enum Read { Entries(Range<u64>), Changes { turn: TurnId, from: u64 } }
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
- **A line given back is never lost or doubled.** A returned line stays in the thread's folder until a saved draft names
  it in `returned`. The text and the receipt are one record, so a crash cannot split them. The front end saves the draft
  as soon as it adds a line, before anything else is sent, and a draft that names a line is kept until the core has
  noted it. If the app stops before that, the line is given back again at the next start, and the front end skips a line
  its draft already names. Returned text goes above what the owner has typed, with an empty line between, and never
  replaces a word. Images are added to the ones there. Text for an agent other than the addressee starts with its
  `@name`.
- **A held queue keeps its order.** While the lines from before a restart are held, a new line joins the end and waits
  too, and the window says so. `ReleaseQueue` names the hold it answers. One that names an older hold, or comes a second
  time, does nothing. Giving the held lines back leaves the new ones, which then start.
- **A read always gets an answer.** Each answer names what was asked for, and a failure is an answer too. One answer
  holds at most 256 entries or 256 KB of a diff, and the window asks for the next part when it is scrolled to. The core
  keeps one waiting read of each kind. A newer one replaces it, so answers nobody wants cannot pile up.
- **Closing a window is not stopping.** The app holds each thread's `Port`, and the window only draws from it. Closing a
  window stops the drawing and sends nothing, so its agents go on and its questions show in the thread bar. `ShutDown`
  stops the running turns and the background commands, notes both in the journal and ends with `Closed`. Quitting asks
  first when anything runs, then sends it to every thread. A thread that has no window, no turn, no background command
  and no waiting line is shut down by the app, and opens again from disk.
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
| Line on its way back to the message box | Lost | Given back again, once |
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
| Memory, ten threads open | 150 MB, app only | Not measured. The core keeps only what is still changing and pages the rest from disk. An entry that is still growing stays in memory whole, so long replies and command output are the risk |
| App on disk | 40 MB | The terminal program is 5.7 MB |

### Next to other apps

Megabytes, on an M4 Pro on 22 and 23 December 2026. The other three each carry a copy of Chromium, 230 to 377 MB of
their size on disk.

| App | Memory in use | On disk |
| --- | --- | --- |
| T3 Code | 1,062 | 598 |
| ChatGPT with Codex | 1,034 | 1,580 |
| Claude | 693 | 685 |
| Ringo, goal | 150 | 40 |

This shows scale and is not a fair race. T3 Code was running an agent, and its figure is the middle of seven readings
between 1,035 and 1,116 MB. The other two sat in the background and were read once. ChatGPT's figure leaves out 216 MB
for the agent processes it bundles.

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
- The design uses only what gpui draws: solid fills, straight blends of two colours, rounded corners, borders, shadows
  and images. It has no blur behind a panel, no blend modes and no round gradients.
- Ringo's sprite is scaled to whole pixels ahead of time, because gpui only smooths images. She moves at 12 frames a
  second while a model works. Otherwise she plays her move once and holds still, so nothing is drawn. The visual page
  repeats every move so it can be looked at.
- The caret stops blinking after a few seconds. Blinking alone is an estimated 8 wake-ups a second, and the idle
  limit is 5.
- gpui does not report Reduce Motion, so the app reads that setting from macOS itself.
- gpui has no text selection, formatted-text view or multi-line input for every language. Selection and formatting
  are built on its text layout. The message box is a native `NSTextView` unless a gpui one passes the language
  tests.
- The thread bar reads an index file. One real state folder holds over 12,000 sessions, and listing them today reads
  each one.

## Build plan

Each phase ends with something to run and a gate. A failed gate stops the next phase.

| Phase | Result | Gate |
| --- | --- | --- |
| 0. Speed proof | One window replaying three recorded agent streams | Launch, key to screen, formatted text, scrolling with VoiceOver on, and idle all meet their limits. If plain text misses, the project stops. A native `NSTextView` inside the gpui window is tried here too: Ringo's sprite drawn over its edge, clipping, focus, and typing Japanese |
| 1. Shared core | The ten moves below. The terminal gains crash recovery | Every existing check still holds after each move, and latency and idle results match the release before |
| 2. One good thread | First launch and providers, both coats, message box, live replies, questions, stop and undo, one agent at a time | On a new Mac account, opened from the Dock: with an agent signed in, the first message needs no click but choosing a folder. Signed out, each provider needs one click and its own page. Each install command is the vendor's current one, from a package manager or with a checksum where the vendor has either. Claude's way back through Terminal is on the visual page and has been tried. Then a day of real work without opening the terminal |
| 3. Every day | Several projects, thread bar, search, Changes and details panels, plan limits, waiting for a reset | Ten threads under 150 MB, also while each one writes a single entry of 5 MB. If that misses, finished blocks of a growing entry move to disk. The app-wide cap on agents is set |
| 4. Only in Ringo | Threads that talk, side by side, check-ins, handovers, the receipt | A handover and a crash in the middle of one both end with the right queue. After a crash in the middle of a talk, no message is lost or delivered twice |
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
| 9. Host | `set_waker`, `Port`, the intake, engine and reader threads | New tests: idle gives no wake time, a check that ends while idle still queues its retry, two threads never overlap in one folder, a window that skips pictures ends with the right text, a crash on either side of a saved draft gives a line back once, and closing a window stops nothing |
| 10. Providers | `found`, `connect` and `save` from `setup.rs` become `ringo_cli::providers`. The terminal keeps its questions | New tests with stand-in programs that are missing, signed out, slow, cancelled and ready, one with the Dock's search path, and one with a shell profile that greets, asks and hangs. A waiting line in two threads meets every row of [the table above](#what-a-waiting-line-does), and a check that answers late changes nothing |

Old saved conversations keep opening through the current code until move 6 has shipped for a release.

## Not proven yet

- Launch, key press to screen, scrolling, memory and battery. They need a real window, which is what phase 0 is for.
- The cost of formatted replies with code blocks and tables.
- How much memory a long `Session` holds per finished turn, and how much entries that grow for a long time hold.
- Several `Session`s in one process. The code has no obvious blocker, and nobody has run it.
- Any sign-in started from an app. The Codex and Antigravity calls are documented and present in the installed
  versions, but none was run. Whether `claude auth login` works without a terminal is unknown, which is why Terminal
  is the way back.
- How Anthropic's rules apply to an app that starts Claude Code for its owner. They also say products that offer
  Claude Code may not restrict its sign-in methods, while Ringo turns away Console and API key logins today. Settle
  both with Anthropic before a release.
- Writing to a subagent while it runs. If Claude or Codex does not let an app do that, the main model passes it on.
- Starting a thread by itself after a plan resets, and a search over every thread.
- That moving the rules is the larger half of the work. It is a guess.

## Not in the first version

Windows and Linux, a built-in browser, code editing, a phone app, voice and a theme editor.

API keys are left out of the app's first version too. Ringo removes them from every agent it starts, so a turn cannot
quietly bill one. The owner decided on 24 December 2026 that people who need a key can choose one for an agent. The
[parity plan](coding-app-parity/4-MORE-AGENTS-AND-MCP.md#pull-request-44-an-api-key-for-owners-who-need-one) says how.
