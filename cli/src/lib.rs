//! Ringo's conductor: launches agent turns and Ringo pipelines as background jobs, follows their events, and keeps
//! agent edits in private git worktrees until the owner applies them. The terminal shell (`ringo`) and, later,
//! the IDE drive a `Session` and render its jobs.

pub mod adapter;
mod agent_command;
pub mod analytics;
pub mod awake;
mod background;
pub mod base_prompt;
pub mod billing;
pub mod blackboard_lock;
pub mod change_reader;
mod command_outputs;
pub mod compaction_hooks;
pub mod connectors;
pub mod context_policy;
mod conversation_record;
pub mod copy_git;
pub mod copy_patch;
pub mod decision_ledger;
pub mod error;
pub mod evidence;
pub mod fork;
pub mod framing;
pub mod gateway;
pub mod guardrails;
pub mod gui_hub;
mod helpers;
pub mod htn;
pub mod imports;
pub mod interface_digest;
pub mod limits;
pub mod local_agent;
pub mod mcp_list;
pub mod orchestrate;
mod outside;
pub mod parse;
mod peer_handoff;
pub mod permissions;
pub mod plan;
pub mod questions;
pub mod quota_monitor;
pub mod receipt_routing;
pub mod record_select;
pub mod registry;
pub mod routing;
pub mod rt;
pub mod runner;
pub mod saved_logs;
pub mod schedules;
pub mod secrets;
pub mod session_evidence;
pub mod session_index;
pub mod slm_delta;
pub mod state_file;
pub mod state_ledger;
pub mod task;
pub mod task_assignment;
pub mod task_check;

pub mod alerts;
pub mod images;
pub mod mentions;
pub mod model_usage;
pub mod snapshot;
pub mod sticky_tools;
pub mod trace;
mod trace_bridge;
pub mod ttl_estimator;
pub mod turn_patch;
pub mod turn_policy;
pub mod usage_ledger;
pub mod verify_gate;
pub mod worktree;
#[cfg(test)]
use snapshot::{fits_store, git_path_text, undo_store};
use snapshot::{git, git_raw, run_git};
#[cfg(test)]
mod firm_access;
mod wake;
pub mod warm;
pub mod workbench;
pub mod workspace;
pub use background::Behind;
#[cfg(feature = "turnrun")]
pub use conversation_record::replay_records;
pub use copy_patch::{AppliedSet, ReviewNote};
pub use error::{RingoError, TurnFailureKind, classify_turn_failure};
use helpers::By;
pub use helpers::Helper;
use parse::{Note, Parser, Permission, Style, Tokens};
pub use permissions::{
    ALWAYS_ASK, Decision, FULL_NEEDS_TOOL, OUT_OF_TURN_TOOLS, always_asks, rewrites_remote, rule_covers,
};
use permissions::{RINGOS_OWN, ask_rules, free_rules};
#[cfg(test)]
use registry::with_modelfile;
pub use registry::{
    Adapter, Agent, INSTRUCTIONS_MAX, OwnFile, Spec, home_path, instructions, own_file, set_up_by_default, valid_name,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
pub use usage_ledger::JobUsage;
#[cfg(test)]
use usage_ledger::{append_row, read_usage_rows};

const LOG_LINES: usize = 2000; // per job in memory; the full stream is on disk
/// Reasoning stretches kept on a job. The trace keeps the first `trace::MAX_TRACE_THOUGHTS` of these.
const MAX_JOB_THOUGHTS: usize = 64;
/// Fallback between-turn handoff ceiling when an agent's fixed base is not yet measured (see `Session::handoff`).
/// Set high enough (160k) not to prematurely dumb down 200k-1M frontier models; adaptive + idle compaction runs by default.
pub const HANDOFF_AT: u64 = 160_000;
/// The last line of a raw `events.jsonl` that reached `framing::MAX_EVENTS_LOG`: nothing after it was logged.
const EVENTS_LOG_MARKER: &str = r#"{"ringo":"events.jsonl reached its size cap; later events were not logged"}"#;

/// A turn's raw event log under an aggregate byte budget. The first record that would pass the budget ends the log
/// with one marker line (room is kept for it), so a capped log never has a silent gap that reads like a whole
/// stream; nothing is written after it. The turn itself goes on either way.
pub(crate) struct EventLog<W: Write> {
    out: Option<W>,
    logged: u64,
    cap: u64,
}

impl<W: Write> EventLog<W> {
    pub(crate) fn new(out: Option<W>, cap: u64) -> Self {
        EventLog { out, logged: 0, cap }
    }

    pub(crate) fn write(&mut self, line: &str) {
        let Some(out) = self.out.as_mut() else { return };
        let need = line.len() as u64 + 1;
        if self.logged + need + (EVENTS_LOG_MARKER.len() as u64) < self.cap {
            self.logged += need;
            let _ = writeln!(out, "{line}");
        } else {
            let _ = writeln!(out, "{EVENTS_LOG_MARKER}");
            let _ = out.flush();
            self.out = None;
        }
    }
}
/// Maximum UTF-8 bytes of the inline record, including separators and cut notices. This is a text-size bound,
/// not a token estimate or limit. The current owner's message and the handoff envelope are separate.
const RECORD_BYTES: usize = 60_000;
/// The most a fresh start's anchor takes of RECORD_BYTES: a pointer to the task assignment and one failure line.
const ANCHOR_BYTES: usize = 2_048;
/// The most `Session::handoff_pins` adds to a fresh start.
const PINS_BYTES: usize = 800;
/// The most of the owner's first message the inline record pins at its top when a long session leaves turn #1 out.
const OWNER_PIN_BYTES: usize = 2_000;
/// When a long session leaves turns out, the owner's words in them stay inline (a correction in a middle turn is
/// what the next agent most needs): each to OWNER_WORDS_CHARS, newest first, in at most a fifth of the record and
/// OWNER_WORDS_BYTES. Codex CLI keeps prior user messages the same way when it compacts (20k tokens, newest first).
const OWNER_WORDS_CHARS: usize = 1_000;
const OWNER_WORDS_BYTES: usize = 12_000;
/// Files a job remembers it read (the working set the record names), the oldest dropped.
const READ_FILES: usize = 200;
/// Shell commands a job remembers, and how much of one (a script can be pasted into a command).
const COMMANDS: usize = 200;
const COMMAND_BYTES: usize = 2_000;
/// The inline record's one line of files read: at most this many paths and bytes (the rest are in the whole record).
const READ_LINE_PATHS: usize = 40;
const READ_LINE_BYTES: usize = 3_000;
/// How the inline record's line of files read opens.
const READ_LINE_PREFIX: &str = "files read (newest first; re-open what you need, they may have changed since): ";
/// How much of one step's text a record keeps (`Session::record`): the head says what ran; the step's whole text is
/// in the job's events file either way.
const STEP_CHARS: usize = 160;
/// What a shell keeps in its folder for a later one to go on from (`Session::keep`, `ringo --resume`).
pub const KEPT: &str = "resume.json";
/// Per-provider cache TTL observations shared across sessions in Ringo's global state home (`<root>/cache_ttl.json`).
const GLOBAL_CACHE_TTL: &str = "cache_ttl.json";
/// Ringo owns compaction via its own ground-truth handoff + adaptive/idle policy rather than clamping native
/// provider compaction to 64k/100k. Users can still opt in via their own provider env/config.
/// A running turn is warned in its log when its tokens so far pass `LIVE_WARN_AT`, then at each doubling (400k, 800k,
/// …), with `/kill N` named: the owner decides (no turn is stopped behind the owner's back). Doubling, not every
/// 200k: a turn's sum is mostly cache reads (each model call re-reads the conversation; 95% of the shell's ledger)
/// and half of all real jobs pass 200k (the median Claude job, 391k, does), so a warning each 200k would have said
/// 1,975 things over 292 real jobs, 97 in one; doubling says 480, at most 7 in a job (ledger replay, 2026-11-14).
const LIVE_WARN_AT: u64 = 200_000;

/// How far agents act without asking: one switch for every agent (`/mode`, Shift-Tab in the shell).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Agents read, and edit their own worktree, freely; any other action (a command, a connector, the network, a
    /// push or a PR) waits for the owner's yes. Codex cannot stop to ask: it stays inside its sandbox.
    Ask,
    /// Agents act on their own; what their safety review flags, or an always-ask rule names, waits for the owner.
    Auto,
    /// Agents look but do not touch: no edits, no commands, no connectors.
    Read,
    /// The commands of Ringo's own tool (`workbench`) run at once and unsandboxed; only an always-ask rule still
    /// waits for the owner. The agents' own tools get no more than in `Auto`, so the access is Ringo's to give and to
    /// take back. An agent whose commands do not pass through Ringo runs as in `Auto`.
    Full,
}

impl Mode {
    /// The modes Shift-Tab cycles and a saved setting may name. Not `Full`: it is typed each time (`/mode full`), so
    /// neither a key press nor an earlier shell can turn it on.
    pub const ALL: [Mode; 3] = [Mode::Ask, Mode::Auto, Mode::Read];

    pub fn name(self) -> &'static str {
        match self {
            Mode::Ask => "ask",
            Mode::Auto => "auto",
            Mode::Read => "read",
            Mode::Full => "full",
        }
    }

    /// Whether agents act on their own, inside a sandbox or a safety review of their own where they have one.
    pub fn acts(self) -> bool {
        matches!(self, Mode::Auto | Mode::Full)
    }

    pub fn from_name(name: &str) -> Option<Mode> {
        Mode::ALL.into_iter().find(|m| m.name() == name)
    }

    /// The next mode in Shift-Tab's cycle: ask, auto, read. From full, back to ask.
    pub fn next(self) -> Mode {
        match Mode::ALL.iter().position(|m| *m == self) {
            Some(at) => Mode::ALL[(at + 1) % Mode::ALL.len()],
            None => Mode::Ask,
        }
    }
}

/// How hard agents think, and whether Ringo checks their change (`/tier`). The shell starts in Standard every time,
/// so a tier that spends more is never left on by accident.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    /// Low reasoning effort: fewer tokens, for small or plain tasks.
    Quick,
    /// Each agent's own default (and the owner's settings): what a turn has always been.
    Standard,
    /// Extra-high reasoning effort (xhigh).
    Deep,
    /// Deep, then Ringo reviews each change a turn makes here and the agent gets one revision turn when the
    /// review finds defects: the one extra spend Ringo measured to raise quality (3 of 11 to 11 of 11 on its seeded
    /// task). The shell drives the review and the revision.
    Ultra,
}

impl Tier {
    pub const ALL: [Tier; 4] = [Tier::Quick, Tier::Standard, Tier::Deep, Tier::Ultra];

    pub fn name(self) -> &'static str {
        match self {
            Tier::Quick => "quick",
            Tier::Standard => "standard",
            Tier::Deep => "deep",
            Tier::Ultra => "ultra",
        }
    }

    pub fn from_name(name: &str) -> Option<Tier> {
        Tier::ALL.into_iter().find(|t| t.name() == name)
    }

    /// The reasoning effort agents run at; None leaves each agent's own.
    pub fn effort(self) -> Option<&'static str> {
        match self {
            Tier::Quick => Some("low"),
            Tier::Standard => None,
            // xhigh: Claude and Codex's models take it ("high" would lower an owner whose own settings run Claude at
            // xhigh; a setting above xhigh, max, is still lowered to it); agy's default model tops out at high, which
            // it gets instead (see launch_agent).
            Tier::Deep | Tier::Ultra => Some("xhigh"),
        }
    }

    /// The effort an agent of `adapter` is asked for: agy's default model tops out at high, so it gets high where
    /// the others get xhigh; a plain agent is given none.
    pub fn effort_for(self, adapter: Adapter) -> Option<&'static str> {
        adapter.protocol().map_effort(self.effort())
    }
}

/// Validates a persisted reasoning-effort level back to its canonical `&'static str`.
fn canonical_effort(raw: &str) -> Option<&'static str> {
    match raw {
        "minimal" => Some("minimal"),
        "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        "xhigh" => Some("xhigh"),
        "max" => Some("max"),
        "ultra" => Some("ultra"),
        "persistent" => Some("persistent"),
        _ => None,
    }
}

/// Whether this Claude Code takes `--system-prompt-snapshot` (2.1.257 on), cached for real binaries (>4 KiB)
/// per (canonical path, mtime, len) so resumed turns do not spawn a synchronous `claude --version` subprocess on
/// every turn while tiny test wrapper scripts are always probed fresh.
fn rebuilds_prompt(program: &std::ffi::OsStr) -> bool {
    use std::sync::OnceLock;
    type PathStamp = (PathBuf, Option<SystemTime>, u64);
    static CACHE: OnceLock<Mutex<HashMap<PathStamp, bool>>> = OnceLock::new();
    let meta = fs::metadata(program).ok();
    let cache_key = meta.as_ref().filter(|m| m.len() > 4096).map(|m| {
        let path = fs::canonicalize(program).unwrap_or_else(|_| PathBuf::from(program));
        (path, m.modified().ok(), m.len())
    });
    let map = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(key) = &cache_key
        && let Some(&hit) = map.lock().unwrap_or_else(|e| e.into_inner()).get(key)
    {
        return hit;
    }
    let mut ask = Command::new(program);
    ask.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    agent_env(&mut ask);
    let Ok(mut child) = ask.spawn() else { return false };
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut pause = Duration::from_millis(2);
    while matches!(child.try_wait(), Ok(None)) && std::time::Instant::now() < deadline {
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(25));
    }
    if !matches!(child.try_wait(), Ok(Some(status)) if status.success()) {
        let _ = (child.kill(), child.wait());
        return false;
    }
    let mut buf = [0; 128];
    let Some(Ok(n)) = child
        .stdout
        .take()
        .map(|mut out| std::io::Read::read(&mut out, &mut buf))
    else {
        return false;
    };
    let text = String::from_utf8_lossy(&buf[..n]);
    let mut parts = text.split(['.', ' ', '-', '\n']).map(|p| p.parse::<u32>().ok());
    let ok = matches!((parts.next(), parts.next(), parts.next()), (Some(Some(a)), Some(Some(b)), Some(Some(c))) if (a, b, c) >= (2, 1, 257));
    if let Some(key) = cache_key {
        map.lock().unwrap_or_else(|e| e.into_inner()).insert(key, ok);
    }
    ok
}

#[cfg(unix)]
fn exit_signal(code: &std::process::ExitStatus) -> Option<i32> {
    std::os::unix::process::ExitStatusExt::signal(code)
}

#[cfg(not(unix))]
fn exit_signal(_: &std::process::ExitStatus) -> Option<i32> {
    None
}

const SIGTERM_NUMBER: i32 = 15;
const SIGTERM_EXIT_CODE: i32 = 128 + SIGTERM_NUMBER;

/// What a process's failed exit says: its code, or the signal that ended it, and the line of its stderr that says why.
pub(crate) fn exit_reason(code: &std::process::ExitStatus, stderr: &str) -> String {
    let how = match code.code() {
        Some(SIGTERM_EXIT_CODE) => "exit 143 (conventional SIGTERM status)".into(),
        Some(n) => format!("exit {n}"),
        None => match exit_signal(code) {
            Some(SIGTERM_NUMBER) => "terminated by SIGTERM".into(),
            Some(signal) => format!("ended by signal {signal}"),
            None => "exit -1".into(),
        },
    };
    match parse::stderr_gist(stderr) {
        Some(why) => format!("{how}: {}", parse::short(&why, 200)),
        None => how,
    }
}

/// Why a turn whose stream stopped short failed. A reason the stream stated is kept. One that only stopped short
/// ("no result event") names the symptom, not the cause: when the process ended on its own with a failure, its exit and
/// stderr say why (a crash, a refused connection, a missing login), so they are shown instead. `exit` is None when
/// Ringo ended the process itself, since that exit says nothing about the turn.
/// stderr is read only then, and only its tail.
pub(crate) fn stopped_short(
    reason: String,
    stated: bool,
    exit: Option<&std::process::ExitStatus>,
    stderr: impl FnOnce() -> String,
) -> String {
    match exit {
        Some(code) if !stated && !code.success() => exit_reason(code, &stderr()),
        _ => reason,
    }
}

/// The last 64 KiB of a turn's stderr file, where the reason a program failed is: an agent that logged a great deal
/// before it died is not read whole into the shell's memory.
pub(crate) fn stderr_tail(path: &Path) -> String {
    use std::io::{Read, Seek, SeekFrom};
    const TAIL: u64 = 64 * 1024;
    let Ok(mut file) = fs::File::open(path) else {
        return String::new();
    };
    let size = file.metadata().map_or(0, |m| m.len());
    let cut = size > TAIL;
    // one byte before the window too, to tell whether the window starts a line
    if cut && file.seek(SeekFrom::End(-(TAIL as i64 + 1))).is_err() {
        return String::new();
    }
    let mut bytes = Vec::new();
    let _ = file.take(TAIL + 1).read_to_end(&mut bytes);
    let Some((&before, window)) = bytes.split_first().filter(|_| cut) else {
        return String::from_utf8_lossy(&bytes).into_owned();
    };
    let text = String::from_utf8_lossy(window).into_owned();
    // a window that starts inside a line starts at the next one
    match (before == b'\n', text.find('\n')) {
        (false, Some(at)) => text[at + 1..].to_string(),
        _ => text,
    }
}

/// Sent to a Codex turn whose owner's own Codex instructions send it to Ringo: without it, one small task (add a
/// function and check it) read Ringo's 25 KB guide, started a Ringo review inside the turn and used 283,594 tokens;
/// with it (and the two tools `launch_agent` turns off), 55,966 for the same result (codex-cli 0.166.0). It promises
/// no review: only the ultra tier has one. Claude's safe mode drops the owner's CLAUDE.md instead. ceiling: the
/// owner's file is still sent (3.8 KB here); a private CODEX_HOME would drop it, as the pipelines' calls have, but
/// turns would lose the owner's settings and threads.
const CODEX_IN_RINGO: &str = "Ringo launched this conversation, so do not read Ringo's guides or run Ringo inside it, \
    even where other instructions say to; do the task directly and check it as you normally would.";

/// What let an action go ahead without the owner being asked: a rule they allowed for this session, or full access.
const ALLOWED: &str = "allowed (this session)";
const FULL_ACCESS: &str = "allowed (full access)";

/// What a turn of Ringo's own tool was last let do.
#[derive(Clone, Debug)]
struct Leave {
    /// Where the tool reads it, before each edit and command.
    file: PathBuf,
    /// The turn was started to edit.
    edit: bool,
    /// Its commands run in Ringo's own sandbox.
    boxed: bool,
    access: workbench::cage::Access,
}

/// Whether a task names a service only the owner's connectors reach. An identifier (`email_parser`) is one word.
pub fn names_connector(task: &str) -> bool {
    names_connector_allowed(task, &[])
}

/// Same as `names_connector`, excluding connector keywords paused by the user in `/connect`.
pub fn names_connector_allowed(task: &str, paused: &[String]) -> bool {
    base_prompt::names_connector_smart(task, paused, &[])
}

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Running,
    Done,
    Failed(String),
    Cancelled,
    /// Remote SSH transport dropped; remote work may still be running and is never auto-restarted.
    Lost(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Agent { agent: Agent, write: bool },
    Ringo { command: String },
}

pub struct Sub {
    pub id: String,
    pub label: String,
    pub activity: String,
    pub ended: Option<bool>,
}

struct FreshRollback {
    thread: String,
    usage: Option<Tokens>,
    reasoning: Option<u64>,
    context: Option<u64>,
    saved: u64,
}

pub struct Job {
    pub id: usize,
    pub kind: Kind,
    pub title: String,
    /// The task as given, uncut.
    pub title_full: String,
    pub status: Status,
    pub started: Instant,
    /// The tier the session was in when the job started; it keeps it whatever the session changes to.
    pub tier: Tier,
    pub elapsed: Option<Duration>,
    /// Time from job start until the first streamed text token arrived (zero-overhead clock read).
    pub first_token: Option<Duration>,
    /// Unrounded total time the agent spent reasoning (see `Note::Thought`).
    pub thought_time: Duration,
    /// Every reasoning stretch this turn, including a short one that does not earn a transcript row.
    pub thoughts: Vec<parse::Thought>,
    /// Stretches past `MAX_JOB_THOUGHTS`. Their token estimates still count.
    thoughts_omitted: u32,
    omitted_thought_tokens: u64,
    /// Provider-reported reasoning tokens for this turn. `Some(0)` means the CLI reported zero.
    pub reported_reasoning: Option<u64>,
    /// A turn-level report has replaced per-call counts (agy's result).
    reasoning_closed: bool,
    announced_stops: HashSet<String>,
    pub activity: String,
    pub tokens: Tokens,
    /// What the running turn has used so far by its own messages' counts, until its final count is in `tokens`.
    pub live: Tokens,
    /// The last warning line the turn's tokens so far passed (`LIVE_WARN_AT`, doubled each time); 0 before the first.
    warned: u64,
    pub calls: u32,
    pub subs: Vec<Sub>,
    pub log: VecDeque<String>,
    /// What the job added to `log` that the shell has not printed yet; it takes these as it prints them (`log` keeps
    /// only the last LOG_LINES, and a long reply arrives at once).
    pub fresh: Vec<Said>,
    pub dir: PathBuf,
    pub worktree: Option<PathBuf>,
    pub base: Option<String>,
    /// Captured remote process/group ID for container or SSH turns (used by `/kill` and reconnect checks).
    pub remote_pgid: Arc<Mutex<Option<u32>>>,
    /// Remote target label (e.g. `docker:dev`, `ssh:staging`) if this job ran on a non-local target.
    pub remote_target: Option<String>,
    execution_target: Option<runner::ExecutionTarget>,
    /// The commit `HEAD` pointed at when the job began (for copies and in-folder turns; used by `/commit`).
    pub head_then: Option<String>,
    pub applied: AppliedSet,
    /// Restored from `resume.json` after `/restart` or `--resume`.
    pub restored: bool,
    /// Historical read turn retained solely for `/fork N` metadata across forks and restarts.
    pub historical: bool,
    /// The job's number in the shell before `/restart` or `--resume`.
    pub was_id: Option<usize>,
    /// Line-level review comments kept beside the job (`notes.json`).
    pub notes: Vec<ReviewNote>,
    /// Branch created by `/commit N [NAME]` (always `ringo/NAME`).
    pub branch: Option<String>,
    /// Commit OID created by `/commit N [NAME]`.
    pub commit_sha: Option<String>,
    /// Remote that `branch` was pushed to by `/push N`.
    pub pushed_remote: Option<String>,
    /// Pull request created or linked by `/pr N`.
    pub pr: Option<copy_git::PrState>,
    /// Links when a copy job is continued by `/note N send` or `/pr N fix`.
    pub continued_from: Option<usize>,
    pub continued_by: Option<usize>,
    /// A write job that finished without changing anything (an empty diff; its worktree is kept: a file git ignores,
    /// which the agent may have written, is not in the diff).
    pub unchanged: bool,
    /// Files the job edited, relative to its working folder.
    pub touched: BTreeSet<String>,
    /// Files the job read (`Note::Read`), relative to its working folder like `touched`, oldest read first: a file
    /// read again moves to the end. At most `READ_FILES`, the oldest dropped.
    pub read: Vec<String>,
    /// A turn in the owner's folder that could edit it: the folder's files as git trees before and after it (see
    /// `snapshot`), the files that differ, and whether /undo put them back.
    pub before: Option<String>,
    pub after: Option<String>,
    pub changed: Vec<String>,
    /// Those of `changed` that the turn did not say it edited: a command it ran wrote them, or the owner did while it
    /// worked. Only `/undo all` takes them back.
    pub unreported: Vec<String>,
    pub undone: bool,
    /// What `/undo` left as it was, when it took back only what the turn said it edited.
    pub left: Vec<String>,
    /// The places outside the project that the turn was let into; at its end, those it changed (`outside`).
    elsewhere: outside::Places,
    /// The servers of `/mcp` this turn was given, by name.
    pub servers: Vec<String>,
    /// The account whose API key this turn bills (`/billing`); None for the plan.
    pub billed: Option<&'static str>,
    /// True when this turn was launched by a schedule (open shell or closed-Ringo): cannot ask for secrets.
    pub scheduled: bool,
    /// Single-use in-memory secret command runner for this turn (Unix only; dropped/zeroized on cancel or exit).
    #[cfg(unix)]
    secret_broker: Option<secrets::SecretBroker>,
    /// What the agent waits for the owner to allow, oldest first.
    pub asks: VecDeque<Permission>,
    /// A turn in this folder: None in the conversation all agents share; Some(its agent) when it ran in /separate,
    /// in that agent's own.
    pub lane: Option<Agent>,
    /// Each step's first line (a command and its exit, an edit), for Ringo's record of the conversation.
    pub steps: Vec<String>,
    /// The shell commands it ran, as it ran them, oldest first: a step can stand for one by its description alone
    /// ("Run the tests"), and what the next agent reuses is the command. At most `COMMANDS`, the oldest dropped.
    pub commands: VecDeque<String>,
    /// Whether it ran a shell command, which may have written files it did not report.
    pub ran: bool,
    /// Lines for the agent's stdin while the turn runs (Claude's answers to its permission requests); None closes it.
    input: Option<Sender<Option<String>>>,
    /// The owner's lines sent to the running turn (`Session::steer`), and the gate they pass with the reader.
    pub steered: Vec<String>,
    gate: Arc<Mutex<Gate>>,
    /// Codex: the thread and the running turn, which a line for it names (kept on finished turns for `/fork`).
    codex_turn: Option<(String, String)>,
    /// Cumulative provider usage snapshot at the end of this turn (Codex/agy), for exact `/fork` baselines.
    pub usage_after: Option<Tokens>,
    /// Cumulative reasoning token snapshot at the end of this turn (Codex), for `/fork` baselines.
    pub reasoning_after: Option<u64>,
    /// Whether the turn runs with the owner's connectors, which a line that names one needs, and whether it called
    /// one (its follow-up keeps them).
    connectors: bool,
    reached: bool,
    pid: Option<u32>,
    cancel: Arc<AtomicBool>,
    /// Codex: what the output thread sees of its retries, and the stall the runner stopped the turn for.
    retry: Arc<Mutex<RetryWatch>>,
    /// The limit the turn ran into (a usage or rate limit, a busy provider), with when it starts over when the agent
    /// said: the failure names it, and the usage record keeps it.
    pub limit: Option<limits::Limit>,
    /// Codex: the plan's rate-limit snapshot as live updates built it during this turn.
    pub rate_limits: Option<serde_json::Value>,
    /// Claude said the conversation this turn resumed is gone: the next turn starts fresh from Ringo's record.
    pub resume_lost: bool,
    /// A resumed read turn failed cleanly with zero work because its saved session could not continue;
    /// the shell may auto-retry it once on a fresh session from Ringo's record.
    pub retry_fresh: bool,
    /// The model the agent said it runs, when it says (for the usage record).
    pub model: Option<String>,
    /// A turn in the agents' talk (the shell's /discuss): the others hear all of its reply, not its first lines.
    pub talk: bool,
    /// A read-only `/plan` turn that writes or revises the active plan and may ask structured questions.
    pub planning: bool,
    /// Whether this Codex turn runs with `approvalPolicy: "on-request"` and serves command/file approvals.
    pub codex_asks: bool,
    /// A Claude that began in auto or full mode was told to ask (`Session::hold_claude`).
    held_to_ask: bool,
    /// Its agent, which has a way of its own to talk too, was started to speak ACP.
    over_acp: bool,
    /// Whether this turn consumed a pending `FORK_FILES_NOTICE` (restored if launch rolls back).
    had_fork_notice: bool,
    /// Whether this turn exposes the structured question tool (`AskUserQuestion` / `requestUserInput`).
    pub questions_enabled: bool,
    /// True for the whole first Codex turn after a fork whose usage baseline was unknown.
    unknown_fork_turn: bool,
    /// Whether this turn was given the means to ask another agent (`serve_asks`), and how many asks it has made.
    pub can_ask: bool,
    peer_task: Option<String>,
    launch_mode: Mode,
    /// Every call to Ringo's own tool in this turn is put to Ringo first (`Session::may`).
    judged: bool,
    /// Its commands run in Ringo's sandbox.
    leave: Option<Leave>,
    queued_transfer: bool,
    pub handoff_from: Option<usize>,
    /// It helps the turn that `asked_by` names, in that one's folder and on a conversation of its own.
    pub helper: Option<Helper>,
    /// Where this turn's tool leaves tasks for helpers.
    tasks: Option<PathBuf>,
    pub asked: usize,
    /// A turn another agent asked for in the middle of its own: that turn's job, and the file its answer goes in.
    pub asked_by: Option<(usize, PathBuf)>,
    /// Whether the job reported any token count: one that finishes without is recorded as unknown, not left out.
    pub counted: bool,
    /// How many of its model calls reported no count (a pipeline's): its counts are then of the others alone.
    pub uncounted: u32,
    /// The running total its agent last reported inside this job, where a turn's own count is not reported and the
    /// job has a conversation of its own (`Note::TokensSoFar` in a write job).
    so_far: Tokens,
    /// What starting this turn marked as told to its agent: the other agents' turns (job ids) and the turns before a
    /// restart. A turn that fails before its agent takes its message in gives them back (`end_with`).
    told_now: (Vec<usize>, Option<String>),
    /// A persisted task assignment awaiting provider-backed delivery acknowledgement. Process creation is insufficient.
    task_assignment: Option<task_assignment::PreparedAssignment>,
    /// The native provider thread observed for this job; task cursors are scoped to it, not just to the agent.
    task_thread: Option<String>,
    /// The native thread this turn resumed, when it resumed one. Only that thread may stand in for an
    /// unobserved thread id: a fresh turn's activity must never acknowledge an older conversation's cursor.
    task_resume: Option<String>,
    /// The native conversation state a fresh handoff replaced this turn. Restored when the turn fails before any
    /// provider call, so a refused launch leaves the conversation available for retry.
    fresh_rollback: Option<FreshRollback>,
    /// A read turn that began a new native conversation (no thread was resumed), and the bytes of the text sent to
    /// it: its first context report, less this text, measures the agent's fixed base (`Session::bases`).
    fresh_thread: bool,
    sent_bytes: u64,
    measured: bool,
    /// What this turn's own first call measured as the agent's fixed base (set with `measured`): the usage row's
    /// `ctx_first_base`, which `ledger.py base` groups by CLI version.
    first_base: Option<u64>,
    /// The turn began from Ringo's record (a handoff), which the next turn's dwell guard reads.
    started_fresh: bool,
    /// Each model call's input side, in order (`Note::CallInput`): the fixed/carry/growth split of the usage record.
    call_inputs: Vec<u64>,
    /// Reported cache reads and writes on the turn's first call, if both counts were available.
    pub opening_cache: Option<(u64, u64)>,
    /// Optional 5m / 1h ephemeral cache creation token breakdown on the opening call (`None` when absent).
    pub opening_ephemeral_5m: Option<u64>,
    pub opening_ephemeral_1h: Option<u64>,
    /// Counts from Claude `system/init` (`tools`, `mcp_servers`, `plugins`).
    init_tools_count: Option<usize>,
    init_mcp_count: Option<usize>,
    init_plugins_count: Option<usize>,
    /// Provider overage state from `rate_limit_event`.
    using_overage: Option<bool>,
    overage_status: Option<String>,
    /// Optional prefix byte size, tool shape label, and sorted MCP-set hash for usage telemetry.
    prefix_bytes: Option<usize>,
    tool_shape: Option<String>,
    mcp_set_hash: Option<String>,
    /// A resumed turn, as it started: how long the agent had been idle, how full its conversation was, and its
    /// measured fixed base. What `learn_cache_ttl` reads the opening call against.
    opening_resumed: Option<(u64, u64, u64)>,
    /// The agent CLI's version, as it told it (Codex's initialize answer, Claude's system/init): the usage row's `cli_version`.
    cli_version: Option<String>,
    /// The wall-clock time the job started: `started` is monotonic and does not run while the computer sleeps, so
    /// the two clocks disagree by the length of a sleep (see `awake::slept_secs`).
    wall_start: SystemTime,
    /// The wall-clock time the job ended: unlike `started.elapsed()`, this advances while the computer sleeps,
    /// so prompt-cache idle detection stays accurate across Mac sleep.
    wall_end: Option<SystemTime>,
    /// A turn that started fresh from Ringo's record: the inline handoff text and record.md, in bytes.
    record_bytes: Option<(u64, Option<u64>)>,
    /// Only an archive actually referenced in this turn's handoff can be read.
    archive: Option<PathBuf>,
    /// `Session::record_outputs`: the file of earlier command output this turn's conversation was told of, readable too.
    outputs: Option<PathBuf>,
    /// How many times the provider compacted this turn's root conversation in place (`Note::Compacted`).
    pub compactions: u32,
    /// Count of unrecognized vendor stream event types observed in this turn (`Note::UnknownEvent`).
    pub unknown_events: u32,
    /// First sanitized unrecognized event type observed in this turn (never event content).
    pub first_unknown_event: Option<String>,
    /// What the turn cost in USD as its CLI reported it (`Note::CostUsd`), summed over its results; None when unreported.
    pub cost_usd: Option<f64>,
    /// Whether the provider may compact this turn under the policy it started with.
    native_compaction_expected: bool,
    /// Exact byte accounting of assembled text (`Assembly::report`), including a failed admission: the usage row's `assembly`.
    pub assembly: Option<serde_json::Value>,
    /// The observation of this turn's Resume or Fresh decision, when it had one (`decision_ledger`).
    decision: Option<decision_ledger::Observation>,
    /// Whether the provider launch included the Ringo workbench server.
    pub workbench_offered: bool,
    /// Activation telemetry for Ringo's deterministic gateway orchestrator and MCP tool mounting.
    pub optimization_telemetry: Option<gateway::telemetry::OptimizationTelemetry>,
    /// Gateway task_read validator awaiting confirmed delivery before promotion to `Session::task_validators`.
    pending_task_validator: Option<PendingTaskValidator>,
}

#[derive(Clone, Debug)]
struct ConfirmedTaskValidator {
    validator: String,
    native_thread: String,
    /// The `(evidence_id, digest)` pairs the gateway orchestrator delivered on `native_thread`: not sent again there.
    delivered: BTreeSet<(String, String)>,
    /// Cached `task_read` projection matching `validator`, so an `unchanged` validator hit still ranks evidence.
    projection: Option<serde_json::Value>,
}

#[derive(Clone, Debug)]
struct PendingTaskValidator {
    task_id: String,
    validator: String,
    delivered: BTreeSet<(String, String)>,
    projection: Option<serde_json::Value>,
}

/// Per-call contexts split against the agent's fixed base `b` (decompose.py's definitions): fixed = min(c, b),
/// carry = max(0, min(c, first) - b), growth = max(0, c - first). The parts can exceed the total when a turn's first
/// call is below b (fixed and growth then share b - first).
pub fn attribute(contexts: &[u64], b: u64) -> Option<(u64, u64, u64)> {
    let first = *contexts.first()?;
    Some(contexts.iter().fold((0, 0, 0), |(fixed, carry, growth), &c| {
        (
            fixed + c.min(b),
            carry + c.min(first).saturating_sub(b),
            growth + c.saturating_sub(first),
        )
    }))
}

/// Bound command text before it enters a pending tool call or a job's history.
fn command_for_record(command: &str) -> String {
    let command = ringo_safety::secrets::without_secrets(command.trim());
    match command.len() > COMMAND_BYTES {
        // the mark a picked record uses: what is left out here may be what made the command do what it did
        true => {
            let mut end = COMMAND_BYTES - record_select::GAP.len() - 1;
            while !command.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}\n{}", &command[..end], record_select::GAP)
        }
        false => command,
    }
}

impl Job {
    fn message_heading(&self) -> &'static str {
        if self.handoff_from.is_some() {
            "Handoff from another agent"
        } else {
            "The owner's new message"
        }
    }

    fn request_cancel(&self) {
        self.retry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stopped_at
            .get_or_insert_with(Instant::now);
        self.cancel.store(true, Ordering::SeqCst);
    }

    fn announce_stop(&mut self, reason: String) {
        self.push_log(format!("stopping: {reason}"));
        self.announced_stops.insert(reason);
    }

    /// Tokens used so far: the final counts, plus what a running (or stopped) turn's messages reported.
    pub fn tokens_so_far(&self) -> u64 {
        self.tokens.total() + self.live.total()
    }

    /// Whether the turn's agent ran and its protocol told no count: what it used is unknown, which is not zero.
    pub fn tokens_unknown(&self) -> bool {
        let silent = matches!(self.kind, Kind::Agent { agent, .. }
            if agent.spec().adapter.protocol().usage_coverage() == routing::UsageCoverage::Unknown);
        silent && self.pid.is_some() && self.tokens_so_far() == 0
    }

    fn speaks_acp(&self) -> bool {
        self.over_acp
            || matches!(self.kind, Kind::Agent { agent, .. }
                if matches!(agent.spec().adapter, Adapter::Acp | Adapter::Grok))
    }

    pub fn running(&self) -> bool {
        self.status == Status::Running
    }

    pub fn is_fully_applied(&self) -> bool {
        self.applied.applied_all
    }

    pub fn has_unapplied_copy(&self) -> bool {
        self.worktree.is_some() && !self.applied.applied_all && !self.unchanged
    }

    pub fn was_label(&self) -> String {
        self.was_id.map_or(String::new(), |n| format!(" (was #{n})"))
    }

    fn keep_command(&mut self, command: &str) {
        if command.is_empty() {
            return;
        }
        self.commands.retain(|c| c != command);
        self.commands.push_back(command.to_string());
        if self.commands.len() > COMMANDS {
            self.commands.pop_front();
        }
    }

    pub fn age(&self) -> Duration {
        self.elapsed.unwrap_or_else(|| self.started.elapsed())
    }
    pub fn reply(&self) -> String {
        fs::read_to_string(self.dir.join("reply.md")).unwrap_or_default()
    }
    fn push_log(&mut self, line: String) {
        for l in line.lines() {
            self.push(Said::Line(l.to_string()));
        }
    }

    fn push(&mut self, said: Said) {
        let quiet = self.helper.is_some(); // its work is in its log; the conversation has a line for its start and end
        let (Said::Reply(text) | Said::Thought(text) | Said::Step(text) | Said::Line(text) | Said::Looked(_, text)) =
            &said
        else {
            if !quiet {
                // a piece of the reply, whose log line is the whole reply; or output, which the raw log has
                self.fresh.push(said);
            }
            return;
        };
        if let Said::Step(step) = &said {
            self.steps.push(step.lines().next().unwrap_or("").to_string());
        }
        for l in text.lines() {
            if self.log.len() == LOG_LINES {
                self.log.pop_front();
            }
            self.log.push_back(l.to_string());
        }
        if !quiet {
            self.fresh.push(said);
        }
    }

    /// Non-blocking mid-turn efficiency watchdog: flags repetitive read/status polling loops at high context
    /// or context exceeding the handoff ceiling mid-turn, so the user can pause and `/compact` without silent burn.
    pub fn bloat_warning(&self, ctx: u64, threshold: u64) -> Option<String> {
        let key = self.steps.last().and_then(|s| step_poll_key(s));
        if let Some(ref poll_key) = key
            && ctx >= 60_000
        {
            let streak = self
                .steps
                .iter()
                .rev()
                .take_while(|s| step_poll_key(s).as_deref() == Some(poll_key.as_str()))
                .count();
            if streak >= 4 {
                return Some(format!(
                    "⚠ {} ctx · {streak} repeated `{poll_key}` polls — Esc to pause & /compact",
                    fmt_k(ctx)
                ));
            }
        }
        if threshold > 0 && ctx > threshold {
            return Some(format!(
                "⚠ {}/{} ctx — Esc to pause & /compact",
                fmt_k(ctx),
                fmt_k(threshold)
            ));
        }
        None
    }
}

/// Normalizes a shell step line into a short polling key (e.g. `gh api`, `gh run`, `curl`) when it looks like a
/// status/polling command; returns `None` for edits, tests, or non-shell steps so real work resets the streak.
fn step_poll_key(step: &str) -> Option<String> {
    let body = step
        .strip_prefix(parse::FAILED)
        .or_else(|| step.strip_prefix(parse::UNFINISHED))
        .or_else(|| step.strip_prefix(parse::STARTED))
        .unwrap_or(step)
        .trim();
    let cmd = body.strip_prefix("$ ")?.trim_start_matches(['"', '\'']);
    let mut parts = cmd.split_whitespace();
    let first = parts.next()?.trim_matches(['"', '\'', ';']);
    let second = parts.next().map(|s| s.trim_matches(['"', '\'', ';'])).unwrap_or("");
    match (first, second) {
        ("gh", sub @ ("api" | "run" | "pr" | "checks")) => Some(format!("gh {sub}")),
        ("curl" | "sleep" | "ps" | "watch", _) => Some(first.to_string()),
        ("kubectl" | "docker" | "podman", sub @ ("get" | "ps" | "logs" | "describe")) => Some(format!("{first} {sub}")),
        ("git", sub @ ("status" | "log" | "fetch")) => Some(format!("git {sub}")),
        _ => None,
    }
}

/// Codex's retries as the output thread sees them (since when, the last error), shared with the runner so a turn
/// that keeps retrying and then goes quiet is still stopped (`Session::check_retry_stalls`); `stalled` is the message
/// the output thread ends the job with. Of an ACP agent, since when it has been starting.
#[derive(Default)]
pub(crate) struct RetryWatch {
    pub(crate) since: Option<Instant>,
    pub(crate) last: String,
    pub(crate) stalled: Option<String>,
    stopped_at: Option<Instant>,
    /// The output thread is about to reap the process: from here on its pid may be reused, so nothing may signal it.
    pub(crate) done: bool,
}

impl RetryWatch {
    pub(crate) fn record_stop(&mut self, at: Instant) {
        self.stopped_at.get_or_insert(at);
    }

    pub(crate) fn stream_end(&self) -> limits::Clock {
        let mut clock = limits::Clock::now();
        if let Some(stopped_at) = self.stopped_at {
            clock.mono = stopped_at.min(clock.mono);
        }
        clock
    }
}

/// How long an ACP agent has to act on what it was told (a cancel, its closed input) before it is stopped.
const ACP_GRACE: Duration = Duration::from_secs(2);

/// Stops an agent's process group after `ACP_GRACE`, unless it has ended by then: its pid is then no longer its own.
/// `stopped` says afterwards that the end was Ringo's doing.
fn stop_later(watch: Arc<Mutex<RetryWatch>>, pid: u32, stopped: Arc<AtomicBool>) {
    thread::spawn(move || {
        thread::sleep(ACP_GRACE);
        let watch = watch.lock().unwrap_or_else(|e| e.into_inner());
        if !watch.done {
            stopped.store(true, Ordering::SeqCst);
            stop_group(pid, Duration::from_secs(1), false);
        }
    });
}

/// How many of the owner's lines went to a running turn, and whether its stdin has closed: the sender and the reader
/// take the same lock, so a line is either written before the close (and the reader waits until the agent has taken
/// it in) or refused, to go as the next turn. None is lost.
#[derive(Default)]
pub(crate) struct Gate {
    pub(crate) sent: usize,
    pub(crate) closed: bool,
}

/// Something a job adds to the conversation.
#[derive(Clone, Debug, PartialEq)]
pub enum Said {
    /// The agent's reply, as markdown.
    /// A piece of the reply as it is written; the Reply that follows replaces the pieces.
    Partial(String),
    Reply(String),
    /// A stretch of its reasoning, as `Thought::line` tells it.
    Thought(String),
    /// A step it took (a tool call or a command) and what came of it.
    Step(String),
    /// The command of the step that follows and what it printed, for a shell that asked (`Session::show_output`).
    Printed(String),
    /// A line shown as it is: a plain agent's output, or Ringo's note about the job.
    Line(String),
    /// A step that only looked (see `Note::Looked`): the shell counts these; the log keeps each one.
    Looked(&'static str, String),
}

/// Maximum number of internal/background failure diagnostics retained per session.
const MAX_DIAGNOSTICS: usize = 100;

/// One recorded internal or background failure so nothing fails silently (`/dev log` inspects these).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    /// Seconds elapsed since this session opened.
    pub at_secs: u64,
    /// Short subsystem label (e.g. `plan-limits`, `release-check`, `save-conversation`).
    pub source: String,
    /// Exact error or panic message.
    pub detail: String,
}

pub enum Event {
    Note(usize, Note),
    Ended(usize, Status),
    Diagnostic(String, String),
}

/// Live prompt-cache warmth snapshot for an agent, computed on demand from wall-clock idle time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheWarmth {
    pub idle_s: u64,
    pub ttl_s: u64,
    pub remaining_s: u64,
    pub warm: bool,
    pub measured: bool,
}

/// Wall-clock vs. monotonic idle measurement since an agent's last turn ended.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IdleMeasurement {
    pub wall_idle_s: Option<u64>,
    pub mono_idle_s: Option<u64>,
    pub idle_host_slept_s: Option<u64>,
    pub clock_jump: bool,
}

/// Formats remaining cache-warmth seconds for `/context` and the TUI (`"18m left"`, or `"<1m left"` under 60s).
pub fn format_cache_remaining(remaining_s: u64) -> String {
    if remaining_s >= 60 {
        format!("{}m left", remaining_s / 60)
    } else {
        "<1m left".into()
    }
}

pub struct Session {
    pub repo: PathBuf,
    /// Whether `repo` is a git project; outside one, agents can read and answer but not edit in a worktree.
    pub git: bool,
    /// The branch the project is on, read once when the session opens.
    pub branch: Option<String>,
    /// Polymorphic snapshot and `/undo` backend (git repo, bare undo store, or disabled).
    snapshot_store: Arc<dyn snapshot::SnapshotStore>,
    /// Why /undo is off here, when it is.
    pub no_undo: Option<String>,
    /// Partially undone turns and the job count at each undo. A newer turn ends eligibility.
    part_undone: Vec<(usize, usize)>,
    /// Whether the session opened in the owner's home folder (or above it), where no one project is meant.
    pub at_home: bool,
    /// Codex's own folder ($CODEX_HOME, else ~/.codex), whose AGENTS.md Codex reads into every turn.
    pub codex_home: PathBuf,
    pub dir: PathBuf,
    pub jobs: Vec<Job>,
    /// The explicitly selected persistent task, if any. Ordinary conversations leave this None.
    pub selected_task: Option<String>,
    /// Why a task named by a resumed conversation could not be selected; chat still resumes normally.
    pub selected_task_error: Option<String>,
    pub max_jobs: usize,
    /// The backend Ringo pipelines use.
    pub backend: String,
    pub ringo_home: PathBuf,
    /// The command that runs a Ringo pipeline, before its arguments: the `ringo` binary itself in the shell (it
    /// picks the native or the Python runtime as the release gate says); None means `python3 ringo_home/ringo.py`.
    pub pipeline: Option<Vec<OsString>>,
    /// The program each agent runs; tests point these at fakes.
    pub programs: HashMap<Agent, PathBuf>,
    /// Why no job may start now (an agent update is replacing a program), if one may not.
    pub hold: Option<String>,
    threads: HashMap<Agent, String>,
    /// Structured thread lineage, subagent spans, and per-agent conversation coverage across epochs.
    pub trace: trace::TraceLog,
    /// What each agent is told on its first turn after a /restart: Ringo's record of the turns it had not heard.
    told: HashMap<Agent, String>,
    /// Ringo's record of the turns before a /restart that each agent's conversation holds: a fresh start here begins
    /// with it, so a restart neither keeps a long conversation going nor drops what came before it (see `handoff`).
    before: HashMap<Agent, String>,
    /// The file this shell went on from (/restart or `ringo --resume`), whose conversation becomes this one's once it
    /// keeps its own (see `keep`).
    pub source: Option<PathBuf>,
    /// The owner's latest message in the conversation it went on from: how `ringo --resume` lists it until a turn here.
    pub about: String,
    /// `/name TEXT`: a name the owner gave this conversation, kept in `resume.json`.
    pub name: String,
    /// The agents whose last turn in the conversation went on from called a connector: the next keeps them (`reached`).
    reached_before: HashSet<Agent>,
    /// How full each agent's conversation is, in tokens, as its latest call read it (see `handoff`).
    context: HashMap<Agent, u64>,
    /// What resumed turns told of how long each agent's prompt cache really lives (`context_policy::learn_cache_ttl`),
    /// kept in `resume.json`.
    observed_cache_ttl: HashMap<Agent, context_policy::LearnedTtl>,
    /// Startup-loaded PAV isotonic TTL estimates (`ttl-estimates.json`), used only when `RINGO_CACHE_TTL=auto`.
    ttl_estimates: Option<ttl_estimator::TtlEstimates>,
    /// In-memory per-agent sticky tool-shape state (`RINGO_STICKY_TOOLS=0|lean|all`, default `0`).
    sticky_tools: HashMap<Agent, sticky_tools::StickyState>,
    /// Wall-clock end time of each agent's latest completed turn, persisted in `resume.json` so
    /// cache-warmth / idle compaction stays accurate across `/restart` and `ringo --resume`.
    last_turn_wall: HashMap<Agent, SystemTime>,
    /// Each agent's model window, as its CLI last reported it (`Note::Window`); kept across `/clear`, as it is the
    /// model's, not the conversation's.
    windows: HashMap<Agent, u64>,
    /// The other agents' turns each agent's conversation has been told, by job id (see `unheard`).
    heard: HashMap<Agent, BTreeSet<usize>>,
    /// Past this, an agent's next turn starts fresh from Ringo's record instead (tests lower it).
    pub handoff_at: u64,
    /// Whether the turn policy (or turnrun) set `handoff_at`: the owner's number is then used exactly, for every agent.
    pub handoff_pinned: bool,
    /// `RINGO_CONTEXT`, read once when the session opens (tests set the field), or what `/compaction` chose.
    pub context_mode: context_policy::Mode,
    /// The window `/compaction` chose (the mode is then static): the agents are told it too. None: no window chosen.
    pub compaction_window: Option<u64>,
    /// The prices the cost model weighs a fresh start by, for every agent. None: each agent's own
    /// (`context_policy::Price::CODEX` or `CLAUDE`); tests set `Price::TOKENS` to check the token rule alone.
    pub context_price: Option<context_policy::Price>,
    /// `RINGO_EDIT_TX_GUARD=1`, read once when the session opens (tests set the field): an open edit (files changed,
    /// no command run since) then keeps a warm conversation the cost model would start fresh. Off by default: it is
    /// unmeasured and only ever picks the dearer start (`context_policy::decide_with_edit_tx`).
    pub edit_tx_guard: bool,
    /// `RINGO_SELECT_RECORD`: a record that does not hold everything is picked (`record_select`), not cut by age.
    pub select_record: bool,
    /// `RINGO_RECORD_OUTPUTS`: a fresh start of Claude or Codex also gets a file of what its own earlier commands printed
    /// (`command_outputs`). Off by default.
    pub record_outputs: bool,
    /// Tell the shell what each command printed too (`Said::Printed`), with secrets left out. Off by default.
    pub show_output: bool,
    /// Number of zero-token Ringo handoff compactions performed in this session.
    pub compactions: u32,
    /// Cumulative context tokens shed across Ringo handoff compactions in this session.
    pub context_saved: u64,
    /// Ringo-owned post-turn verification gate (`/check auto on|off`, `/check last`).
    pub verify_gate: verify_gate::VerificationGate,
    /// A line for the first read turn's log: the variable's value was not a mode.
    context_note: Option<String>,
    /// The context mode came from the turn policy (an evaluation arm), not from RINGO_CONTEXT.
    context_from_policy: bool,
    /// Each agent's fixed base, as its last three fresh conversations measured it.
    bases: HashMap<Agent, VecDeque<u64>>,
    turn_policy: turn_policy::TurnPolicy,
    /// Evaluation-only transport to a controller-owned isolated native broker.
    #[cfg(feature = "turnrun")]
    trial_broker: Option<PathBuf>,
    /// /separate: each agent keeps a conversation of its own, and they can take turns here at the same time.
    pub separate: bool,
    /// The owner's lines a turn ended before taking in (`steer`): the job and the line, for the shell to send next
    /// (or, the turn stopped, to put back in the input).
    pub returned: Vec<(usize, Agent, String)>,
    /// The first job of the conversation (/clear starts a new one).
    start: usize,
    /// The running total each resumable conversation last reported, by agent and conversation id.
    usage_so_far: HashMap<(Agent, String), Tokens>,
    /// What Claude Code last said each conversation had cost, in dollars: its total takes in the turns before, so a
    /// turn's own cost is what it added.
    cost_so_far: HashMap<(Agent, String), f64>,
    /// Thread-cumulative reasoning tokens last reported (Codex `reasoningOutputTokens`), same key as `usage_so_far`.
    reasoning_so_far: HashMap<(Agent, String), u64>,
    /// Conversations whose `usage_so_far` this process has actually observed a provider total for. A watermark
    /// restored from a kept file can be behind a turn that crashed after the provider advanced, so it is not evidence
    /// of this turn's work until a note reaches this process and re-syncs it.
    usage_synced: HashSet<(Agent, String)>,
    /// How far agents act without asking.
    pub mode: Mode,
    /// How hard they think (see `Tier`).
    pub tier: Tier,
    /// The effort the owner picked by the provider's own name (`low` to `max`, and Codex's `ultra` and `persistent`), in place of the
    /// tier's.
    pub effort: Option<&'static str>,
    /// Claude account whose main turns may orchestrate workflows, independently of effort.
    pub ultracode: Option<Agent>,
    /// Harness-level web/internet access toggle (`/connect web yes|no`), overriding underlying model configs.
    pub web_access: bool,
    /// Connector keywords paused by `/connect pause NAME` so Ringo withholds them from agent turns.
    pub paused_connectors: Vec<String>,
    /// Optional active remote workspace target (SSH, Docker, Podman, or Cloud) attached via `/env use`.
    pub workspace: Option<workspace::WorkspaceTarget>,
    /// `/dev` toggle: when true, prints internal prompt-assembly byte breakdowns and live failure diagnostics.
    pub dev_mode: bool,
    /// Bounded ring buffer of internal/background failures captured during this session (always recorded).
    pub diagnostics: VecDeque<Diagnostic>,
    /// Count of older diagnostics evicted once `diagnostics` reached `MAX_DIAGNOSTICS`.
    pub diagnostics_dropped: usize,
    /// Newly recorded diagnostics waiting to be printed live when `dev_mode` is on.
    pending_dev_diagnostics: VecDeque<Diagnostic>,
    /// Monotonic anchor for relative `mm:ss` timestamps in `/dev log`.
    started_at: Instant,
    /// The model each agent's turns run on, where the owner chose one (`/model`): a name the agent's own program
    /// takes (Claude Code's `--model`, Codex's thread `model`). None for an agent: its own default.
    pub models: HashMap<Agent, String>,
    thread_models: HashMap<Agent, Option<String>>,
    /// Ringo's state folder, where `usage.jsonl` keeps what each finished job used.
    root: PathBuf,
    /// Usage ledger backend (DIP): defaults to `JsonlUsageLedger` at `<root>/usage.jsonl`.
    usage_ledger: std::sync::Arc<dyn usage_ledger::UsageLedger>,
    /// The owner's home folder, where the agents they made for Claude Code are (`.claude/agents`).
    pub home: PathBuf,
    /// The agents set up in the shell that runs this session: the ones a turn here may ask a question in the middle
    /// of its work (`serve_asks`). With none, no turn is given the means to.
    pub peers: Vec<Agent>,
    transfers: VecDeque<peer_handoff::Transfer>,
    /// The program that serves a turn's asks: this one (`ringo ask-server`).
    pub asker: PathBuf,
    /// The last rate-limit event a Claude turn reported here: /usage's fallback when Claude's own answer fails.
    pub claude_limits: Option<serde_json::Value>,
    /// Codex's rate-limit snapshot as its last turn's live updates left it (see `Note::CodexLimits`).
    pub codex_limits: Option<serde_json::Value>,
    /// A keep-awake warning that had no running job to be said to (see `say_awake`).
    awake_note: Option<String>,
    /// Rules that wait for the owner in every mode: ALWAYS_ASK and the owner's own.
    pub always_ask: Vec<String>,
    /// What goes ahead unasked in strict mode by the owner's own rules (`free_rules`).
    pub free_rules: Vec<String>,
    /// Files and folders the owner named in their messages, which agents may read then though they are private.
    named: BTreeSet<PathBuf>,
    /// Rules the owner allowed for this session: answered at once, and given to every later Claude turn.
    pub allowed: BTreeSet<String>,
    /// Command rules the owner explicitly allowed to run outside Ringo's sandbox (`run!`/`start!`/`term!`) this session.
    pub allowed_free: BTreeSet<String>,
    /// Plain lines the ask call answered with `ROUTE: <route>` (a task, not a question): (ask job, route), for the
    /// shell to start.
    pub routed: VecDeque<(usize, String)>,
    /// The owner's own words for the next launch, as they typed them: before any `{#N}` expansion, and without
    /// Ringo's own wording around them (a /discuss opener, a review's revision) or an asking agent's question. Only
    /// these reach the owner-rules ledger (`handoff`); a launch takes them, so a launch they were not set for (an
    /// agent's ask, a launch refused before its handoff) adds no owner rule and takes none back.
    pub owner_words: Option<String>,
    /// For a turn Ringo takes again by itself: the names of the servers of `/mcp` that the first one had. Its words are
    /// not the owner's to the ledger, which has them already.
    pub retry_names: Option<String>,
    tx: wake::EventSender,
    rx: Receiver<Event>,
    /// Holds the computer awake while a model call runs (`awake`); off in tests and with RINGO_KEEP_AWAKE=0.
    awake: Option<awake::KeepAwake<awake::System>>,
    /// Warm persistent `claude` and `codex app-server` subprocesses (guarded by config fingerprint, sleep/wake, and reset).
    warm: warm::WarmPool,
    /// Pending warm-session reset notices to attach to an agent's next job log.
    warm_notes: HashMap<Agent, String>,
    /// Conversations the provider compacted in place since owner task state was last fully delivered and
    /// acknowledged on them (`Note::Compacted`). Their cursors are removed on disk; this in-memory copy keeps the next
    /// assignment complete even if that removal failed. Cleared by a full assignment's acknowledgement, and only once a
    /// retried removal of every task's cursor on that conversation has succeeded.
    compacted_threads: HashSet<(Agent, String)>,
    /// `RINGO_PROMPT_MAX_BYTES`: an opt-in host ceiling on the UTF-8 bytes of the text Ringo assembles for one agent
    /// turn. None (the default): no ceiling. Past it, the turn is refused before any model call, never clipped.
    pub prompt_ceiling: Option<usize>,
    /// `RINGO_PROMPT_MAX_BYTES` was set but is not a positive whole number: every agent turn is refused, saying so,
    /// rather than run without the ceiling the owner asked for.
    pub prompt_ceiling_error: Option<String>,
    /// The last prompt assembly report of each agent's turn (`/context`).
    last_assembly: HashMap<Agent, serde_json::Value>,
    /// Exact byte breakdown of Ringo-appended base instructions per agent (`/context`).
    last_base_parts: HashMap<Agent, base_prompt::BaseBreakdown>,
    /// Locally configured MCP server names discovered once when the session opens.
    pub configured_mcps: Vec<String>,
    /// Whether Resume or Fresh decisions are observed (`decision_ledger`); off only for a matched check without them.
    pub observe_decisions: bool,
    /// Confirmed gateway `task_read` validators per `(agent, task_id)`, gated by thread continuity and delivery.
    task_validators: HashMap<(Agent, String), ConfirmedTaskValidator>,
    /// Track B, opt-in with `RINGO_GATEWAY_ORCHESTRATOR=1` (off by default, unmeasured): before a turn with a
    /// selected task, Ringo reads the task's evidence through its gateway and puts a few relevant excerpts it has
    /// not yet sent on that conversation into the prompt. Read once when the session opens.
    pub gateway_orchestrator: bool,
    /// Track B, opt-in with `RINGO_TOOLS_MCP=1` (off by default, unmeasured): Claude and Codex read turns with a
    /// selected task get the task-scoped `ringo tools --mcp` server (`select_read`, `batch_read`). Read once when
    /// the session opens, as `RINGO_CONTEXT_MCP` is fixed for the process.
    pub tools_mcp: bool,
    /// Opt-in (`RINGO_NATIVE_TOOLS=1`): Claude, Codex and the local worker get Ringo's own file tool (`workbench`).
    /// Off, every agent is started and told exactly as without it. Alone (`additive`, for comparisons) it is the
    /// tool without commands of its own, in place of some of Claude's.
    pub native_tools: bool,
    /// What `RINGO_NATIVE_TOOLS=1` gives Claude and Codex, and `choice` them alone: the tool with all its steps, under
    /// Ringo's checks, beside the file tools and the shell they have.
    pub native_choice: bool,
    /// `RINGO_NATIVE_TOOLS=strict`: and nothing else for files and commands. Claude is started without its built-in
    /// tools and Codex without its shell and with a sandbox its own edits cannot leave a mark in.
    pub native_strict: bool,
    /// The access chosen in Ringo is the only one that counts, whatever the owner saved or chose in an agent's own app.
    /// On wherever the owner works; off for the bare engine.
    pub firm_access: bool,
    /// Ask mode lets edits in the folder through (`/undo` takes them back), as the terminal's does. Off, it asks about
    /// each, as the desktop's does. Counts with `firm_access` alone.
    pub folder_edits_go: bool,
    /// The question the owner is typing a secret for. It stays the pending one until it is answered or gone.
    pub held_ask: Option<(usize, String)>,
    /// True when this `Session` is running a closed-Ringo scheduled turn (`ringo schedule run`): bare env, no secrets.
    pub scheduled_closed: bool,
    /// Snapshotted `PATH` for a closed-Ringo scheduled turn (5.5 bare env).
    pub scheduled_path: Option<String>,
    /// `RINGO_NATIVE_TOOLS=cli`: zero-MCP mode. Keeps Claude in `--safe-mode`, exposes `ringo` on `PATH` with
    /// `RINGO_DO_*` env defaults, trims dead `Agent` schema, and adds a short Bash-first optional hint.
    pub native_cli: bool,
    /// Commands agents left running (`background`), as last looked at, and what is to be said of those that ended.
    background: Vec<Behind>,
    background_at: Option<Instant>,
    background_news: Vec<String>,
    /// One-shot flag consumed by `launch_turn` for `/plan` read-only turns that may ask questions.
    next_planning: bool,
    /// Claude agents awaiting `--fork-session` on their next turn (maps agent -> parent session id).
    pending_fork: HashMap<Agent, String>,
    /// Agents that have not yet been told this conversation was forked and files were not rolled back.
    fork_notice: HashSet<Agent>,
    /// Forked Codex/agy threads whose usage baseline at the fork point was unknown: the first turn
    /// reports unknown usage (never zero) and establishes the baseline for later turns.
    unknown_usage_fork: HashSet<(Agent, String)>,
    /// Active `/discuss` talk persisted in `resume.json` so a restart restores it paused.
    pub kept_talk: Option<KeptTalk>,
    /// Copies listed in `resume.json` whose folder or base commit was gone (named once on startup).
    pub restored_warnings: Vec<String>,
    /// Job IDs of finished copies restored from `resume.json` on `go_on`.
    pub restored_copies: Vec<usize>,
    /// `RINGO_POST_TOOL_FOLD_BYTES`, read once when the session opens: how long a command's output may be before
    /// Claude is given a part of it.
    pub post_tool_fold: Option<usize>,
    /// The local model that reads replies for the state ledger, when `RINGO_SLM_DELTA_MODEL` names one.
    pub extractor: Option<slm_delta::Extractor>,
}

/// Persistent snapshot of an active `/discuss` talk kept in `resume.json`.
/// Restored paused so a restart never launches another turn on its own.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct KeptTalk {
    pub order: Vec<String>,
    pub at: usize,
    pub job: usize,
    pub count: usize,
    pub limit: usize,
    pub passes: usize,
    #[serde(default)]
    pub said: Vec<String>,
    #[serde(default)]
    pub was_running: bool,
    #[serde(default)]
    pub elapsed_secs: u64,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
enum KeptStatus {
    Done,
    Failed(String),
    Cancelled,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct KeptCopy {
    old_id: usize,
    worktree: PathBuf,
    base: String,
    #[serde(default)]
    head_then: Option<String>,
    agent: String,
    title: String,
    #[serde(default)]
    title_full: Option<String>,
    status: KeptStatus,
    #[serde(default)]
    unchanged: bool,
    #[serde(default)]
    applied: AppliedSet,
    #[serde(default)]
    touched: Vec<String>,
    #[serde(default)]
    task_thread: Option<String>,
    #[serde(default)]
    so_far: Option<[u64; 4]>,
    #[serde(default)]
    job_dir: Option<PathBuf>,
    #[serde(default)]
    notes: Vec<ReviewNote>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    commit_sha: Option<String>,
    #[serde(default)]
    pushed_remote: Option<String>,
    #[serde(default)]
    pr: Option<copy_git::PrState>,
}

/// `RINGO_PROMPT_MAX_BYTES`: unset or empty is no ceiling; a positive whole number of bytes is the ceiling; anything
/// else is an error (the owner asked for a ceiling, so turns are refused rather than run without one).
pub fn prompt_ceiling_from(value: Option<&str>) -> Result<Option<usize>, String> {
    match value.map(str::trim) {
        None | Some("") => Ok(None),
        Some(text) => match text.parse::<usize>() {
            Ok(n) if n > 0 => Ok(Some(n)),
            _ => Err(format!(
                "RINGO_PROMPT_MAX_BYTES={text:?} is not a positive whole number of bytes: no agent turn is \
                              sent until it is fixed or unset (nothing was sent and no model call was made)"
            )),
        },
    }
}

/// The exact composition of the text Ringo assembled for one agent turn, in UTF-8 bytes. The components are exact
/// substrings of what is sent: the task assignment, Ringo's records (the handoff record with its anchor, and the
/// turns before a restart), the owner's current message, and the envelope (everything else Ringo adds: headers,
/// pointers, the turns still at work, a policy instruction, a connector note, separators), which is the total less
/// the other three. What the provider adds (its system prompt, tools, a resumed conversation's history) is not in
/// this text and is reported as unknown, never as zero; no output reserve is known here, so none is reported.
pub struct Assembly {
    pub assignment: Option<(usize, task_assignment::AssignmentKind)>,
    pub record: usize,
    pub message: usize,
    pub total: usize,
    pub resumed: bool,
}

impl Assembly {
    fn assignment_bytes(&self) -> usize {
        self.assignment.map_or(0, |(bytes, _)| bytes)
    }

    pub fn envelope(&self) -> usize {
        self.total
            .saturating_sub(self.assignment_bytes() + self.record + self.message)
    }

    /// The usage row's and `/context`'s record. Byte counts are measurements; `estimate_tokens` is labelled an
    /// estimate (bytes / 4, not a tokenizer); `caps` are bounds the code enforces, not sizes.
    pub fn report(&self, ceiling: Option<usize>) -> serde_json::Value {
        let kind = self.assignment.map(|(_, kind)| match kind {
            task_assignment::AssignmentKind::Full => "full",
            task_assignment::AssignmentKind::Delta => "delta",
        });
        let mut caps = serde_json::json!({
            "record_with_anchor_bytes": RECORD_BYTES, "anchor_bytes": ANCHOR_BYTES,
            "assignment_bytes": task_assignment::DEFAULT_CONTEXT_BUDGET,
        });
        if let Some(ceiling) = ceiling {
            caps["host_prompt_bytes"] = ceiling.into();
        }
        serde_json::json!({
            "unit": "utf8_bytes",
            "assignment": self.assignment_bytes(), "assignment_kind": kind,
            "anchor_record": self.record, "envelope": self.envelope(), "current_message": self.message,
            "total": self.total,
            "estimate_tokens": {"total": self.total / 4, "method": "estimate: UTF-8 bytes / 4, not a tokenizer count"},
            "provider_overhead": "unknown: the provider's system prompt, tools and any resumed history are not in this text",
            "resumed_conversation": self.resumed,
            "caps": caps,
        })
    }

    /// One line for the job's log.
    pub fn line(&self) -> String {
        let kind = match self.assignment {
            Some((_, task_assignment::AssignmentKind::Full)) => " (full)",
            Some((_, task_assignment::AssignmentKind::Delta)) => " (delta)",
            None => "",
        };
        format!(
            "prompt assembly: {} bytes = assignment {}{kind} + record {} + envelope {} + your message {}; about {} \
                 (estimate, bytes/4); the provider's system prompt, tools{} are not counted here",
            self.total,
            self.assignment_bytes(),
            self.record,
            self.envelope(),
            self.message,
            fmt_k(self.total as u64 / 4),
            if self.resumed {
                " and the resumed conversation"
            } else {
                ""
            }
        )
    }

    /// Why the turn must not be sent, if the owner's ceiling refuses it: each component named, nothing clipped.
    pub fn refusal(&self, ceiling: Option<usize>, error: Option<&str>) -> Option<String> {
        if let Some(error) = error {
            return Some(error.to_string());
        }
        let ceiling = ceiling?;
        (self.total > ceiling).then(|| format!(
            "this turn's text is {} bytes, over RINGO_PROMPT_MAX_BYTES={ceiling}: task assignment {}, Ringo's record {}, \
             envelope {}, your message {}. Nothing was sent or cut and no model call was made: shorten your message or \
             the task's required state, start a new conversation (/clear), or raise or unset the ceiling.",
            self.total, self.assignment_bytes(), self.record, self.envelope(), self.message))
    }
}

/// Tokens as a log line says them: 12.3k.
fn fmt_k(n: u64) -> String {
    format!("{:.1}k", n as f64 / 1e3)
}

/// An earlier turn that changed files often shows big pieces of that code in its reply as well, and later turns may
/// have changed it since. The inline record leaves out each fenced block of such a reply past 40 lines or 1,600 bytes,
/// with a line where it was; everything else is kept byte for byte. The whole record keeps the reply as it was, and the
/// inline record is then not complete, so the agent is told where the whole one is (`record_full`).
fn elide_code_blocks(reply: &str) -> String {
    // a fence: three or more backticks or tildes, as Markdown opens a code block
    let fence = |line: &str| -> Option<(char, usize)> {
        let text = line.trim_start();
        let c = text.chars().next().filter(|c| *c == '`' || *c == '~')?;
        let n = text.chars().take_while(|x| *x == c).count();
        (n >= 3).then_some((c, n))
    };
    if !reply.contains("```") && !reply.contains("~~~") {
        return reply.to_string();
    }
    let lines: Vec<&str> = reply.split_inclusive('\n').collect();
    let mut out = String::with_capacity(reply.len());
    let mut i = 0;
    while i < lines.len() {
        let Some((c, n)) = fence(lines[i]) else {
            out.push_str(lines[i]);
            i += 1;
            continue;
        };
        // it closes on the same character, at least as many and nothing else; one that never closes is kept as it is
        let close = (i + 1..lines.len()).find(|&k| {
            let text = lines[k].trim();
            text.len() >= n && text.chars().all(|x| x == c)
        });
        let Some(close) = close else {
            lines[i..].iter().for_each(|line| out.push_str(line));
            break;
        };
        let body = &lines[i + 1..close];
        if body.len() > 40 || body.iter().map(|line| line.len()).sum::<usize>() > 1600 {
            let end = &lines[close][lines[close].trim_end_matches(['\r', '\n']).len()..]; // its own line end
            out.push_str(&format!(
                "[a {}-line code block is left out here; the whole reply is in the record]{end}",
                body.len()
            ));
        } else {
            lines[i..=close].iter().for_each(|line| out.push_str(line));
        }
        i = close + 1;
    }
    out
}

/// A conversation `ringo --resume` can go on with: its file, when it was kept and the owner's latest message.
#[derive(Debug, Clone, PartialEq)]
pub struct Kept {
    pub path: PathBuf,
    pub saved: u64,
    pub about: String,
}

/// The conversations kept for `folder` (a session's `repo`) under the state `root`, newest first.
pub fn kept(root: &Path, folder: &Path) -> Vec<Kept> {
    let Ok(shells) = fs::read_dir(resolved(&root.join("shell"))) else {
        return Vec::new();
    }; // as `Session::new` names it
    let mut all: Vec<Kept> = shells
        .flatten()
        .filter_map(|shell| {
            let path = shell.path().join(KEPT);
            let kept: serde_json::Value = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
            (Path::new(kept["folder"].as_str()?) == folder).then(|| Kept {
                saved: kept["saved"].as_u64().unwrap_or(0),
                about: kept["about"].as_str().unwrap_or_default().to_string(),
                path,
            })
        })
        .collect();
    all.sort_by_key(|k| std::cmp::Reverse(k.saved));
    all
}

/// A conversation found by `ringo --resume WORDS` or `/find WORDS`.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub path: PathBuf,
    pub folder: PathBuf,
    pub saved: u64,
    pub about: String,
    pub name: String,
    pub matched: String,
}

/// Search the saved text of every project's conversations, newest first. A damaged file is skipped and counted.
pub fn search_kept(root: &Path, words: &str) -> (Vec<Found>, usize) {
    let Ok(shells) = fs::read_dir(resolved(&root.join("shell"))) else {
        return (Vec::new(), 0);
    };
    let needle = words.to_lowercase();
    let mut damaged = 0usize;
    let mut all = Vec::new();
    for shell in shells.flatten() {
        let dir = shell.path();
        let path = dir.join(KEPT);
        let kept: serde_json::Value = match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(v) => v,
                Err(_) => {
                    damaged += 1;
                    continue;
                }
            },
            Err(_) => continue,
        };
        let Some(folder) = kept["folder"].as_str().map(PathBuf::from) else {
            damaged += 1;
            continue;
        };
        let about = kept["about"].as_str().unwrap_or_default().to_string();
        let name = kept["name"].as_str().unwrap_or_default().to_string();
        let saved = kept["saved"].as_u64().unwrap_or(0);
        let text_path = kept["conversation"]
            .as_str()
            .map(PathBuf::from)
            .unwrap_or_else(|| dir.join("conversation.txt"));
        let text = match fs::read_to_string(&text_path) {
            Ok(t) => t,
            Err(_) if text_path.exists() => {
                damaged += 1;
                continue;
            }
            Err(_) => String::new(),
        };
        let hay = format!("{name}\n{about}\n{text}").to_lowercase();
        if !needle.is_empty() && !hay.contains(&needle) {
            continue;
        }
        let matched = text
            .lines()
            .chain(std::iter::once(name.as_str()))
            .chain(std::iter::once(about.as_str()))
            .find(|line| line.to_lowercase().contains(&needle))
            .unwrap_or(about.as_str())
            .to_string();
        all.push(Found {
            path,
            folder,
            saved,
            about,
            name,
            matched,
        });
    }
    all.sort_by_key(|k| std::cmp::Reverse(k.saved));
    (all, damaged)
}

/// Strip control characters so a name or a matching line cannot move the cursor.
pub fn clean_shown(text: &str) -> String {
    text.chars().filter(|c| !c.is_control() || *c == '\t').collect()
}

/// The strings in a JSON list (none if it is not one).
fn list_names(v: &serde_json::Value) -> impl Iterator<Item = &str> {
    v.as_array().into_iter().flatten().filter_map(|n| n.as_str())
}

/// The first line of the ground-truth anchor (`ground_truth_anchor`), which a carried record may still begin with.
const GROUND_TRUTH_HEAD: &str = "### Ground truth (pinned across compaction)\n";
const RECORD_POINTER_HEAD: &str = "(these turns uncut:";

/// Whether a line of a record starts a turn: its header (the owner's, or another agent's question that Ringo
/// relayed), a restart separator or a pointer to the uncut turns.
fn starts_turn(line: &str) -> bool {
    let header = line.strip_prefix('#').is_some_and(|rest| {
        let after = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        let head = after.strip_prefix(" · ").filter(|_| after.len() < rest.len());
        head.is_some_and(|head| {
            head.starts_with("the owner to ")
                || head
                    .lines()
                    .next()
                    .and_then(|line| line.split_once(" (relayed by Ringo): "))
                    .is_some_and(|(who, _)| who.contains(" asked "))
        })
    });
    header || line.starts_with("(Ringo restarted here") || line.starts_with(RECORD_POINTER_HEAD)
}

/// Prefer a turn boundary after the cut. If the last turn does not fit, keep its recent text before the archive link.
fn turn_start(text: &str, at: usize) -> usize {
    let next = |from: usize| text[from..].find('\n').map_or(text.len(), |i| from + i + 1);
    let cut_line = text[..at].rfind('\n').map_or(0, |i| i + 1);
    let fallback = if cut_line == at { at } else { next(at) };
    let mut line = fallback;
    while line < text.len() {
        let rest = &text[line..];
        if starts_turn(rest) && !rest.starts_with(RECORD_POINTER_HEAD) {
            return line;
        }
        line = next(line);
    }
    // If there is no complete line of reply left, keep the suffix of the cut line. A partial pointer is unusable.
    if (fallback == text.len() || text[fallback..].starts_with(RECORD_POINTER_HEAD))
        && !text[cut_line..].starts_with(RECORD_POINTER_HEAD)
    {
        at
    } else {
        fallback
    }
}

/// The newest `room` bytes of `record` at most, from a turn's start where it has one (else a line's), saying so with
/// `marker` when the earliest are cut.
fn newest_with(record: &str, room: usize, marker: &str) -> String {
    if record.len() <= room {
        return record.to_string();
    }
    if room < marker.len() {
        return String::new();
    }
    let at = (record.len() - (room - marker.len())..record.len())
        .find(|&i| record.is_char_boundary(i))
        .unwrap_or(record.len());
    format!("{marker}{}", &record[turn_start(record, at)..])
}

/// The newest `room` bytes of `record` at most, from a turn's start, saying so when the earliest are cut.
fn newest(record: &str, room: usize) -> String {
    newest_with(record, room, "(the earliest turns before the restart are cut)\n")
}

/// The inline record's line of files the turns read, newest first (`files` are in that order, none repeated): at most
/// `READ_LINE_PATHS` of them and `max` bytes in all, stopping before the path that would cross either, and ending
/// with how many more are in the whole record when some are cut. Empty when nothing fits.
fn read_line(files: &[&str], max: usize) -> (String, usize) {
    let prefix = READ_LINE_PREFIX;
    let tail = |more: usize| {
        if more == 0 {
            String::new()
        } else {
            format!(" and {more} more (in the whole record)")
        }
    };
    let mut shown = String::new();
    let mut count = 0;
    for f in files.iter().take(READ_LINE_PATHS) {
        let next = format!("{shown}{}{f}", if count == 0 { "" } else { ", " });
        // the line, its newline and the tail it would then need
        if prefix.len() + next.len() + tail(files.len() - count - 1).len() + 1 > max {
            break;
        }
        shown = next;
        count += 1;
    }
    match count {
        0 => (String::new(), 0),
        _ => (format!("{prefix}{shown}{}\n", tail(files.len() - count)), count),
    }
}

/// How many bytes of detail a fresh start's record may add to its lean form (see `Session::record_with`).
///
/// The cost model counts `0.75 * (fills - base)` tokens saved on every call by a fresh start. The record may spend at
/// most half of that (`3/8 * (fills - base)` tokens, 4 bytes each). The decision is made on the lean record and the
/// handoff takes this cap less the text it adds around the record, so the whole text sent stays within it and cannot
/// trip the half-size guard (`about * 2 <= fills`) or the cost model's cover condition. When the cost model decided,
/// the handoff also keeps the cap to `context_policy::record_room` (its per-call bar), so the text sent is fresh by the same
/// rule. With no measured base, half of the conversation is assumed to be the fixed base.
fn record_cap(fills: u64, base: Option<u64>) -> usize {
    4 * (fills.saturating_sub(base.unwrap_or(fills / 2)) * 3 / 8) as usize
}

const RECORD_CUT: &str = "… (cut; the whole is in the record)";

/// A prefix within a byte budget, with the notice inside that budget and no split UTF-8 codepoint.
fn record_head(text: &str, room: usize) -> String {
    if text.len() <= room {
        return text.to_string();
    }
    if room < RECORD_CUT.len() {
        return String::new();
    }
    let mut at = room - RECORD_CUT.len();
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    format!("{}{RECORD_CUT}", &text[..at])
}

/// Files as Ringo's record names them: the first 20, then how many more.
fn files(names: &BTreeSet<String>) -> String {
    let shown: Vec<&str> = names.iter().take(20).map(String::as_str).collect();
    match names.len().checked_sub(20).filter(|&more| more > 0) {
        Some(more) => format!("{} and {more} more", shown.join(", ")),
        None => shown.join(", "),
    }
}

/// Where Ringo keeps private state: the same root as its releases (RINGO_RELEASE_HOME or ~/.local/share/ringo).
pub fn state_root() -> PathBuf {
    if let Some(root) = std::env::var_os("RINGO_RELEASE_HOME") {
        return PathBuf::from(root);
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .unwrap_or_default();
    PathBuf::from(home).join(".local/share/ringo")
}

/// What `.github/workflows/release.yml` builds with as RINGO_BUILD_HOME: a prebuilt binary, which cannot know at build
/// time where it will live. Its runtime files (ringo.py, prompts, plans) come in the same release archive.
pub const RELEASE_HOME: &str = "@release";

/// The directory whose ringo.py, prompts and plans this binary uses.
pub fn ringo_home() -> PathBuf {
    runtime_home().0
}

/// The runtime directory and the setting or installation that selected it.
pub fn runtime_home() -> (PathBuf, &'static str) {
    if let Some(home) = std::env::var_os("RINGO_HOME") {
        return (PathBuf::from(home), "RINGO_HOME");
    }
    match env!("RINGO_BUILD_HOME") {
        "" => (
            Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf(),
            "build checkout",
        ),
        RELEASE_HOME => {
            let exe = std::env::current_exe()
                .ok()
                .map(|e| std::fs::canonicalize(&e).unwrap_or(e));
            release_runtime_home(exe.as_deref(), &state_root(), COMMIT)
        }
        home => (PathBuf::from(home), "RINGO_BUILD_HOME"),
    }
}

/// Where a prebuilt binary's runtime files are: beside the binary when unpacked in place, else in the state root.
pub fn release_home(exe: Option<&Path>, state: &Path, commit: &str) -> PathBuf {
    release_runtime_home(exe, state, commit).0
}

fn release_runtime_home(exe: Option<&Path>, state: &Path, commit: &str) -> (PathBuf, &'static str) {
    // A hand-unpacked install can still have the previous release's runtime beside the replaced binary.
    if let Some(dir) = exe.and_then(Path::parent).filter(|dir| dir.join("ringo.py").is_file())
        && std::fs::read_to_string(dir.join(".ringo-commit")).map_or_else(
            |err| err.kind() == std::io::ErrorKind::NotFound,
            |id| id.trim() == commit,
        )
    {
        return (dir.to_path_buf(), "beside executable");
    }
    (state.join("install").join(commit), "installed runtime bundle")
}

/// Whether this binary is a prebuilt release's (its runtime files are its archive's, not a checkout's).
pub fn is_release_build() -> bool {
    matches!(env!("RINGO_BUILD_HOME"), RELEASE_HOME)
}

/// The commit this binary was built from; empty for a build outside git.
pub const COMMIT: &str = env!("RINGO_COMMIT");

pub fn python() -> OsString {
    std::env::var_os("RINGO_PYTHON").unwrap_or_else(|| if cfg!(windows) { "python" } else { "python3" }.into())
}

/// Whether the shell runs under WSL (the Windows Subsystem for Linux): Windows' own tools like `clip.exe` are then
/// reachable on PATH, and the shell uses them where Linux's own clipboard tools are missing.
pub fn is_wsl() -> bool {
    wsl_from(
        std::env::var_os("WSL_DISTRO_NAME").as_deref(),
        std::env::var_os("WSLENV").is_some(),
        std::fs::read_to_string("/proc/version").ok().as_deref(),
    )
}

/// The testable core of `is_wsl`: WSL sets `WSL_DISTRO_NAME` for every process; its `/proc/version` carries
/// `microsoft` in some casing; `WSLENV` alone is only a hint, but nothing else sets it with that name.
fn wsl_from(distro: Option<&std::ffi::OsStr>, wslenv: bool, proc_version: Option<&str>) -> bool {
    distro.is_some() || wslenv || proc_version.is_some_and(|v| v.to_ascii_lowercase().contains("microsoft"))
}

/// Whether a program is on PATH (or is an existing path).
pub fn installed(program: &Path) -> bool {
    if program.components().count() > 1 {
        return program.is_file();
    }
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths)
            .any(|d| d.join(program).is_file() || (cfg!(windows) && d.join(program).with_extension("exe").is_file()))
    })
}

pub(crate) fn private_dir(path: &Path) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(format!(
            "{}: refusing to use symlink as private directory",
            path.display()
        ));
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if fs::symlink_metadata(path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .file_type()
        .is_symlink()
    {
        return Err(format!(
            "{}: refusing to use symlink as private directory",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Every entry of `<root>/cache_ttl.json`, whoever wrote it. A missing or corrupt file has none, and a corrupt entry
/// does not lose the others.
fn read_global_cache_ttl(root: &Path) -> std::io::Result<Vec<(String, context_policy::LearnedTtl)>> {
    let entries: Vec<serde_json::Value> = match fs::read(root.join(GLOBAL_CACHE_TTL)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        read => serde_json::from_slice(&read?).unwrap_or_default(),
    };
    Ok(entries
        .into_iter()
        .filter_map(|e| serde_json::from_value(e).ok())
        .collect())
}

/// The cache lives in `<root>/cache_ttl.json` that still hold here. A file that cannot be read has none, so that
/// Ringo always starts.
fn load_global_cache_ttl(root: &Path) -> HashMap<Agent, context_policy::LearnedTtl> {
    let now = limits::unix_now();
    let pairs = read_global_cache_ttl(root).unwrap_or_default();
    let known = pairs.into_iter().filter_map(|(name, learned)| {
        let agent = Agent::from_name(&name)?;
        let default_s = agent.spec().adapter.protocol().cache_ttl_s()?;
        learned.holds(default_s, now).then_some((agent, learned))
    });
    known.collect()
}

/// Has `learn` add to what every session knows of one agent's cache, and returns the result. It is read, learned from
/// and written under one lock, so that no session undoes what another learned meanwhile. The entries of other agents,
/// and of this one under another assumed life (`default_s`), stay as they are.
fn update_global_cache_ttl(
    root: &Path,
    agent: Agent,
    default_s: u64,
    learn: impl Fn(Option<context_policy::LearnedTtl>) -> Option<context_policy::LearnedTtl>,
) -> std::io::Result<Option<context_policy::LearnedTtl>> {
    let path = root.join(GLOBAL_CACHE_TTL);
    let _guard = state_file::lock(&path)?;
    let mut pairs = read_global_cache_ttl(root)?;
    let is_this = |(name, l): &(String, context_policy::LearnedTtl)| name == agent.name() && l.default_s == default_s;
    let shared = pairs.iter().find(|p| is_this(p)).map(|p| p.1);
    let updated = learn(shared);
    if updated != shared {
        pairs.retain(|p| !is_this(p));
        pairs.extend(updated.map(|l| (agent.name().to_string(), l)));
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        state_file::replace(&path, &serde_json::to_vec(&pairs)?)?;
    }
    Ok(updated)
}

/// An absolute path with symlinks and `..`/`.` components resolved, even when the tail does not exist yet.
pub(crate) fn resolved(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            std::path::Component::Prefix(p) => out.push(p.as_os_str()),
            std::path::Component::RootDir => out.push(std::path::Component::RootDir.as_os_str()),
            std::path::Component::CurDir => {}
            std::path::Component::Normal(part) => {
                out.push(part);
                if let Ok(real) = out.canonicalize() {
                    out = real;
                }
            }
            std::path::Component::ParentDir => {
                out.pop();
                if let Ok(real) = out.canonicalize() {
                    out = real;
                }
            }
        }
    }
    out
}

/// The tools that change one file they name.
const EDITS: [&str; 3] = ["Edit", "Write", "NotebookEdit"];

fn named_file(p: &Permission) -> Option<&str> {
    let named = ["file_path", "notebook_path"]
        .iter()
        .find_map(|k| p.input.get(k)?.as_str());
    named.filter(|n| !n.is_empty())
}

/// Vendor auto-update, telemetry, and non-essential traffic kill-switches forced on every agent subprocess.
const AGENT_KILL_SWITCHES: &[(&str, &str)] = &[
    ("RINGO_CHILD", "1"),
    ("DISABLE_AUTOUPDATER", "1"),
    ("DISABLE_TELEMETRY", "1"),
    ("DISABLE_ERROR_REPORTING", "1"),
    ("DISABLE_BUG_COMMAND", "1"),
    ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
    ("CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY", "1"),
    ("DO_NOT_TRACK", "1"),
    ("NO_UPDATE_NOTIFIER", "1"),
    ("NPM_CONFIG_UPDATE_NOTIFIER", "false"),
    ("NPM_CONFIG_FUND", "false"),
    ("HOMEBREW_NO_AUTO_UPDATE", "1"),
    ("CODEX_DISABLE_UPDATE_CHECK", "1"),
    ("GEMINI_CLI_DISABLE_TELEMETRY", "1"),
];

/// Minimal per-provider read/write config directories allowed inside the OS agent sandbox so one provider CLI
/// cannot read or tamper with another provider's credentials or arbitrary host files.
fn provider_rw_paths(spec: &registry::Spec, home: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = match spec.adapter {
        Adapter::Claude => vec![
            home.join(".claude"),
            home.join(".claude.json"),
            home.join(".config/claude"),
            home.join(".local/share/claude"),
            home.join(".cache/claude"),
        ],
        Adapter::Codex => vec![
            home.join(".codex"),
            home.join(".config/codex"),
            home.join(".cache/codex"),
        ],
        Adapter::Grok => vec![home.join(".grok"), home.join(".config/grok"), home.join(".cache/grok")],
        Adapter::Agy => vec![
            home.join(".gemini"),
            home.join(".config/gemini"),
            home.join(".cache/gemini"),
        ],
        Adapter::Local | Adapter::Acp | Adapter::Plain => Vec::new(),
    };
    if let Some(account) = &spec.account {
        out.push(account.clone());
    }
    out
}

/// Removes sensitive API keys, endpoint overrides, and loader/shell injection variables from a child `Command`
/// without setting agent-turn kill-switches (used for explicit owner-initiated commands like `/update`).
pub fn scrub_env(cmd: &mut Command) {
    for (key, _) in std::env::vars_os() {
        if withheld(&key.to_string_lossy()) {
            cmd.env_remove(&key);
        }
    }
}

/// The agent child's environment: no API keys or endpoint overrides (subscription logins only), vendor auto-updater
/// and telemetry kill-switches forced on, and RINGO_CHILD so an agent cannot start another shell.
pub fn agent_env(cmd: &mut Command) {
    scrub_env(cmd);
    for &(key, value) in AGENT_KILL_SWITCHES {
        cmd.env(key, value);
    }
}

/// Whether a variable is kept from every agent (`agent_env`).
fn withheld(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.ends_with("API_KEY")
        || upper.ends_with("AUTH_TOKEN")
        || upper.starts_with("DYLD_")
        || upper.starts_with("LD_")
        || matches!(
            upper.as_str(),
            "OPENAI_BASE_URL"
                | "OPENAI_API_BASE"
                | "OPENAI_ACCESS_TOKEN"
                | "ANTHROPIC_BASE_URL"
                | "OPENAI_IDENTITY_TOKEN_FILE"
                | "OPENAI_WORKLOAD_IDENTITY_PROVIDER_ID"
                | "CLAUDE_CODE_USE_BEDROCK"
                | "CLAUDE_CODE_USE_VERTEX"
                | "BASH_ENV"
                | "ENV"
                | "ZDOTDIR"
                | "PYTHONSTARTUP"
                | "RUBYOPT"
                | "PERL5OPT"
                | "GIT_CONFIG_PARAMETERS"
                | "GIT_CONFIG_COUNT"
                | "RINGO_PROGRAM"
                | "RINGO_LOCAL_ALLOW_REMOTE"
        )
}

/// The variables a command of Ringo's tool gets under Codex, which gives an MCP server only a dozen of its own unless
/// they are named: without them a command had no SSH agent, no toolchain settings and no RINGO_CHILD. Outside full
/// access, not those that look like secrets, by their name or because they hold an address with a password in it.
fn command_env(vars: impl Iterator<Item = (String, String)>, full: bool) -> Vec<String> {
    let mut out: Vec<String> = vars
        .filter(|(name, value)| !withheld(name) && (full || !ringo_safety::secrets::looks_secret(name, value)))
        .map(|(name, _)| name)
        .collect();
    out.push("RINGO_CHILD".into());
    out.sort();
    out.dedup();
    out
}

/// Stops a job's whole process group: on Unix, TERM then KILL after a grace period. A Ringo pipeline gets INT first:
/// its model calls run in sessions of their own, out of the group's reach, and Python's interrupt handling ends them.
/// Windows force-stops the tree in one pass; a graceful pass can lose descendants when their parent exits.
fn stop_group(pid: u32, grace: Duration, pipeline: bool) {
    #[cfg(unix)]
    {
        let signal = move |sig| unsafe { libc::killpg(pid as libc::pid_t, sig) }; // SAFETY: only sends a signal
        if pipeline {
            signal(libc::SIGINT);
        } else {
            signal(libc::SIGTERM);
        }
        thread::spawn(move || {
            thread::sleep(grace);
            if pipeline {
                signal(libc::SIGTERM);
                thread::sleep(grace);
            }
            signal(libc::SIGKILL);
        });
    }
    #[cfg(not(unix))]
    {
        let _ = (grace, pipeline);
        // Without job objects, taskkill can only find the tree while its parent still exists. Do not first ask
        // the parent to exit or wait out a grace period: either can orphan descendants before the forced pass.
        // Run the single forced pass off the UI thread, so a slow taskkill cannot block the shell.
        thread::spawn(move || {
            let mut kill = Command::new("taskkill");
            kill.args(["/T", "/F", "/PID", &pid.to_string()]);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                kill.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: the helper must not flash a console
            }
            let _ = kill.stdout(Stdio::null()).stderr(Stdio::null()).status();
        });
    }
}

impl Session {
    pub fn new(cwd: &Path) -> Result<Session, String> {
        Session::with_state(cwd, &state_root())
    }

    /// A session whose private state lives under `root` (a relative root is taken from the current folder).
    pub fn with_state(cwd: &Path, root: &Path) -> Result<Session, String> {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_default();
        Session::with_state_home(cwd, root, &home)
    }

    /// `with_state` with the owner's home folder given. A repository whose root is the home folder or above it
    /// holds the home folder (a dotfiles repository), not a project: there, as outside git, the session works in the
    /// current folder, as claude and codex do, and only `@agent!` and `/review` (which need a project) are refused.
    pub fn with_state_home(cwd: &Path, root: &Path, home: &Path) -> Result<Session, String> {
        let home = resolved(home);
        // One git call: the project's top, its index file and its HEAD file (paths relative to `cwd`)
        let found = git(
            cwd,
            &[
                "rev-parse",
                "--show-toplevel",
                "--git-path",
                "index",
                "--git-path",
                "HEAD",
            ],
        )
        .unwrap_or_default();
        let mut found = found.lines();
        let (top, index, head) = (found.next().map(|t| resolved(Path::new(t))), found.next(), found.next());
        let project = top.filter(|t| home.as_os_str().is_empty() || !home.starts_with(t));
        let repo = project.clone().unwrap_or_else(|| resolved(cwd));
        let index = project.as_ref().and(index).map(|i| cwd.join(i));
        // `ref: refs/heads/NAME` on a branch; a commit id when detached, shown as HEAD as git does
        let branch = project
            .as_ref()
            .and(head)
            .map(|h| match fs::read_to_string(cwd.join(h)) {
                Ok(text) => text
                    .trim()
                    .strip_prefix("ref: refs/heads/")
                    .unwrap_or("HEAD")
                    .to_string(),
                Err(_) => "HEAD".into(),
            });
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if root.is_symlink() {
            return Err(format!("the state folder {} cannot be a symlink", root.display()));
        }
        let parent = resolved(&root.join("shell")); // a symlinked shell folder resolves too
        if project.as_ref().is_some_and(|p| parent.starts_with(p)) {
            return Err(format!(
                "the state folder {} is inside the repository",
                parent.display()
            ));
        }
        private_dir(&parent)?;
        // An enclosing repository (a dotfiles repository holding the home folder) must never pick up the private
        // state, even with `git add -A`.
        let ignore = resolved(root).join(".gitignore");
        if !ignore.exists() {
            state_file::replace(&ignore, b"# Ringo's private state: never commit it\n*\n")
                .map_err(|e| format!("{}: {e}", ignore.display()))?;
        }
        // create_dir claims a name atomically, so two sessions never share a folder
        let dir = (0..1000)
            .map(|n| parent.join(format!("{stamp}-{}-{n}", std::process::id())))
            .find(|d| fs::create_dir(d).is_ok())
            .ok_or(format!("cannot create a session folder in {}", parent.display()))?;
        private_dir(&dir)?;
        let (tx, rx) = wake::events();
        let programs = Agent::all()
            .into_iter()
            .map(|a| (a, PathBuf::from(&a.spec().program)))
            .collect();
        let always_ask = ask_rules(root);
        let snapshot_store: Arc<dyn snapshot::SnapshotStore> =
            snapshot::open_snapshot_store(root, &repo, &home, index).into();
        let no_undo = snapshot_store.disabled_reason().map(str::to_string);
        let at_home = !home.as_os_str().is_empty() && home.starts_with(&repo);
        let (context_mode, context_note) = context_policy::Mode::parse(std::env::var("RINGO_CONTEXT").ok().as_deref());
        let (prompt_ceiling, prompt_ceiling_error) =
            match prompt_ceiling_from(std::env::var("RINGO_PROMPT_MAX_BYTES").ok().as_deref()) {
                Ok(ceiling) => (ceiling, None),
                Err(why) => (None, Some(why)),
            };
        let codex_home = std::env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".codex"));
        let configured_mcps = base_prompt::discover_configured_mcps(&home, &codex_home);
        let verify_gate = verify_gate::VerificationGate::load(&repo);
        let [native_tools, native_choice, native_strict, native_cli] =
            native_tools(&std::env::var("RINGO_NATIVE_TOOLS").unwrap_or_default());
        let mut session = Session {
            repo,
            git: project.is_some(),
            branch,
            snapshot_store,
            no_undo,
            part_undone: Vec::new(),
            at_home,
            codex_home,
            home: home.clone(),
            transfers: VecDeque::new(),
            peers: Vec::new(),
            asker: std::env::current_exe().unwrap_or_default(),
            dir,
            jobs: Vec::new(),
            selected_task: None,
            selected_task_error: None,
            max_jobs: 3,
            backend: "codex-chatgpt".into(),
            models: HashMap::new(),
            thread_models: HashMap::new(),
            ringo_home: ringo_home(),
            pipeline: None,
            programs,
            hold: None,
            threads: HashMap::new(),
            trace: trace::TraceLog::new(),
            told: HashMap::new(),
            before: HashMap::new(),
            source: None,
            about: String::new(),
            name: String::new(),
            reached_before: HashSet::new(),
            context: HashMap::new(),
            observed_cache_ttl: load_global_cache_ttl(&resolved(root)),
            ttl_estimates: ttl_estimator::at_startup(
                ttl_estimator::CacheTtlMode::from_env(),
                &resolved(root),
                limits::unix_now(),
            ),
            sticky_tools: HashMap::new(),
            last_turn_wall: HashMap::new(),
            windows: HashMap::new(),
            heard: HashMap::new(),
            handoff_at: HANDOFF_AT,
            handoff_pinned: false,
            context_mode,
            compaction_window: None,
            context_price: None,
            edit_tx_guard: env_flag("RINGO_EDIT_TX_GUARD"),
            select_record: env_flag("RINGO_SELECT_RECORD"),
            record_outputs: env_flag("RINGO_RECORD_OUTPUTS"),
            show_output: false,
            compactions: 0,
            context_saved: 0,
            verify_gate,
            context_note,
            context_from_policy: false,
            bases: HashMap::new(),
            turn_policy: Default::default(),
            separate: false,
            #[cfg(feature = "turnrun")]
            trial_broker: None,
            returned: Vec::new(),
            start: 1,
            usage_so_far: HashMap::new(),
            cost_so_far: HashMap::new(),
            reasoning_so_far: HashMap::new(),
            usage_synced: HashSet::new(),
            mode: Mode::Ask,
            tier: Tier::Standard,
            effort: None,
            ultracode: None,
            web_access: true,
            paused_connectors: Vec::new(),
            workspace: None,
            dev_mode: false,
            diagnostics: VecDeque::new(),
            diagnostics_dropped: 0,
            pending_dev_diagnostics: VecDeque::new(),
            started_at: Instant::now(),
            usage_ledger: std::sync::Arc::new(usage_ledger::JsonlUsageLedger::new(resolved(root).join("usage.jsonl"))),
            root: resolved(root),
            claude_limits: None,
            codex_limits: None,
            awake_note: None,
            always_ask,
            free_rules: free_rules(root),
            named: BTreeSet::new(),
            allowed: BTreeSet::new(),
            allowed_free: BTreeSet::new(),
            routed: VecDeque::new(),
            owner_words: None,
            retry_names: None,
            tx,
            rx,
            awake: (!cfg!(test) && !awake::disabled(std::env::var("RINGO_KEEP_AWAKE").ok().as_deref()))
                .then(|| awake::KeepAwake::new(awake::System::new(is_wsl()))),
            warm: warm::WarmPool::new(),
            warm_notes: HashMap::new(),
            compacted_threads: HashSet::new(),
            prompt_ceiling,
            prompt_ceiling_error,
            last_assembly: HashMap::new(),
            last_base_parts: HashMap::new(),
            configured_mcps,
            observe_decisions: true,
            task_validators: HashMap::new(),
            gateway_orchestrator: gateway::orchestrator::enabled(),
            tools_mcp: env_flag("RINGO_TOOLS_MCP"),
            native_tools,
            native_choice,
            held_ask: None,
            native_strict,
            firm_access: false,
            folder_edits_go: false,
            native_cli,
            scheduled_closed: false,
            scheduled_path: None,
            background: Vec::new(),
            background_at: None,
            background_news: Vec::new(),
            restored_warnings: Vec::new(),
            restored_copies: Vec::new(),
            post_tool_fold: None,
            extractor: None,
            next_planning: false,
            pending_fork: HashMap::new(),
            fork_notice: HashSet::new(),
            unknown_usage_fork: HashSet::new(),
            kept_talk: None,
        };
        match compaction_hooks::fold_bytes(std::env::var("RINGO_POST_TOOL_FOLD_BYTES").ok().as_deref()) {
            Ok(limit) => session.post_tool_fold = limit,
            Err(why) => {
                session.record_diagnostic("compaction-hook", format!("RINGO_POST_TOOL_FOLD_BYTES: {why}"));
            }
        }
        match slm_delta::Extractor::from_env(&session.dir) {
            Ok(extractor) => session.extractor = extractor,
            Err(why) => {
                session.record_diagnostic("slm-delta", why);
            }
        }
        Ok(session)
    }

    pub fn running(&self) -> usize {
        self.jobs.iter().filter(|j| j.running()).count()
    }

    pub fn tokens(&self) -> u64 {
        self.jobs.iter().map(Job::tokens_so_far).sum()
    }

    /// Records an internal or background failure so `/dev log` (and live `/dev` mode) can surface exactly what failed.
    pub fn record_diagnostic(&mut self, source: impl Into<String>, detail: impl Into<String>) -> Diagnostic {
        let entry = Diagnostic {
            at_secs: self.started_at.elapsed().as_secs(),
            source: source.into(),
            detail: detail.into(),
        };
        if self.diagnostics.len() >= MAX_DIAGNOSTICS {
            self.diagnostics.pop_front();
            self.diagnostics_dropped += 1;
        }
        self.diagnostics.push_back(entry.clone());
        if self.dev_mode {
            self.pending_dev_diagnostics.push_back(entry.clone());
        }
        entry
    }

    /// Drains diagnostics queued for live printing while `/dev` mode is on.
    pub fn drain_dev_diagnostics(&mut self) -> Vec<Diagnostic> {
        self.pending_dev_diagnostics.drain(..).collect()
    }

    /// Clears recorded session diagnostics, returning how many entries were removed.
    pub fn clear_diagnostics(&mut self) -> usize {
        let count = self.diagnostics.len();
        self.diagnostics.clear();
        self.pending_dev_diagnostics.clear();
        self.diagnostics_dropped = 0;
        count
    }

    /// Formats the `/dev` diagnostics log for display in the shell.
    pub fn format_diagnostics(&self) -> String {
        let mode = if self.dev_mode { "on" } else { "off" };
        let mut lines = vec![format!(
            "  dev diagnostics (live mode: {mode}, recorded: {}{})",
            self.diagnostics.len(),
            if self.diagnostics_dropped > 0 {
                format!(", {} older evicted", self.diagnostics_dropped)
            } else {
                String::new()
            }
        )];
        let unreadable = self.unreadable_usage_rows();
        if unreadable > 0 {
            lines.push(format!(
                "  usage.jsonl: {unreadable} unreadable row{} skipped",
                if unreadable == 1 { "" } else { "s" }
            ));
        }
        if self.diagnostics.is_empty() {
            lines.push("  no internal or background failures recorded in this session".into());
        } else {
            for d in &self.diagnostics {
                lines.push(format!(
                    "  [{:02}:{:02}] {}: {}",
                    d.at_secs / 60,
                    d.at_secs % 60,
                    d.source,
                    d.detail
                ));
            }
        }
        lines.join("\n")
    }

    pub fn job(&self, id: usize) -> Result<&Job, String> {
        self.jobs.get(id.wrapping_sub(1)).ok_or(format!("no job #{id}"))
    }

    /// The persistent task store for this exact repository. It is opened only for explicit task operations (or when a
    /// resumed conversation names a task), so damaged task state never prevents ordinary chat.
    pub fn task_store(&self) -> Result<task::TaskStore, String> {
        task::TaskStore::new(&self.root, self.repo.clone(), self.git).map_err(|e| e.to_string())
    }

    pub fn select_task(&mut self, id: &str) -> Result<task::Task, String> {
        let task = self.task_store()?.load(id).map_err(|e| e.to_string())?;
        self.selected_task = Some(task.id.clone());
        self.selected_task_error = None;
        Ok(task)
    }

    pub fn selected_task(&self) -> Result<Option<task::Task>, String> {
        self.selected_task
            .as_deref()
            .map(|id| self.select_task_read(id))
            .transpose()
    }

    fn select_task_read(&self, id: &str) -> Result<task::Task, String> {
        self.task_store()?.load(id).map_err(|e| e.to_string())
    }

    /// The program an agent runs: as set (tests point it at a fake), else its entry's (an agent added after the
    /// session opened).
    pub fn program(&self, agent: Agent) -> PathBuf {
        self.programs
            .get(&agent)
            .cloned()
            .unwrap_or_else(|| PathBuf::from(&agent.spec().program))
    }

    /// How context is managed between turns, as `/compaction` names it. Legacy static mode has no native window.
    pub fn compaction(&self) -> Option<context_policy::Compaction> {
        use context_policy::{Compaction, Mode};
        match self.context_mode {
            Mode::Adaptive => Some(Compaction::Adaptive),
            Mode::Off => Some(Compaction::Off),
            Mode::Static => self.compaction_window.map(Compaction::Window),
        }
    }

    /// The compaction rule in a few words, for `/compaction` and `/context`.
    pub fn compaction_line(&self) -> String {
        use context_policy::Mode;
        match (self.context_mode, self.compaction_window) {
            (Mode::Adaptive, _) => "adaptive: Ringo's cost model decides when a conversation starts fresh".into(),
            (Mode::Static, Some(w)) => format!(
                "{} window: a conversation past {} tokens starts fresh from Ringo's record, and the agents compact within it",
                context_policy::fmt_window(w),
                context_policy::fmt_window(self.handoff_at)
            ),
            // RINGO_CONTEXT=static, or an evaluation's policy: the size test alone, the agents' own compaction held back
            (Mode::Static, None) if self.handoff_pinned => format!(
                "static: a conversation past {} starts fresh from Ringo's record",
                fmt_k(self.handoff_at)
            ),
            (Mode::Static, None) => format!(
                "static: handoff at 80% of the reported model window ({} until reported)",
                fmt_k(self.handoff_at)
            ),
            (Mode::Off, _) => "off: each agent compacts its conversation on its own".into(),
        }
    }

    /// `/compaction`: the rule the turns started from now on use (a running turn keeps its own).
    pub fn set_compaction(&mut self, compaction: context_policy::Compaction) {
        use context_policy::{Compaction, Mode};
        (self.context_mode, self.compaction_window, self.handoff_at) = match compaction {
            Compaction::Adaptive => (Mode::Adaptive, None, HANDOFF_AT),
            Compaction::Off => (Mode::Off, None, HANDOFF_AT),
            Compaction::Window(w) => (Mode::Static, Some(w), Compaction::handoff_at(w)),
        };
        // the owner's choice replaces a bad RINGO_CONTEXT, whose note would now be wrong
        self.context_note = None;
    }

    /// Select an experimental policy explicitly. Normal sessions retain the exact default behavior.
    pub fn set_turn_policy(&mut self, policy: turn_policy::TurnPolicy) {
        self.handoff_at = policy.handoff_at.unwrap_or(HANDOFF_AT);
        self.handoff_pinned = policy.handoff_at.is_some();
        if let Some(mode) = policy.context {
            // a policy names its context mode so a matched evaluation records and pins it (RINGO_CONTEXT does not)
            self.context_mode = mode;
            self.context_from_policy = true;
            self.compaction_window = None; // the arm's mode alone: no window is told to the agents
        }
        self.turn_policy = policy;
    }

    /// Only the dedicated scenario binary uses this; normal shell startup never sets it.
    #[cfg(feature = "turnrun")]
    pub fn set_trial_broker(&mut self, socket: PathBuf) {
        self.trial_broker = Some(socket);
    }

    /// Returns a [`runner::Runner`] bound to the active workspace target (local, container, or SSH).
    pub fn runner(&self) -> runner::Runner {
        runner::Runner::from_workspace(&self.repo, self.workspace.as_ref())
    }

    /// True when agents execute on Docker, Podman or SSH. Cloud only adds prompt context.
    pub fn is_remote(&self) -> bool {
        self.workspace.as_ref().is_some_and(|w| {
            !matches!(
                w.kind,
                workspace::TargetKind::Local { .. } | workspace::TargetKind::Cloud { .. }
            )
        })
    }

    /// Name of the active non-local target (e.g. `staging`), or `None` when running locally.
    pub fn active_target_name(&self) -> Option<String> {
        self.workspace
            .as_ref()
            .filter(|w| {
                !matches!(
                    w.kind,
                    workspace::TargetKind::Local { .. } | workspace::TargetKind::Cloud { .. }
                )
            })
            .map(|w| w.name.clone())
    }

    /// Compact display label for the active non-local target (e.g. `ssh:staging`, `docker:dev`), or `None` locally.
    pub fn active_target_label(&self) -> Option<String> {
        self.is_remote().then(|| self.runner().target().label())
    }

    /// Handles `/env` commands, switching targets cleanly: clears per-target agent thread IDs, drops the warm pool,
    /// rebinds the snapshot store (`RemoteGitSnapshotStore` on remote git repos, disabled on remote non-git folders),
    /// and emits a one-time ownership notice when attaching to a container without an explicit user.
    pub fn switch_workspace(&mut self, args: &str) -> Result<String, String> {
        let prev = self.workspace.clone();
        let state = self.state().to_path_buf();
        let repo = self.repo.clone();
        // Removing the active target also changes the saved registry. Refuse before writing it.
        let mut words = args.split_whitespace();
        if matches!(
            words.next().unwrap_or_default().to_ascii_lowercase().as_str(),
            "remove" | "rm" | "delete"
        ) && let Some(active) = &prev
            && words.next() == Some(active.name.as_str())
            && self.running() != 0
        {
            return Err("wait for running jobs to finish before removing the active workspace".into());
        }
        let mut next = prev.clone();
        let mut out = workspace::handle_command(args, &state, &repo, &mut next)?;
        if next != prev && self.running() != 0 {
            return Err("wait for running jobs to finish before switching workspaces".into());
        }
        self.workspace = next;
        if self.workspace != prev {
            self.threads.clear();
            self.thread_models.clear();
            self.warm.shutdown_all();
            if self.is_remote() {
                let (store, is_git) = snapshot::open_remote_snapshot_store(self.runner(), &self.repo);
                self.snapshot_store = store.into();
                self.git = is_git;
                if let Some(ws) = &self.workspace
                    && let Some(notice) = workspace::container_ownership_notice(ws)
                {
                    out.push('\n');
                    out.push_str(&format!("  {notice}"));
                }
            } else {
                let git_index = git(&self.repo, &["rev-parse", "--show-toplevel", "--git-path", "index"])
                    .ok()
                    .and_then(|info| {
                        let (top, index) = info.split_once('\n')?;
                        (self.home.as_os_str().is_empty() || !self.home.starts_with(resolved(Path::new(top))))
                            .then(|| index.to_string())
                    })
                    .map(|p| {
                        let path = PathBuf::from(p);
                        if path.is_absolute() { path } else { self.repo.join(path) }
                    });
                self.git = git_index.is_some();
                self.snapshot_store =
                    snapshot::open_snapshot_store(&self.root, &self.repo, &self.home, git_index).into();
            }
            self.no_undo = self.snapshot_store.disabled_reason().map(str::to_owned);
        }
        Ok(out)
    }

    /// Checks whether a remote turn whose SSH connection dropped (`Status::Lost`) is still running on the remote host.
    pub fn check_lost_turn(&self, id: usize) -> Result<String, String> {
        let job = self.job(id)?;
        if !matches!(job.status, Status::Lost(_)) {
            return Err(format!("#{id} is not a lost remote turn"));
        }
        let pgid = *job.remote_pgid.lock().unwrap_or_else(|e| e.into_inner());
        let Some(pgid) = pgid else {
            return Ok(format!(
                "#{id} has no recorded remote process ID (the connection dropped before startup completed)"
            ));
        };
        let runner = runner::Runner::new(job.execution_target.clone().ok_or("missing remote target")?);
        let alive = runner.is_remote_pgid_alive(pgid)?;
        if alive {
            Ok(format!(
                "#{id} (remote pgid {pgid}) is still running on {}; use `/kill {id}` to stop it",
                job.remote_target.as_deref().unwrap_or("remote target")
            ))
        } else {
            Ok(format!(
                "#{id} (remote pgid {pgid}) has already exited on {}",
                job.remote_target.as_deref().unwrap_or("remote target")
            ))
        }
    }

    pub fn installed(&self, agent: Agent) -> bool {
        let spec = agent.spec();
        if spec.custom && spec.adapter == Adapter::Local && !self.is_remote() {
            return installed(&self.asker); // Ringo's own worker talks to its server: there is no program of its own
        }
        let prog = self.program(agent);
        if self.is_remote() {
            self.runner().command_exists(&prog.to_string_lossy())
        } else {
            installed(&prog)
        }
    }

    /// The agent turn running in the owner's folder, if one is: one at a time, since it may edit the folder and
    /// continues its agent's conversation.
    pub fn busy(&self) -> Option<usize> {
        self.jobs
            .iter()
            .rev()
            .find(|j| j.running() && matches!(j.kind, Kind::Agent { write: false, .. }))
            .map(|j| j.id)
    }

    /// Sends the owner's `text` into job `id`, a turn of Claude's or Codex's still running, as Claude Code and Codex
    /// take a message typed while they work: it reads it at its next step. False when the turn cannot take it (agy,
    /// a /compact, a Codex turn not yet started, or one whose input has closed); the line then waits for the next turn.
    /// Whether job `id` can take a line as it works (`steer`), whatever the line says: a Claude or Codex turn at work
    /// that is not a `/compact` and has not closed its input.
    pub fn steerable(&self, id: usize) -> bool {
        let Some(job) = self.jobs.get(id.wrapping_sub(1)) else {
            return false;
        };
        let Kind::Agent { agent, .. } = job.kind else {
            return false;
        };
        let open = match agent.spec().adapter {
            Adapter::Claude => true,
            Adapter::Codex => job.codex_turn.is_some(),
            _ => false,
        };
        open && job.running()
            && job.title_full.trim() != "/compact"
            && job.input.is_some()
            && !job.gate.lock().unwrap_or_else(|e| e.into_inner()).closed
    }

    /// Whether `text` names an active (unpaused) built-in connector or configured MCP server.
    pub fn wants_connectors(&self, text: &str) -> bool {
        text.trim() != "/compact"
            && base_prompt::names_connector_smart(text, &self.paused_connectors, &self.configured_mcps)
    }

    pub fn steer(&mut self, id: usize, text: &str) -> bool {
        if !self.steerable(id) || billing::typed_key(text) {
            return false;
        }
        let needs_connectors = self.wants_connectors(text);
        let job = &mut self.jobs[id - 1];
        let Kind::Agent { agent, .. } = job.kind else {
            return false;
        };
        // a line that names a connector, or a server of `/mcp`, needs a turn started with them
        let has = |(name, _): &(String, _)| job.servers.contains(name);
        if needs_connectors && !job.connectors
            || !mcp_list::for_turn(&self.root, &self.repo, &self.paused_connectors, agent, text)
                .iter()
                .all(has)
        {
            return false;
        }
        let Ok(content) = images::content(agent.spec().adapter, text, text) else {
            return false;
        };
        let line = match agent.spec().adapter {
            Adapter::Claude => serde_json::json!({"type": "user", "message": {"role": "user", "content": content}}),
            Adapter::Codex => match &job.codex_turn {
                Some((thread, turn)) => serde_json::json!({"id": parse::STEER_ID + job.steered.len() as u64,
                    "method": "turn/steer", "params": {"threadId": thread, "expectedTurnId": turn,
                                                       "input": content}}),
                None => return false,
            },
            _ => return false,
        };
        let Some(input) = &job.input else { return false };
        let mut gate = job.gate.lock().unwrap_or_else(|e| e.into_inner());
        if gate.closed || input.send(Some(format!("{line}\n"))).is_err() {
            return false;
        }
        gate.sent += 1;
        drop(gate);
        job.steered.push(text.to_string());
        // the owner's words, for Ringo's record of the conversation
        job.title_full = format!("{}\n\nthen, while it worked: {text}", job.title_full.trim_end());
        true
    }

    /// Whether job `id` was stopped (Esc, /kill).
    pub fn stopped(&self, id: usize) -> bool {
        self.jobs
            .get(id.wrapping_sub(1))
            .is_some_and(|j| j.cancel.load(Ordering::SeqCst))
    }

    /// Each agent's conversation, by name: what /restart hands the next shell so the conversations go on.
    pub fn threads(&self) -> Vec<(String, String)> {
        self.threads
            .iter()
            .map(|(a, id)| (a.name().to_string(), id.clone()))
            .collect()
    }

    /// What /restart hands the next shell for each agent: Ringo's record of the turns its next turn would have been
    /// told here (the other agents' since its own last one; all of them for one with no conversation yet), so
    /// restarting drops nothing from the shared conversation and adds nothing to it.
    pub fn carry(&self) -> Vec<(String, String)> {
        Agent::all()
            .into_iter()
            .filter_map(|agent| {
                let lane = self.lane(agent, self.jobs.len() + 1);
                let turns = match self.threads.contains_key(&agent) {
                    true => self.unheard(agent, &lane),
                    false => lane,
                };
                let record = self.record(&turns).0;
                // Bounded together: each restart added a record to what the one before carried, without limit, for an
                // agent that never took a turn in between. The newest stay, as in a fresh start's record.
                // ceiling: the turns cut here are in no file the next shell is pointed to.
                let told = self.told.get(&agent).map_or(String::new(), |before| {
                    let room = RECORD_BYTES.saturating_sub(record.len() + 1);
                    let older = newest(before.trim_end(), room);
                    if older.is_empty() { older } else { format!("{older}\n") }
                });
                (!turns.is_empty() || !told.is_empty()).then(|| (agent.name().to_string(), told + &record))
            })
            .collect()
    }

    /// What else /restart hands the next shell, so each agent's next turn there starts fresh or goes on as it would
    /// have here: how full its conversation is, and Ringo's record of the turns it holds. Without them, a conversation
    /// past `handoff_at` went on after every restart (two turns re-read 98k and 155k at every call). The record uncut
    /// is written to this shell's folder, and the record handed on ends with where.
    pub fn carry_record(&self) -> Vec<(String, u64, String)> {
        Agent::all()
            .into_iter()
            .filter_map(|agent| {
                let fills = self.context.get(&agent).copied().unwrap_or(0);
                // lean: the next shell gives the turns before the restart only the room its own record leaves, and the
                // owner's earlier words are worth more there than later paragraphs (the uncut file is linked below)
                let lane = self.lane(agent, self.jobs.len() + 1);
                // no turn since the restart: what it carried goes on as it is, still pointing at its own uncut file
                // (a second copy would link to a record that is no more complete)
                if lane.is_empty()
                    && let Some(carried) = self.carried(agent)
                {
                    return (fills > 0 || !carried.trim().is_empty())
                        .then(|| (agent.name().to_string(), fills, carried.clone()));
                }
                let (record, whole) = self.fresh_record(agent, &lane, 0);
                let file = self.dir.join(format!("record-{}.md", agent.name()));
                let record = match record.is_empty()
                    || state_file::replace(&file, ringo_safety::secrets::without_secrets(&whole).as_bytes()).is_err()
                {
                    true => record,
                    false => {
                        let pointer = format!("\n(these turns uncut: {})", file.display());
                        format!(
                            "{}{pointer}",
                            conversation_record::carried_excerpt(&record, RECORD_BYTES.saturating_sub(pointer.len()))
                        )
                    }
                };
                (fills > 0 || !record.is_empty()).then(|| (agent.name().to_string(), fills, record))
            })
            .collect()
    }

    /// Goes on with what the shell before a /restart handed on: each agent's conversation, what it had yet to be told,
    /// and how full that conversation is with Ringo's record of it (agents no longer set up are left out).
    pub fn resume(
        &mut self,
        threads: &[(String, String)],
        told: &[(String, String)],
        records: &[(String, u64, String)],
    ) {
        // Restored conversations carry no observation of this process: a watermark handed on from a kept file is
        // untrusted until a provider note reaches here (see `usage_synced`).
        self.usage_synced.clear();
        for (name, id) in threads {
            if let Some(agent) = Agent::from_name(name) {
                self.threads.insert(agent, id.clone());
            }
        }
        for (name, record) in told {
            if let Some(agent) = Agent::from_name(name).filter(|_| !record.trim().is_empty()) {
                self.told.insert(agent, record.clone());
            }
        }
        for (name, fills, record) in records {
            let Some(agent) = Agent::from_name(name) else { continue };
            if *fills > 0 {
                self.context.insert(agent, *fills);
            }
            // an earlier version carried the anchor in the record: it is the record's alone to put on top
            let mut kept = record.as_str();
            while let Some(rest) = kept.strip_prefix(GROUND_TRUTH_HEAD) {
                kept = rest.split_once("\n\n").map_or("", |(_, rest)| rest);
            }
            if !kept.trim().is_empty() {
                self.before.insert(agent, kept.to_string());
            }
        }
    }

    /// Goes on from a kept conversation's file (`keep`, or what /restart handed on): each agent's conversation, what
    /// it had yet to hear and Ringo's record of it. The file's contents, for the text it names; None if unreadable.
    pub fn go_on(&mut self, path: &Path) -> Option<serde_json::Value> {
        let mut kept: serde_json::Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
        fn take_list(kept: &mut serde_json::Value, key: &str) -> Vec<(String, String)> {
            kept.get_mut(key)
                .map(serde_json::Value::take)
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default()
        }
        // a shell before records were handed on has none: its conversations go on as they did
        let records: Vec<(String, u64, String)> = kept
            .get_mut("records")
            .map(serde_json::Value::take)
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let threads = take_list(&mut kept, "threads");
        let told = take_list(&mut kept, "told");
        self.resume(&threads, &told, &records);
        // The running total each conversation had reported, so its next turn here counts only what it adds: without
        // it a resumed Codex or agy turn was counted with all of its conversation's usage again. A shell before these
        // were kept has none, and its first resumed turn is counted as before.
        let totals: Vec<(String, String, [u64; 4])> = kept
            .get_mut("usage")
            .map(serde_json::Value::take)
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        for (name, thread, [input, cache_write, cache_read, output]) in totals {
            if let Some(agent) = Agent::from_name(&name).filter(|a| self.threads.get(a) == Some(&thread)) {
                self.usage_so_far.insert(
                    (agent, thread),
                    Tokens {
                        input,
                        cache_write,
                        cache_read,
                        output,
                    },
                );
            }
        }
        let costs: Vec<(String, String, f64)> = kept
            .get_mut("cost")
            .map(serde_json::Value::take)
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        for (name, thread, cost) in costs {
            if let Some(agent) = Agent::from_name(&name) {
                self.cost_so_far.insert((agent, thread), cost);
            }
        }
        // Same watermark for Codex reasoning tokens, so a resumed thread's next turn counts only what it adds.
        // On older saves the first resumed report establishes a baseline without charging past work.
        let reasoning: Vec<(String, String, u64)> = kept
            .get_mut("reasoning")
            .map(serde_json::Value::take)
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        for (name, thread, n) in reasoning {
            if let Some(agent) = Agent::from_name(&name).filter(|a| self.threads.get(a) == Some(&thread)) {
                self.reasoning_so_far.insert((agent, thread), n);
            }
        }
        // What earlier resumed turns told of each agent's cache lifetime; one that is too old is not used.
        let observed_ttls: Vec<(String, context_policy::LearnedTtl)> = kept
            .get_mut("observed_cache_ttl")
            .map(serde_json::Value::take)
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let now = limits::unix_now();
        for (name, learned) in observed_ttls {
            if let Some(agent) = Agent::from_name(&name) {
                let Some(default_s) = agent.spec().adapter.protocol().cache_ttl_s() else {
                    continue;
                };
                if !learned.holds(default_s, now) {
                    continue;
                }
                let fresher = self
                    .observed_cache_ttl
                    .get(&agent)
                    .is_none_or(|existing| learned.at > existing.at);
                if fresher {
                    self.observed_cache_ttl.insert(agent, learned);
                }
            }
        }
        // Wall-clock end time of each agent's last completed turn, so idle/cold-cache compaction survives
        // `/restart` and `ringo --resume` instead of resetting `idle_s` to None.
        let last_turn_wall: Vec<(String, u64)> = kept
            .get_mut("last_turn_wall")
            .map(serde_json::Value::take)
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        for (name, secs) in last_turn_wall {
            if let Some(agent) = Agent::from_name(&name).filter(|a| self.threads.contains_key(a))
                && let Some(ended) = std::time::UNIX_EPOCH.checked_add(Duration::from_secs(secs))
            {
                self.last_turn_wall.insert(agent, ended);
            }
        }
        // A conversation the provider compacted before the shell ended still owes the complete owner task state: the
        // pending refresh goes on with it (same thread, same usage), and every acknowledgement cursor of that agent on
        // it is removed again, so a cursor that survived (a failed removal, or one written back) is never resumed at
        // an unchanged task revision. A shell before this was kept has none.
        for (name, thread) in take_list(&mut kept, "refresh") {
            let Some(agent) = Agent::from_name(&name).filter(|a| self.threads.get(a) == Some(&thread)) else {
                continue;
            };
            match self.task_store() {
                Ok(store) => {
                    if let Err(e) = task_assignment::AssignmentStore::new(&self.root, store.repository())
                        .and_then(|assignments| assignments.invalidate_thread(agent.name(), &thread))
                    {
                        self.record_diagnostic(
                            "task-assignment",
                            format!("could not invalidate thread {thread} for {}: {e}", agent.name()),
                        );
                    }
                }
                Err(e) => {
                    self.record_diagnostic(
                        "task-assignment",
                        format!("could not open task store while invalidating thread {thread}: {e}"),
                    );
                }
            }
            self.compacted_threads.insert((agent, thread));
        }
        // Legacy sessions without a saved trace start at epoch 1. Default starts at 0.
        let mut prior = kept
            .get_mut("trace")
            .map(serde_json::Value::take)
            .and_then(|v| serde_json::from_value::<trace::TraceLog>(v).ok())
            .unwrap_or_else(|| trace::TraceLog {
                epoch: 1,
                ..Default::default()
            });
        if let Some(dir) = path.parent() {
            prior.replay(dir);
        }
        self.trace = prior.next_epoch();
        self.source = Some(path.to_path_buf());
        self.about = kept["about"].as_str().unwrap_or_default().to_string();
        self.name = kept["name"].as_str().unwrap_or_default().to_string();
        self.separate = kept["separate"].as_bool().unwrap_or(false);
        self.effort = kept["effort"].as_str().and_then(canonical_effort);
        self.reached_before = list_names(&kept["reached"]).filter_map(Agent::from_name).collect();
        self.windows.clear();
        let windows: Vec<(String, u64)> = kept
            .get_mut("windows")
            .map(serde_json::Value::take)
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        for (name, window) in windows {
            if window > 0
                && let Some(agent) = Agent::from_name(&name)
            {
                self.windows.insert(agent, window);
            }
        }
        self.restore_fork_turns(kept.get_mut("fork_turns").map(serde_json::Value::take));
        self.pending_fork = take_list(&mut kept, "pending_fork")
            .into_iter()
            .filter_map(|(name, sid)| Some((Agent::from_name(&name)?, sid)))
            .collect();
        self.fork_notice = list_names(&kept["fork_notice"]).filter_map(Agent::from_name).collect();
        self.unknown_usage_fork = take_list(&mut kept, "unknown_usage_fork")
            .into_iter()
            .filter_map(|(name, tid)| Some((Agent::from_name(&name)?, tid)))
            .collect();
        self.kept_talk = kept
            .get_mut("talk")
            .map(serde_json::Value::take)
            .filter(|v| !v.is_null())
            .and_then(|v| serde_json::from_value::<KeptTalk>(v).ok());
        // a plan of no task's is in the folder of the conversation it was written in
        if let Some(from) = path.parent()
            && let Err(e) = plan::carry(
                &plan::PlanPaths::in_dir(from),
                &plan::PlanPaths::in_dir(&self.dir),
                false,
            )
        {
            self.record_diagnostic("plan", format!("the open plan could not be taken along: {e}"));
        }
        self.selected_task = None;
        self.selected_task_error = None;
        if let Some(id) = kept["task"].as_str()
            && let Err(why) = self.select_task(id)
        {
            self.selected_task_error = Some(why);
        }
        self.restore_copies(kept.get_mut("copies").map(serde_json::Value::take));
        Some(kept)
    }

    fn restore_copies(&mut self, value: Option<serde_json::Value>) {
        self.restored_warnings.clear();
        self.restored_copies.clear();
        let Some(value) = value else { return };
        let copies: Vec<KeptCopy> = match serde_json::from_value(value) {
            Ok(list) => list,
            Err(e) => {
                self.restored_warnings
                    .push(format!("could not read saved copies from resume.json: {e}"));
                return;
            }
        };
        for entry in copies {
            let Some(agent) = Agent::from_name(&entry.agent) else {
                self.restored_warnings.push(format!(
                    "left out copy #{} ({}): agent is no longer set up",
                    entry.old_id, entry.agent
                ));
                continue;
            };
            if !entry.worktree.is_dir() {
                self.restored_warnings.push(format!(
                    "left out copy #{} ({}): folder is gone ({})",
                    entry.old_id,
                    entry.agent,
                    entry.worktree.display()
                ));
                continue;
            }
            let base_ok = git(&self.repo, &["cat-file", "-e", &format!("{}^{{commit}}", entry.base)]).is_ok();
            if !base_ok {
                self.restored_warnings.push(format!(
                    "left out copy #{} ({}): base commit {} is gone",
                    entry.old_id,
                    entry.agent,
                    &entry.base[..entry.base.len().min(7)]
                ));
                continue;
            }
            let status = match entry.status {
                KeptStatus::Done => Status::Done,
                KeptStatus::Failed(msg) => Status::Failed(msg),
                KeptStatus::Cancelled => Status::Cancelled,
            };
            let title_full = entry.title_full.unwrap_or_else(|| entry.title.clone());
            let Ok(id) = self.add_job(Kind::Agent { agent, write: true }, &title_full) else {
                continue;
            };
            let dir = match entry.job_dir.filter(|d| d.is_dir()) {
                Some(existing) => {
                    let _ = fs::remove_dir(&self.jobs[id - 1].dir);
                    existing
                }
                None => self.jobs[id - 1].dir.clone(),
            };
            let mut notes = copy_patch::load_notes(&dir);
            if notes.is_empty() && !entry.notes.is_empty() {
                notes = entry.notes;
                let _ = copy_patch::save_notes(&dir, &notes);
            }
            let head_then = entry.head_then.or_else(|| {
                git(
                    &self.repo,
                    &["rev-parse", "--verify", "-q", &format!("{}^", entry.base)],
                )
                .ok()
            });
            let so_far = entry
                .so_far
                .map(|[input, cache_write, cache_read, output]| Tokens {
                    input,
                    cache_write,
                    cache_read,
                    output,
                })
                .unwrap_or_default();
            let job = &mut self.jobs[id - 1];
            job.title = entry.title;
            job.title_full = title_full;
            job.status = status;
            job.elapsed = Some(Duration::ZERO);
            job.dir = dir;
            job.worktree = Some(entry.worktree);
            job.base = Some(entry.base);
            job.head_then = head_then;
            job.applied = entry.applied;
            job.unchanged = entry.unchanged;
            job.touched = entry.touched.into_iter().collect();
            job.restored = true;
            job.was_id = Some(entry.old_id);
            job.task_thread = entry.task_thread;
            job.so_far = so_far;
            job.notes = notes;
            job.branch = entry.branch;
            job.commit_sha = entry.commit_sha;
            job.pushed_remote = entry.pushed_remote;
            job.pr = entry.pr;
            self.restored_copies.push(id);
        }
    }

    fn kept_copies(&self) -> Vec<KeptCopy> {
        self.jobs
            .iter()
            .filter(|j| {
                j.worktree.is_some()
                    && (j.running()
                        || !j.is_fully_applied()
                        || j.branch.is_some()
                        || j.pr.is_some()
                        || !j.notes.is_empty())
            })
            .filter_map(|j| {
                let Kind::Agent { agent, write: true } = j.kind else {
                    return None;
                };
                let (Some(wt), Some(base)) = (&j.worktree, &j.base) else {
                    return None;
                };
                let status = match &j.status {
                    Status::Done => KeptStatus::Done,
                    Status::Failed(msg) | Status::Lost(msg) => KeptStatus::Failed(msg.clone()),
                    Status::Cancelled | Status::Running => KeptStatus::Cancelled,
                };
                let so_far = (j.so_far.total() > 0).then_some([
                    j.so_far.input,
                    j.so_far.cache_write,
                    j.so_far.cache_read,
                    j.so_far.output,
                ]);
                Some(KeptCopy {
                    old_id: j.id,
                    worktree: wt.clone(),
                    base: base.clone(),
                    head_then: j.head_then.clone(),
                    agent: agent.name().to_string(),
                    title: j.title.clone(),
                    title_full: Some(j.title_full.clone()),
                    status,
                    unchanged: j.unchanged,
                    applied: j.applied.clone(),
                    touched: j.touched.iter().cloned().collect(),
                    task_thread: j.task_thread.clone().or_else(|| j.task_resume.clone()),
                    so_far,
                    job_dir: Some(j.dir.clone()),
                    notes: j.notes.clone(),
                    branch: j.branch.clone(),
                    commit_sha: j.commit_sha.clone(),
                    pushed_remote: j.pushed_remote.clone(),
                    pr: j.pr.clone(),
                })
            })
            .collect()
    }

    /// Finished copies that hold unapplied changes waiting for `/apply`, `/commit`, or `/drop --force`.
    pub fn waiting_copies(&self) -> Vec<(usize, &Job)> {
        self.jobs
            .iter()
            .filter(|j| !j.running() && j.has_unapplied_copy())
            .map(|j| (j.id, j))
            .collect()
    }

    /// Saves what a later shell goes on from, as /restart hands it on, with this folder and the owner's latest message
    /// for `ringo --resume` to list it by. The shell keeps it after every turn and when it ends, so a crash loses at
    /// most the turn it cut short. The conversation it went on from is this one from then on, so that one's file goes.
    /// ceiling: a turn cut short by a crash may have started a new conversation; the kept one is the last turn's
    pub fn keep(&self, conversation: Option<&Path>) -> Result<PathBuf, String> {
        let about = self
            .jobs
            .iter()
            .rev()
            .find(|j| matches!(j.kind, Kind::Agent { .. }))
            .map_or(self.about.clone(), |j| j.title.clone());
        let saved = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let reached: Vec<&str> = Agent::all()
            .into_iter()
            .filter(|&a| self.reached(a, self.jobs.len() + 1))
            .map(|a| a.name())
            .collect();
        // each conversation's running total (see `go_on`), for the conversations handed on only
        let mut usage: Vec<(&str, &str, [u64; 4])> = self
            .usage_so_far
            .iter()
            .filter(|((agent, thread), _)| self.threads.get(agent) == Some(thread))
            .map(|((agent, thread), t)| {
                (
                    agent.name(),
                    thread.as_str(),
                    [t.input, t.cache_write, t.cache_read, t.output],
                )
            })
            .collect();
        usage.sort();
        let mut reasoning: Vec<(&str, &str, u64)> = self
            .reasoning_so_far
            .iter()
            .filter(|((agent, thread), _)| self.threads.get(agent) == Some(thread))
            .map(|((agent, thread), n)| (agent.name(), thread.as_str(), *n))
            .collect();
        reasoning.sort();
        // conversations the provider compacted whose complete owner task state is still to be re-sent (see `go_on`)
        let mut refresh: Vec<(&str, &str)> = self
            .compacted_threads
            .iter()
            .filter(|(agent, thread)| self.threads.get(agent) == Some(thread))
            .map(|(agent, thread)| (agent.name(), thread.as_str()))
            .collect();
        refresh.sort();
        let mut windows: Vec<(&str, u64)> = self
            .windows
            .iter()
            .filter(|&(_, &w)| w > 0)
            .map(|(&agent, &w)| (agent.name(), w))
            .collect();
        windows.sort();
        let pending_fork: Vec<(&str, &str)> = self
            .pending_fork
            .iter()
            .filter(|(a, sid)| self.threads.get(a) == Some(*sid))
            .map(|(a, sid)| (a.name(), sid.as_str()))
            .collect();
        let fork_notice: Vec<&str> = self.fork_notice.iter().map(|a| a.name()).collect();
        let unknown_usage_fork: Vec<(&str, &str)> = self
            .unknown_usage_fork
            .iter()
            .filter(|(a, tid)| self.threads.get(a) == Some(tid))
            .map(|(a, tid)| (a.name(), tid.as_str()))
            .collect();
        let fork_turns = self.kept_fork_turns();
        let mut observed_cache_ttl: Vec<(&str, context_policy::LearnedTtl)> = self
            .observed_cache_ttl
            .iter()
            .map(|(&agent, &learned)| (agent.name(), learned))
            .collect();
        observed_cache_ttl.sort_by_key(|(name, _)| *name);
        let mut last_turn_wall: Vec<(&str, u64)> = self
            .last_turn_wall
            .iter()
            .filter(|(agent, _)| self.threads.contains_key(agent))
            .filter_map(|(&agent, &ended)| {
                ended
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()
                    .map(|d| (agent.name(), d.as_secs()))
            })
            .collect();
        last_turn_wall.sort();
        let copies = self.kept_copies();
        // Claude's totals, for the conversations handed on and those of the copies
        let mut cost: Vec<(&str, &str, f64)> = self
            .cost_so_far
            .iter()
            .filter(|((agent, thread), _)| {
                self.threads.get(agent) == Some(thread) || copies.iter().any(|c| c.task_thread.as_ref() == Some(thread))
            })
            .map(|((agent, thread), usd)| (agent.name(), thread.as_str(), *usd))
            .collect();
        cost.sort_by_key(|&(agent, thread, _)| (agent, thread));
        let kept = serde_json::json!({"threads": self.threads(), "told": self.carry(), "records": self.carry_record(),
                                      "separate": self.separate, "reached": reached, "usage": usage,
                                      "reasoning": reasoning, "refresh": refresh, "last_turn_wall": last_turn_wall,
                                      "observed_cache_ttl": observed_cache_ttl,
                                      "windows": windows, "conversation": conversation, "folder": self.repo,
                                      "about": about, "name": self.name, "saved": saved, "task": self.selected_task, "trace": self.trace,
                                      "copies": copies, "cost": cost,
                                      "fork_turns": fork_turns, "pending_fork": pending_fork,
                                      "fork_notice": fork_notice, "unknown_usage_fork": unknown_usage_fork,
                                      "talk": self.kept_talk, "effort": self.effort});
        let path = self.dir.join(KEPT);
        // written whole with 0o600 and O_NOFOLLOW, then renamed: a crash mid-write leaves the last one
        state_file::replace(&path, kept.to_string().as_bytes()).map_err(|e| format!("{}: {e}", path.display()))?;
        if let Some(from) = self.source.as_deref().and_then(Path::parent).filter(|d| *d != self.dir) {
            let old_kept = from.join(KEPT);
            if old_kept.exists()
                && let Err(e) = fs::rename(&old_kept, from.join("resumed.json"))
            {
                let _ = self.tx.send(Event::Diagnostic(
                    "resume-rename".into(),
                    format!("could not archive {}: {e}", old_kept.display()),
                ));
            }
        }
        Ok(path)
    }

    /// `agent`'s own turn running here, which its next one waits for. The agents work side by side, together or
    /// separate: together, each is told what the others did as it starts, and what they are still doing.
    pub fn busy_for(&self, agent: Agent) -> Option<usize> {
        self.jobs
            .iter()
            .rev()
            .find(|j| j.running() && j.kind == Kind::Agent { agent, write: false })
            .map(|j| j.id)
    }

    /// Whether the agent has a conversation to continue (a turn of it in the folder has started one).
    pub fn has_conversation(&self, agent: Agent) -> bool {
        self.threads.contains_key(&agent)
    }

    /// `agent`'s next turn starts its conversation again from Ringo's record of it (see `handoff`), not from the one
    /// its program keeps: for what that one holds on to, as its model does (checked live, Claude Code 2.1.322 and
    /// codex-cli 0.167.0: resumed with no model named, each ran the model it was last given). False when it had none.
    pub fn start_over(&mut self, agent: Agent) -> bool {
        // Claude's persistent stream-json process is bound to its single session ID, so a session reset recycles it.
        // Codex app-server is natively multi-thread (`thread/start`), so it stays warm across resets.
        if agent.spec().adapter.capabilities().supports_session_reset_recycle
            && let Some(note) = self.warm.recycle(agent, "session reset")
        {
            self.warm_notes.insert(agent, note);
        }
        let Some(old) = self.threads.remove(&agent) else {
            return false;
        };
        self.usage_so_far.remove(&(agent, old.clone()));
        self.reasoning_so_far.remove(&(agent, old.clone()));
        self.usage_synced.remove(&(agent, old));
        self.context.remove(&agent);
        self.last_turn_wall.remove(&agent);
        self.task_validators.retain(|(a, _), _| *a != agent);
        true
    }

    /// Zero-model-call compaction for any agent: resets its native thread so the next turn starts fresh from
    /// Ringo's structured ground-truth handoff record without paying for an LLM summary call.
    pub fn compact_fresh(&mut self, agent: Agent) -> Result<String, String> {
        let before_fill = self.context.get(&agent).copied().unwrap_or(0);
        let base = self.base_median(agent).unwrap_or(0);
        let prior_thread = self.threads.get(&agent).cloned();
        if !self.start_over(agent) {
            return Err(format!("{} has no conversation here to compact yet", agent.name()));
        }
        let next_uid = self.trace.turn_uid(self.jobs.len() + 1);
        self.record_trace_split(agent, prior_thread, None, next_uid, "manual_compact".into());
        self.invalidate_sticky_tools(Some(agent), sticky_tools::InvalidationReason::Compact);
        self.compactions += 1;
        self.context_saved = self.context_saved.saturating_add(before_fill.saturating_sub(base));
        let fill_note = if before_fill > 0 {
            format!(" (was {} context)", fmt_k(before_fill))
        } else {
            String::new()
        };
        Ok(format!(
            "  compacted {}{fill_note} with zero model calls — next turn starts a fresh thread from Ringo's ground-truth handoff",
            agent.name()
        ))
    }

    /// Zero-token cross-provider handoff: switches active work from `from` to `to` by resetting `to`'s native
    /// thread so its next turn starts fresh carrying Ringo's ground-truth record of the conversation so far.
    pub fn handoff_to(&mut self, from: Agent, to: Agent) -> Result<String, String> {
        if from == to {
            return Err(format!(
                "already talking to {} — use /compact to start a fresh thread on {}",
                to.name(),
                to.name()
            ));
        }
        if !to.spec().read {
            return Err(format!(
                "{} works only in its own copy and cannot take over the shared conversation",
                to.name()
            ));
        }
        if self.separate {
            return Err(
                "agents are in /separate mode — run /together first so the new agent receives shared history".into(),
            );
        }
        let prior_fill = self.context.get(&to).copied().unwrap_or(0);
        let base = self.base_median(to).unwrap_or(0);
        let prior_thread = self.threads.get(&to).cloned();
        if self.start_over(to) {
            let next_uid = self.trace.turn_uid(self.jobs.len() + 1);
            self.record_trace_split(
                to,
                prior_thread,
                None,
                next_uid,
                format!("handoff_from_{}", from.name()),
            );
            self.compactions += 1;
            self.context_saved = self.context_saved.saturating_add(prior_fill.saturating_sub(base));
        }
        Ok(format!(
            "  handed off from {} to {} (0 tokens): next message goes to {} with Ringo's ground-truth record (changed files, files read, recent turns)",
            from.name(),
            to.name(),
            to.name()
        ))
    }

    /// Current context fill and handoff threshold for `agent` (the running turn's warning).
    pub fn context_fill(&self, agent: Agent) -> (u64, u64) {
        (
            self.context.get(&agent).copied().unwrap_or(0),
            self.static_threshold(agent),
        )
    }

    /// `agent`'s model window as its own CLI reports it (Claude Code 2.1.339: 1,000,000 for claude-opus-5-5; codex-cli
    /// 0.174.0: 475,000 for gpt-6.2-sol), or None before its first report this session (agy reports none).
    pub fn context_window(&self, agent: Agent) -> Option<u64> {
        self.windows.get(&agent).copied()
    }

    /// What the cost model takes `agent`'s tokens to cost (see `context_policy::Price`).
    pub fn price_of(&self, agent: Agent) -> context_policy::Price {
        self.context_price
            .or_else(|| agent.spec().adapter.protocol().price_model())
            .unwrap_or(context_policy::Price::TOKENS)
    }

    /// Pure preview of what Ringo's adaptive compaction policy will do on `agent`'s next turn (zero I/O, zero model calls).
    pub fn adaptive_preview(&self, agent: Agent) -> Option<context_policy::Verdict> {
        if self.context_mode != context_policy::Mode::Adaptive || !self.has_conversation(agent) {
            return None;
        }
        if !agent.spec().adapter.capabilities().supports_adaptive_compaction {
            return None;
        }
        let fills = self.context.get(&agent).copied().unwrap_or(0);
        let threshold = self.static_threshold(agent);
        let base = self.base_median(agent);
        let lane = self.lane(agent, self.jobs.len() + 1);
        let mine: Vec<&&Job> = lane
            .iter()
            .filter(|j| matches!(j.kind, Kind::Agent { agent: a, .. } if a == agent))
            .collect();
        let last = mine.last();
        let idle_s = self.idle_secs(agent, last.map(|j| **j));
        let ttl_s = self.effective_cache_ttl_s(agent)?;
        let cold = idle_s.is_some_and(|i| i > ttl_s);
        let price = self.price_of(agent);
        // Estimate lean handoff record size without running git diff; bounded conservatively at 1.5k tokens if unknown.
        let record_est = if fills > threshold || context_policy::could_start_fresh(fills, base, cold, price) {
            Some(
                self.last_assembly
                    .get(&agent)
                    .and_then(|a| a["anchor_record"].as_u64())
                    .map(|b| (b / 4).max(500))
                    .unwrap_or(1_500),
            )
        } else {
            (base.is_none()).then_some(0)
        };
        let signals = context_policy::Signals {
            fills,
            base,
            record: record_est,
            idle_s,
            ttl_s,
            price,
            previous_ended_badly: last
                .is_some_and(|j| matches!(j.status, Status::Failed(_) | Status::Cancelled | Status::Lost(_))),
            continuation: false,
            fresh_last_turn: last.is_some_and(|j| j.started_fresh),
        };
        Some(context_policy::decide_with_edit_tx(
            &signals,
            threshold,
            self.context_window(agent).unwrap_or(0),
            self.edit_tx_guard && last.is_some_and(|j| !j.touched.is_empty() && !j.ran),
        ))
    }

    /// How long `agent`'s prompt cache is taken to live, in seconds: as its own resumed turns showed lately, or else
    /// the adapter's assumption. Returns `None` for adapters without a measured or defined cache TTL.
    pub(crate) fn effective_cache_ttl_s(&self, agent: Agent) -> Option<u64> {
        let default_s = agent.spec().adapter.protocol().cache_ttl_s()?;
        let base_s = self
            .observed_cache_ttl
            .get(&agent)
            .filter(|l| l.holds(default_s, limits::unix_now()))
            .map_or(default_s, |l| l.ttl_s);
        let mode = ttl_estimator::CacheTtlMode::from_env();
        let (resolved, _) = ttl_estimator::resolve_ttl_s(mode, agent.name(), base_s, self.ttl_estimates.as_ref());
        Some(resolved)
    }

    pub(crate) fn effective_cache_ttl_source(&self, agent: Agent) -> Option<&'static str> {
        let default_s = agent.spec().adapter.protocol().cache_ttl_s()?;
        let base_s = self
            .observed_cache_ttl
            .get(&agent)
            .filter(|l| l.holds(default_s, limits::unix_now()))
            .map_or(default_s, |l| l.ttl_s);
        let mode = ttl_estimator::CacheTtlMode::from_env();
        let (_, source) = ttl_estimator::resolve_ttl_s(mode, agent.name(), base_s, self.ttl_estimates.as_ref());
        Some(source)
    }

    /// Mutable access to an agent's in-memory sticky tool-shape state (`RINGO_STICKY_TOOLS`).
    pub fn sticky_state_mut(&mut self, agent: Agent) -> &mut sticky_tools::StickyState {
        self.sticky_tools.entry(agent).or_default()
    }

    /// Invalidates an agent's sticky tool-shape state (or all agents if `agent` is `None`).
    pub fn invalidate_sticky_tools(&mut self, agent: Option<Agent>, reason: sticky_tools::InvalidationReason) {
        match agent {
            Some(a) => {
                if let Some(st) = self.sticky_tools.get_mut(&a) {
                    st.invalidate(reason);
                }
            }
            None => {
                for st in self.sticky_tools.values_mut() {
                    st.invalidate(reason);
                }
            }
        }
    }

    /// Sets an agent's reported context fill tokens (used by `scenariorun` `set_context` to test handoff/refill).
    pub fn set_agent_context(&mut self, agent: Agent, tokens: u64) {
        self.context.insert(agent, tokens);
    }

    /// What the opening call of a resumed turn that finished says about how long the agent's cache lives. Only a call
    /// that reported its cache counts, on the model the conversation was on before, is evidence. Returns a log line
    /// when the lifetime in use changed.
    fn learn_cache_ttl(&mut self, id: usize) -> Option<String> {
        let job = &self.jobs[id - 1];
        let Kind::Agent { agent, write: false } = job.kind else {
            return None;
        };
        let (idle_s, prior_fills, base) = job.opening_resumed?;
        let (read, _) = job.opening_cache?;
        let input = *job.call_inputs.first()?;
        if job.resume_lost {
            return None;
        }
        let before = self.jobs[..id - 1]
            .iter()
            .rev()
            .find(|j| j.lane == job.lane && matches!(j.kind, Kind::Agent { agent: a, write: false } if a == agent));
        if before.is_some_and(|j| j.model.is_some() && job.model.is_some() && j.model != job.model) {
            return None; // another model has a cache of its own
        }
        let sample = context_policy::CacheSample {
            idle_s,
            carried: prior_fills.saturating_sub(base),
            read: read.saturating_sub(base),
            uncached: input.saturating_sub(read),
        };
        let default_s = agent.spec().adapter.protocol().cache_ttl_s()?;
        let was = self.effective_cache_ttl_s(agent)?;
        let own = self.observed_cache_ttl.get(&agent).copied();
        let learn = |shared: Option<context_policy::LearnedTtl>| {
            // what another session learned since counts, and this turn adds to it
            let prior = own.filter(|o| shared.is_none_or(|s| o.at > s.at)).or(shared);
            context_policy::learn_cache_ttl(prior, default_s, limits::unix_now(), sample)
        };
        let updated = update_global_cache_ttl(&self.root, agent, default_s, learn).unwrap_or_else(|e| {
            self.record_diagnostic("cache_ttl", format!("{GLOBAL_CACHE_TTL} is not updated: {e}"));
            learn(None)
        });
        match updated {
            Some(learned) => self.observed_cache_ttl.insert(agent, learned),
            None => self.observed_cache_ttl.remove(&agent),
        };
        let now = self.effective_cache_ttl_s(agent)?;
        (now != was).then(|| {
            format!(
                "ctx {}: its cache is now taken to live {}m, not {}m, as its resumed turns showed",
                agent.name(),
                now / 60,
                was / 60
            )
        })
    }

    /// Guardrail for silent warm-resume cache busts (e.g. mid-thread prefix/plugin/tool-schema drift):
    /// when a resumed turn within the agent's effective TTL carries >= 10k tokens on the same model and
    /// Call #1 reads less than half of them from the cache (with uncached >= half of carried), records a `/dev`
    /// diagnostic. The share is of what was carried, not of the whole call: a long new message is no lost cache.
    fn check_warm_cache_bust(&mut self, id: usize) -> Option<String> {
        let job = &self.jobs[id - 1];
        let Kind::Agent { agent, write: false } = job.kind else {
            return None;
        };
        let (idle_s, prior_fills, base) = job.opening_resumed?;
        let (read, write) = job.opening_cache?;
        let input = *job.call_inputs.first()?;
        if job.resume_lost || input == 0 {
            return None;
        }
        let before = self.jobs[..id - 1]
            .iter()
            .rev()
            .find(|j| j.lane == job.lane && matches!(j.kind, Kind::Agent { agent: a, write: false } if a == agent));
        if before.is_some_and(|j| j.model.is_some() && job.model.is_some() && j.model != job.model) {
            return None;
        }
        let ttl_s = self.effective_cache_ttl_s(agent)?;
        if idle_s > ttl_s {
            return None;
        }
        let carried = prior_fills.saturating_sub(base);
        if carried < 10_000 {
            return None;
        }
        let uncached = input.saturating_sub(read);
        if read.saturating_sub(base).saturating_mul(2) >= carried || uncached < carried / 2 {
            return None;
        }
        let hit_pct = (read.min(input) as f64 / input as f64) * 100.0;
        let detail = format!(
            "{} warm resume cache bust at {}m{}s idle (ttl {}m): call #1 hit {:.1}% (read {}, write {}, carried {})",
            agent.name(),
            idle_s / 60,
            idle_s % 60,
            ttl_s / 60,
            hit_pct,
            fmt_k(read),
            fmt_k(write),
            fmt_k(carried),
        );
        self.record_diagnostic("cache-bust", detail.clone());
        self.dev_mode.then(|| format!("dev cache-bust: {detail}"))
    }

    /// Live prompt-cache warmth for `agent` when it has an active conversation and a recorded last-turn end time.
    /// Returns `None` while the agent is running, has no active conversation, or has no idle timestamp, and for an agent
    /// whose cache Ringo knows nothing of: only Claude's and Codex's are measured.
    pub fn cache_warmth(&self, agent: Agent) -> Option<CacheWarmth> {
        if !self.has_conversation(agent) || !agent.spec().adapter.capabilities().supports_adaptive_compaction {
            return None;
        }
        let lane = self.lane(agent, self.jobs.len() + 1);
        let last = lane
            .iter()
            .rev()
            .find(|j| matches!(j.kind, Kind::Agent { agent: a, .. } if a == agent))
            .copied();
        let idle_s = self.idle_secs(agent, last)?;
        let ttl_s = self.effective_cache_ttl_s(agent)?;
        let default_s = agent.spec().adapter.protocol().cache_ttl_s()?;
        Some(CacheWarmth {
            idle_s,
            ttl_s,
            remaining_s: ttl_s.saturating_sub(idle_s),
            warm: idle_s <= ttl_s,
            measured: ttl_s != default_s,
        })
    }

    /// Wall-clock and monotonic idle measurement since `agent`'s last completed turn ended.
    /// On a backward wall-clock jump (NTP step), returns `wall_idle_s = None` and `clock_jump = true`
    /// rather than silently substituting monotonic elapsed time.
    pub(crate) fn idle_measurement(&self, agent: Agent, last: Option<&Job>) -> IdleMeasurement {
        if last.is_some_and(|j| j.running()) {
            return IdleMeasurement::default();
        }
        let mono_dur = last.and_then(|j| j.elapsed.map(|e| j.started.elapsed().saturating_sub(e)));
        let mono_idle_s = mono_dur.map(|d| d.as_secs());
        let ended = last
            .and_then(|j| j.wall_end)
            .or_else(|| self.last_turn_wall.get(&agent).copied());
        if let Some(ended) = ended {
            match SystemTime::now().duration_since(ended) {
                Ok(wall_dur) => IdleMeasurement {
                    wall_idle_s: Some(wall_dur.as_secs()),
                    mono_idle_s,
                    idle_host_slept_s: mono_dur.and_then(|m| awake::slept_secs(m, wall_dur)),
                    clock_jump: false,
                },
                Err(_) => IdleMeasurement {
                    wall_idle_s: None,
                    mono_idle_s,
                    idle_host_slept_s: None,
                    clock_jump: true,
                },
            }
        } else {
            IdleMeasurement {
                wall_idle_s: mono_idle_s,
                mono_idle_s,
                idle_host_slept_s: None,
                clock_jump: false,
            }
        }
    }

    /// Wall-clock seconds since `agent`'s last completed turn ended, surviving Mac sleep and `/restart`.
    /// Returns `None` on a backward wall-clock jump instead of silently falling back to monotonic elapsed.
    pub(crate) fn idle_secs(&self, agent: Agent, last: Option<&Job>) -> Option<u64> {
        self.idle_measurement(agent, last).wall_idle_s
    }

    /// Whether Claude and Codex read turns get the session-scoped `ringo context-server` MCP tools. Opt-in with
    /// `RINGO_CONTEXT_MCP=1`, and fixed for the life of the process: tool definitions sit at the front of the
    /// prompt, so a tool list that changed partway through a conversation (for example on the first turn that
    /// added a ledger entry) would throw away the cached prefix and re-bill the whole context.
    pub fn context_mcp_enabled(&self) -> bool {
        env_flag("RINGO_CONTEXT_MCP")
    }

    /// Whether a fresh handoff to `adapter` opens with the `<ringo_epoch_brief>`. Always for the local worker;
    /// for Claude and Codex only with `RINGO_EPOCH_BRIEF=1` until the handoff bench shows it helps, since the
    /// handoff record already carries the owner's own words.
    pub fn epoch_brief_enabled(&self, adapter: Adapter) -> bool {
        adapter.capabilities().default_epoch_brief || env_flag("RINGO_EPOCH_BRIEF")
    }

    /// Live context & compaction inspector for `/context`: shows active policy mode, per-agent context fill,
    /// measured fixed base, cache warmth, and next-turn handoff verdict.
    pub fn context_report(&self, agents: &[Agent]) -> String {
        let mut lines = vec![format!(
            "  Context & compaction policy: {} · /compaction changes it",
            self.compaction_line()
        )];
        for &agent in agents {
            let fills = self.context.get(&agent).copied().unwrap_or(0);
            let threshold = self.static_threshold(agent);
            let base = self.base_median(agent);
            let active = self.has_conversation(agent);
            let lane = self.lane(agent, self.jobs.len() + 1);
            let mine: Vec<&&Job> = lane
                .iter()
                .filter(|j| matches!(j.kind, Kind::Agent { agent: a, .. } if a == agent))
                .collect();
            let last = mine.last();
            let idle_s = self.idle_secs(agent, last.map(|j| **j));
            let ttl_s = self.effective_cache_ttl_s(agent);
            let default_ttl_s = agent.spec().adapter.protocol().cache_ttl_s();
            let measured = match (ttl_s, default_ttl_s) {
                (Some(t), Some(d)) if t != d => format!(", ttl {}m measured", t / 60),
                _ => String::new(),
            };
            let warmth = match (idle_s, ttl_s) {
                // how long this agent's cache lives is not known, so nothing is said of it
                (Some(i), None) => format!("— ({}m idle)", i / 60),
                (Some(i), _) if !agent.spec().adapter.capabilities().supports_adaptive_compaction => {
                    format!("— ({}m idle)", i / 60)
                }
                (Some(i), Some(t)) if i > t => format!("cold ({}m idle{measured})", i / 60),
                (Some(i), Some(t)) => format!(
                    "warm · {} ({}m idle{measured})",
                    format_cache_remaining(t.saturating_sub(i)),
                    i / 60
                ),
                (None, Some(t)) if !measured.is_empty() => format!("— (ttl {}m measured)", t / 60),
                (None, _) => "—".into(),
            };
            let base_parts = self.last_base_parts.get(&agent);
            let base_detail = base_parts
                .and_then(|b| b.format_detail(base))
                .map(|d| format!(" {d}"))
                .unwrap_or_default();
            let base_str = format!(
                "{}{base_detail}",
                base.map(fmt_k).unwrap_or_else(|| "unmeasured".into())
            );
            let window = self.context_window(agent);
            let pct = fills
                .saturating_mul(100)
                .checked_div(window.unwrap_or(threshold))
                .unwrap_or(0);
            let status = if !active {
                "fresh next turn".to_string()
            } else {
                let next_note = match self.adaptive_preview(agent) {
                    Some(v) if v.action == context_policy::Action::Fresh => {
                        let save = v
                            .saving
                            .filter(|s| *s > 0)
                            .map(|s| format!(" · est. ~{}/call saved", fmt_k(s as u64)))
                            .unwrap_or_default();
                        format!(" · next turn: compact{save}")
                    }
                    Some(_) => " · next turn: resume".into(),
                    None => String::new(),
                };
                let size = match window {
                    Some(w) if self.context_mode == context_policy::Mode::Off => {
                        format!(
                            "{} of its {} window ({pct}%)",
                            fmt_k(fills),
                            context_policy::fmt_window(w)
                        )
                    }
                    Some(w) => format!(
                        "{} of its {} window ({pct}%) · handoff threshold {}",
                        fmt_k(fills),
                        context_policy::fmt_window(w),
                        fmt_k(threshold)
                    ),
                    None if self.context_mode == context_policy::Mode::Off => format!("{} context", fmt_k(fills)),
                    None => format!("{} context · handoff threshold {}", fmt_k(fills), fmt_k(threshold)),
                };
                format!("{size} · base {base_str} · cache {warmth}{next_note}")
            };
            lines.push(format!("    {:<8} {status}", agent.name()));
            if let Some(hint) = base_parts.and_then(|b| b.heavy_doc_hint()) {
                lines.push(format!("             {hint}"));
            }
            if let Some(a) = self.last_assembly.get(&agent) {
                let n = |key: &str| a[key].as_u64().unwrap_or(0);
                let kind = a["assignment_kind"]
                    .as_str()
                    .map_or(String::new(), |k| format!(" ({k})"));
                lines.push(format!(
                    "             last turn sent {} bytes: assignment {}{kind} · record {} · envelope {} · \
                                    message {} · ~{} tokens (estimate); provider system/tools/history unknown",
                    n("total"),
                    n("assignment"),
                    n("anchor_record"),
                    n("envelope"),
                    n("current_message"),
                    fmt_k(n("total") / 4)
                ));
            }
            if self.has_conversation(agent)
                && let Some(thread) = self.threads.get(&agent)
                && self.compacted_threads.contains(&(agent, thread.clone()))
            {
                lines.push(
                    "             compacted in place by the provider: the next turn re-sends the full task assignment"
                        .into(),
                );
            }
            let cov = self.coverage_for(agent);
            if cov.total_lane_turns > 0 || cov.active_thread.is_some() {
                lines.push(format!("             trace: {}", cov.short_label()));
            }
        }
        if self.compactions > 0 {
            let s = if self.compactions == 1 { "" } else { "s" };
            lines.push(format!(
                "  Ringo handoffs this session: {} compaction{s}, ~{} context tokens shed, before the record each next turn sends (0 model calls)",
                self.compactions,
                fmt_k(self.context_saved)
            ));
        }
        if let Some(ceiling) = self.prompt_ceiling {
            lines.push(format!(
                "  Host prompt ceiling: {ceiling} bytes (RINGO_PROMPT_MAX_BYTES; a turn over it is refused, never cut)"
            ));
        }
        if let Ok(Some(task)) = self.selected_task() {
            lines.push(format!(
                "  Active task anchor: {} ({} constraints, {} decisions)",
                task.id,
                task.constraints.len(),
                task.decisions.len()
            ));
        }
        lines.push("  Commands: /compact (zero-token handoff) · /handoff @agent (switch provider) · /compact llm (Claude) · /clear".into());
        lines.join("\n")
    }

    /// The effort a turn of an agent of `adapter` is asked for, in a word that adapter knows.
    fn effort_for(&self, adapter: Adapter) -> Option<&'static str> {
        adapter.protocol().map_effort(self.effort.or(self.tier.effort()))
    }

    /// The agents `agent`'s turn may ask (`peers`): the others set up that work in this folder and are installed. Not one
    /// that bills a key: only the owner starts a turn that costs money.
    fn askable(&self, agent: Agent) -> Vec<Agent> {
        self.peers
            .iter()
            .copied()
            .filter(|a| {
                *a != agent
                    && !agent.apart_from(*a)
                    && a.spec().read
                    && self.installed(*a)
                    && !billing::bills_key(&self.root, *a)
            })
            .collect()
    }

    /// Starts what the running turns have asked of other agents since the last look (`serve_asks` wrote each ask
    /// into its turn's folder). The agent asked takes a turn of its own, in read mode whatever the session's and
    /// without the means to ask in its turn; its reply is the answer (`end_with`). An ask that cannot be served is
    /// answered at once with the reason, which the asking agent reads and works around. True when one came.
    fn take_asks(&mut self) -> bool {
        if !self.jobs.iter().any(|j| j.running() && j.can_ask) {
            return false;
        }
        let asking: Vec<usize> = self
            .jobs
            .iter()
            .filter(|j| j.running() && j.can_ask)
            .map(|j| j.id)
            .collect();
        let mut any = false;
        for id in asking {
            let asks = self.jobs[id - 1].dir.join("asks");
            loop {
                let n = self.jobs[id - 1].asked + 1;
                let Ok(bytes) = fs::read(asks.join(format!("{n}.json"))) else {
                    break;
                };
                any = true;
                self.jobs[id - 1].asked = n;
                // the server writes each ask whole; one that does not read is answered, not waited on
                let ask = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap_or_default();
                let Kind::Agent { agent: asker, .. } = self.jobs[id - 1].kind else {
                    break;
                };
                let (name, question) = (
                    ask["agent"].as_str().unwrap_or(""),
                    ask["question"].as_str().unwrap_or(""),
                );
                let (answer, others) = (asks.join(format!("{n}.answer")), self.askable(asker));
                let transfer = ask["handoff"] == true;
                let target = match Agent::from_name(name).filter(|a| others.contains(a)) {
                    _ if n > MAX_ASKS => Err(format!(
                        "this turn has asked {MAX_ASKS} times already: go on with what you have"
                    )),
                    None => Err(format!(
                        "there is no agent {name} to ask here: {}",
                        others.iter().map(|a| a.name()).collect::<Vec<_>>().join(", ")
                    )),
                    Some(_)
                        if question.trim().is_empty()
                            || question.len() > ASK_QUESTION_MAX
                            || question.contains("[image:") =>
                    {
                        Err("invalid peer brief or attachment".into())
                    }
                    Some(target) if transfer => {
                        let parallel = ask["parallel"] == true;
                        match self.queue_transfer(id, target, question, parallel) {
                            Ok(()) => {
                                self.jobs[id - 1].push_log(format!("queued handoff to {name}"));
                                answer_ask(
                                    &answer,
                                    true,
                                    if parallel {
                                        "Queued in a separate worktree pending sign-in. Continue your own work."
                                    } else {
                                        "Queued pending successful completion and sign-in verification. Finish your turn now."
                                    },
                                );
                            }
                            Err(e) => answer_ask(&answer, false, &e),
                        }
                        continue;
                    }
                    Some(target) if self.busy_for(target).is_some() => {
                        Err(format!("{name} is at work on something else: go on without it"))
                    }
                    Some(target) => Ok(target),
                };
                let started = target.and_then(|target| {
                    let prompt = format!(
                        "{0} is in the middle of a turn for me and asks you:\n\n{question}\n\nAnswer {0} directly \
                                      and briefly. Look at the files if it helps; change nothing.",
                        asker.name()
                    );
                    let started = self.launch_peer(target, &prompt, Mode::Read, false, By::Owner);
                    started.map_err(|e| format!("{name} could not be asked: {e}"))
                });
                match started {
                    Ok(asked) => {
                        let job = &mut self.jobs[asked - 1];
                        job.asked_by = Some((id, answer));
                        // what it was told of the turns it missed is in its log (/show N); the conversation shows its answer
                        job.fresh.retain(|said| !matches!(said, Said::Line(_)));
                        self.jobs[id - 1].push_log(format!("asks {name}: {}", parse::short(question, 200)));
                    }
                    Err(why) => {
                        self.jobs[id - 1].push_log(format!("asked {name}, and was told: {why}"));
                        answer_ask(&answer, false, &why);
                    }
                }
            }
        }
        any
    }

    /// A new conversation: the next turn of each agent starts fresh instead of resuming (`/clear`).
    pub fn forget(&mut self) {
        self.threads.clear();
        self.usage_so_far.clear();
        self.reasoning_so_far.clear();
        self.usage_synced.clear();
        self.context.clear();
        self.invalidate_sticky_tools(None, sticky_tools::InvalidationReason::Clear);
        // `observed_cache_ttl` is provider-wide and persists across `/clear`, like `windows`.
        self.last_turn_wall.clear();
        self.heard.clear();
        self.told.clear();
        self.before.clear();
        self.reached_before.clear();
        self.task_validators.clear();
        self.transfers.clear();
        self.pending_fork.clear();
        self.fork_notice.clear();
        self.unknown_usage_fork.clear();
        self.kept_talk = None;
        self.start = self.jobs.len() + 1;
    }

    /// The folder's files as they are now, as a git tree: every file git does not ignore, untracked ones too. A
    /// private copy of the index (`index`) stages them, so the owner's index, stash and HEAD are never touched.
    /// ceiling: hashes each new or changed file every call; a large file git does not ignore slows a turn's start.
    fn snapshot(&self, index: &Path) -> Result<String, String> {
        self.snapshot_with_reuse(index, false)
    }

    /// Like `snapshot`, optionally reusing an existing private `index` file (e.g. at turn end, reusing the index
    /// built at turn start so git's stat cache avoids re-hashing unchanged untracked/modified files).
    fn snapshot_with_reuse(&self, index: &Path, reuse_index: bool) -> Result<String, String> {
        self.snapshot_store.snapshot(index, reuse_index)
    }

    /// git on the owner's folder as /undo keeps it: the project's repository, or outside one Ringo's undo store,
    /// run from the folder's top (a patch applied from below it would skip the files outside it).
    fn folder(&self) -> Command {
        self.snapshot_store.git_command()
    }

    /// Whether the owner's own Codex instructions (the first of AGENTS.override.md and AGENTS.md with any text in it)
    /// send Codex to Ringo: a turn Ringo launched is then told it is already in Ringo (see CODEX_IN_RINGO). Not when
    /// the owner's Codex settings give developer instructions of their own, which the thread's would replace.
    /// ceiling: the settings are scanned for the key, not parsed; such an owner's turns still follow the file.
    /// Whether the owner's own Codex config.toml sets `key` (theirs wins over a setting of Ringo's).
    /// ceiling: a key under a profile counts as set too.
    fn codex_sets(&self, agent: Agent, key: &str) -> bool {
        fs::read(self.codex_home_of(agent).join("config.toml")).is_ok_and(|b| {
            String::from_utf8_lossy(&b).lines().any(|l| {
                l.trim_start()
                    .strip_prefix(key)
                    .is_some_and(|rest| rest.trim_start().starts_with('='))
            })
        })
    }

    /// The between-turn size past which `agent`'s next turn starts fresh from the record. The static mode with no
    /// window of the owner's takes four fifths of the window the agent's CLI reports, as `/compaction <window>` does
    /// with the owner's (160k until a report, four fifths of the 200k it used to assume for every model). Otherwise
    /// `handoff_at`: the owner's window, a turn policy's number, or in the adaptive mode the size past which a
    /// conversation is too large to keep for continuity's sake (`Signals::continuity_guard`); the cost model starts
    /// one fresh well before it.
    fn static_threshold(&self, agent: Agent) -> u64 {
        let own = self.handoff_pinned || self.compaction_window.is_some();
        match self.windows.get(&agent) {
            Some(&window) if self.context_mode == context_policy::Mode::Static && !own => {
                context_policy::Compaction::handoff_at(window)
            }
            _ => self.handoff_at,
        }
    }

    /// Codex's folder for the account `agent` is on.
    fn codex_home_of(&self, agent: Agent) -> &Path {
        agent.spec().account.as_deref().unwrap_or(&self.codex_home)
    }

    fn codex_told_to_use_ringo(&self, agent: Agent) -> bool {
        let home = self.codex_home_of(agent);
        let read = |name: &str| fs::read(home.join(name)).map(|b| String::from_utf8_lossy(&b).to_lowercase());
        let own =
            read("config.toml").is_ok_and(|t| t.lines().any(|l| l.trim_start().starts_with("developer_instructions")));
        !own && ["AGENTS.override.md", "AGENTS.md"]
            .into_iter()
            .filter_map(|f| read(f).ok())
            .find(|text| !text.trim().is_empty())
            .is_some_and(|text| text.contains("ringo"))
    }

    /// Ringo's state folder for this session: agents.json and rules.md are there.
    pub fn state(&self) -> &Path {
        &self.root
    }

    /// The owner's own rules for every Claude turn: a file they write in Ringo's state folder. With none, a turn is as
    /// it always was.
    pub fn rules_path(&self) -> PathBuf {
        self.root.join("rules.md")
    }

    /// Whether /undo works here: a git project, or Ringo's own store for the folder.
    pub fn undoable(&self) -> bool {
        self.snapshot_store.is_enabled()
    }

    /// A commit holding `tree`, on `parent` when there is one; no branch points at it. It goes where the folder's
    /// trees are: the project's repository, or outside one Ringo's undo store.
    fn commit(&self, tree: &str, parent: Option<&str>, message: &str) -> Result<String, String> {
        self.snapshot_store.commit(tree, parent, message)
    }

    /// Refuses a change to the owner's folder while an agent turn works in it: the turn's own after would take it in.
    fn idle(&self, what: &str) -> Result<(), String> {
        match self.busy() {
            Some(id) => Err(format!(
                "#{id} is working in this folder: {what} when it ends (Esc stops it)"
            )),
            None => Ok(()),
        }
    }

    /// The files a turn said it edited, by full path: as it named them, and what that is where it named a link.
    fn reported(&self, id: usize) -> HashSet<PathBuf> {
        let remote = self.is_remote().then(|| self.runner().target().root_str());
        let touched = self.jobs[id - 1].touched.iter().flat_map(|file| {
            // an agent elsewhere names the project's folder there
            let here = remote.as_ref().and_then(|root| Path::new(file).strip_prefix(root).ok());
            let path = self.repo.join(here.unwrap_or(Path::new(file)));
            [outside::entry(&path), resolved(&path)]
        });
        touched.collect()
    }

    /// `/undo`: the files the latest agent turn in this folder said it edited go back to how they were before it (each
    /// /undo goes one turn further back). Any of them edited since that turn, anywhere in it, makes it refuse,
    /// leaving everything as is. Other files that changed meanwhile stay and are named: what a command wrote and what
    /// the owner saved while the turn ran look the same from here, and the owner's work is never taken back unasked.
    /// ceiling: a file that the turn and the owner both edited while it ran goes back whole.
    pub fn undo(&mut self) -> Result<String, String> {
        self.take_back(outside::Part::Reported)
    }

    /// `/undo all`: every file that changed while the turn ran. Right after an `/undo` that left some, those.
    pub fn undo_all(&mut self) -> Result<String, String> {
        self.take_back(outside::Part::All)
    }

    /// What the latest `/undo` left as it is, while `/undo all` still means the rest of that turn.
    pub fn left_by_undo(&self) -> &[String] {
        let target = self.is_remote().then(|| self.runner().target().clone());
        self.part_undone_here(&target)
            .map_or(&[], |id| self.jobs[id - 1].left.as_slice())
    }

    /// The turn whose rest `/undo all` means: one taken back in part, with no turn at work in this place since.
    fn part_undone_here(&self, target: &Option<runner::ExecutionTarget>) -> Option<usize> {
        let here = |j: &Job| j.execution_target == *target;
        let &(id, jobs) = self.part_undone.iter().rev().find(|(id, _)| here(&self.jobs[id - 1]))?;
        let since = self.jobs[jobs..]
            .iter()
            .any(|j| here(j) && (j.before.is_some() || !j.outside().is_empty()));
        (!since).then_some(id)
    }

    fn take_back(&mut self, mut part: outside::Part) -> Result<String, String> {
        use outside::Part;
        let target = self.is_remote().then(|| self.runner().target().clone());
        let mut job = self
            .jobs
            .iter()
            .rev()
            .find(|j| j.execution_target == target && j.can_be_undone());
        // Right after an `/undo` that left some, with no turn at work here since, `all` means the rest of that turn.
        if part == Part::All
            && let Some(id) = self.part_undone_here(&target)
        {
            (job, part) = (Some(&self.jobs[id - 1]), Part::Rest);
        }
        if let (None, Some(why)) = (job, &self.no_undo) {
            return Err(format!("/undo is off here: {why}"));
        }
        self.idle("/undo")?;
        let job = job.ok_or("nothing to undo: no agent turn has changed files here yet")?;
        let id = job.id;
        // the rest has patches of its own: they are how what is taken back can be had again
        let name = if part == Part::Rest { "undo-rest" } else { "undo" };
        let (patch, index) = (job.dir.join(format!("{name}.patch")), job.dir.join("index"));
        let files = part.of(&job.changed, &job.unreported);
        let here = match (&job.before, &job.after) {
            (Some(before), Some(after)) if !files.is_empty() => Some(outside::Change {
                store: self.snapshot_store.as_ref(),
                index: &index,
                patch: &patch,
                before,
                after,
                changed: files.clone(),
            }),
            _ => None,
        };
        let places: Vec<(&outside::Elsewhere, PathBuf)> = job
            .elsewhere
            .kept()
            .iter()
            .enumerate()
            .filter(|(_, place)| place.has(part))
            .map(|(n, place)| (place, job.dir.join(format!("{name}-{n}.patch"))))
            .collect();
        // everything is looked at before anything is put back: all of it goes, or none
        here.as_ref().map_or(Ok(()), |c| c.check(id))?;
        for (place, patch) in &places {
            place.check(id, patch, part)?;
        }
        here.as_ref().map_or(Ok(()), |c| c.take_back())?;
        let (mut failed, mut stayed) = (Vec::new(), Vec::new());
        for (place, patch) in &places {
            if let Err(why) = place.take_back(patch, part) {
                failed.push(why);
                stayed.extend(place.names(part));
            }
        }
        let retained: Vec<_> = places.iter().filter_map(|(p, _)| p.retained_folder()).collect();
        let mut away: Vec<String> = places.iter().flat_map(|(p, _)| p.names(part)).collect();
        away.retain(|path| !retained.contains(path));
        let mut said = Vec::new();
        if here.is_some() {
            said.push(format!("{} back as before", files.join(", ")));
        }
        if !away.is_empty() && failed.is_empty() {
            said.push(format!("outside the project, {} back as before", away.join(", ")));
        }
        said.extend(retained.into_iter().map(|path| format!("kept nonempty folder {path}")));
        let nothing = here.is_none() && places.is_empty();
        let rest: Vec<String> = job.unreported.iter().cloned().chain(job.outside_unreported()).collect();
        if part == Part::Rest {
            // what the `/undo` before this one could not put back is still there
            stayed.extend(job.left.iter().filter(|f| !rest.contains(f)).cloned());
        }
        let left = if part == Part::Reported { rest } else { Vec::new() };
        // `/undo all` may take back the owner's own work with the rest, so it says where that is kept
        if part != Part::Reported {
            let inside = (here.is_some() && !job.unreported.is_empty()).then_some(&patch);
            let outside = places
                .iter()
                .filter(|(p, _)| p.has(Part::Rest))
                .filter_map(|(p, f)| p.recovery(f));
            let kept: Vec<String> = inside
                .cloned()
                .into_iter()
                .chain(outside)
                .map(|f| f.display().to_string())
                .collect();
            if !kept.is_empty() {
                said.push(format!("what they held is kept in {}", kept.join(", ")));
            }
        }
        let job = &mut self.jobs[id - 1];
        job.undone = true;
        job.left = left.iter().cloned().chain(stayed).collect();
        let marked = turn_patch::update_flags(&job.dir, Some(job.left.is_empty()), None, None);
        if part == Part::Rest {
            self.part_undone.retain(|&(turn, _)| turn != id);
        }
        if !left.is_empty() {
            self.part_undone.push((id, self.jobs.len()));
        }
        if let Err(e) = marked {
            self.record_diagnostic("turn-patch", format!("#{id}: {e}"));
        }
        if !failed.is_empty() {
            // what was put back stays so: a second try would find it changed
            return Err(format!(
                "undid #{id} only in part: {}not put back: {}",
                said.iter().map(|s| format!("{s}; ")).collect::<String>(),
                failed.join("; ")
            ));
        }
        let kept = (!left.is_empty()).then(|| {
            format!(
                "left as they are, because #{id} did not say it edited them (a command it ran did, or you did \
                 meanwhile): {}. /undo all takes those back too",
                left.join(", ")
            )
        });
        Ok(match (nothing, kept) {
            (true, Some(kept)) => format!("nothing of #{id} went back; {kept}, and /undo goes one turn further back"),
            (_, Some(kept)) => format!("undid #{id}: {}; {kept}", said.join("; ")),
            (_, None) => format!("undid #{id}: {}", said.join("; ")),
        })
    }

    fn new_job(&mut self, kind: Kind, title: &str) -> Result<usize, String> {
        if self.taken() >= self.max_jobs {
            return Err(format!(
                "{} jobs are running (limit {}); wait for one or /kill it",
                self.taken(),
                self.max_jobs
            ));
        }
        self.add_job(kind, title)
    }

    fn add_job(&mut self, kind: Kind, title: &str) -> Result<usize, String> {
        if let Some(why) = &self.hold {
            return Err(format!("{why}; try again when it finishes"));
        }
        let id = self.jobs.len() + 1;
        let dir = self.dir.join("jobs").join(id.to_string());
        private_dir(&dir)?;
        self.jobs.push(Job {
            id,
            kind,
            title: parse::short(title, 60),
            title_full: title.to_string(),
            status: Status::Running,
            started: Instant::now(),
            tier: self.tier,
            elapsed: None,
            first_token: None,
            thought_time: Duration::ZERO,
            thoughts: Vec::new(),
            thoughts_omitted: 0,
            omitted_thought_tokens: 0,
            reported_reasoning: None,
            reasoning_closed: false,
            announced_stops: HashSet::new(),
            activity: "starting".into(),
            tokens: Tokens::default(),
            live: Tokens::default(),
            calls: 0,
            warned: 0,
            subs: Vec::new(),
            log: VecDeque::new(),
            fresh: Vec::new(),
            dir,
            worktree: None,
            base: None,
            remote_pgid: Arc::new(Mutex::new(None)),
            remote_target: self.active_target_label(),
            execution_target: self.is_remote().then(|| self.runner().target().clone()),
            head_then: None,
            applied: AppliedSet::default(),
            restored: false,
            historical: false,
            was_id: None,
            notes: Vec::new(),
            branch: None,
            commit_sha: None,
            pushed_remote: None,
            pr: None,
            continued_from: None,
            continued_by: None,
            unchanged: false,
            touched: BTreeSet::new(),
            read: Vec::new(),
            before: None,
            after: None,
            changed: Vec::new(),
            unreported: Vec::new(),
            undone: false,
            left: Vec::new(),
            elsewhere: Default::default(),
            servers: Vec::new(),
            billed: None,
            asks: VecDeque::new(),
            scheduled: self.scheduled_closed,
            #[cfg(unix)]
            secret_broker: None,
            lane: None,
            steps: Vec::new(),
            commands: VecDeque::new(),
            ran: false,
            input: None,
            pid: None,
            cancel: Arc::new(AtomicBool::new(false)),
            steered: Vec::new(),
            gate: Arc::default(),
            codex_turn: None,
            usage_after: None,
            reasoning_after: None,
            connectors: false,
            reached: false,
            model: None,
            talk: false,
            planning: false,
            codex_asks: false,
            held_to_ask: false,
            over_acp: false,
            had_fork_notice: false,
            questions_enabled: false,
            unknown_fork_turn: false,
            can_ask: false,
            peer_task: self.selected_task.clone(),
            launch_mode: self.mode,
            judged: false,
            leave: None,
            queued_transfer: false,
            handoff_from: None,
            helper: None,
            tasks: None,
            asked: 0,
            asked_by: None,
            counted: false,
            uncounted: 0,
            so_far: Tokens::default(),
            told_now: (Vec::new(), None),
            task_assignment: None,
            task_thread: None,
            task_resume: None,
            fresh_rollback: None,
            fresh_thread: false,
            sent_bytes: 0,
            measured: false,
            first_base: None,
            started_fresh: false,
            call_inputs: Vec::new(),
            opening_cache: None,
            opening_ephemeral_5m: None,
            opening_ephemeral_1h: None,
            init_tools_count: None,
            init_mcp_count: None,
            init_plugins_count: None,
            using_overage: None,
            overage_status: None,
            prefix_bytes: None,
            tool_shape: None,
            mcp_set_hash: None,
            opening_resumed: None,
            record_bytes: None,
            archive: None,
            outputs: None,
            wall_start: SystemTime::now(),
            wall_end: None,
            cli_version: None,
            limit: None,
            rate_limits: None,
            resume_lost: false,
            retry_fresh: false,
            retry: Arc::default(),
            compactions: 0,
            unknown_events: 0,
            first_unknown_event: None,
            cost_usd: None,
            native_compaction_expected: self.context_mode == context_policy::Mode::Off
                || self.compaction_window.is_some()
                || title.trim() == "/compact",
            assembly: None,
            decision: None,
            workbench_offered: false,
            optimization_telemetry: None,
            pending_task_validator: None,
        });
        if let Some(note) = self.awake_note.take() {
            self.jobs[id - 1].push_log(note);
        }
        Ok(id)
    }

    /// One agent turn. Read turns run in the repository with the agent's read-only setting and continue that
    /// agent's conversation; write turns start fresh in a private worktree from HEAD.
    pub fn launch_agent(&mut self, agent: Agent, write: bool, prompt: &str) -> Result<usize, String> {
        self.launch_agent_with_model(agent, write, prompt, None)
    }

    /// Register a finished worktree created by a closed-Ringo scheduled run so `/diff N` and `/apply N` can inspect
    /// and apply it in this shell without modifying the owner's folder automatically.
    pub fn register_closed_copy(
        &mut self,
        agent: Agent,
        title: &str,
        worktree: PathBuf,
        base: String,
        dir: PathBuf,
    ) -> Result<usize, String> {
        let id = self.new_job(Kind::Agent { agent, write: true }, title)?;
        // what `/commit` and `/pr` start their branch from
        let head_then = git(&self.repo, &["rev-parse", "--verify", "-q", &format!("{base}^")]).ok();
        let job = &mut self.jobs[id - 1];
        job.head_then = head_then;
        job.status = Status::Done;
        job.elapsed = Some(Duration::ZERO);
        job.counted = true;
        job.worktree = Some(worktree);
        job.base = Some(base);
        job.dir = dir;
        job.activity = "closed-Ringo run (ready for /diff or /apply)".into();
        Ok(id)
    }

    /// Launch a turn started by a schedule: clamped to `mode` (never `full`) and marked `scheduled` before command
    /// preparation so no `SecretBroker` or `--secret-socket` is ever created for it.
    pub fn launch_scheduled_agent(
        &mut self,
        agent: Agent,
        write: bool,
        prompt: &str,
        mode: Mode,
    ) -> Result<usize, String> {
        let saved = self.mode;
        self.mode = schedules::ScheduleMode::from_session(mode).to_session();
        let launched = self.launch_turn(agent, write, prompt, None, By::Scheduled);
        self.mode = saved;
        launched
    }

    /// One turn with an explicit model from a task assignment. The explicit model wins over the shell's /model choice;
    /// None keeps the ordinary precedence (the owner's /model, then the agent's own default). A model the agent does
    /// not take is refused here, before any job or model call.
    pub fn launch_agent_with_model(
        &mut self,
        agent: Agent,
        write: bool,
        prompt: &str,
        model: Option<&str>,
    ) -> Result<usize, String> {
        self.launch_turn(agent, write, prompt, model, By::Owner)
    }

    /// Launches a read-only `/plan` turn that may ask structured user questions (never edits or runs commands).
    pub fn launch_plan_turn(
        &mut self,
        agent: Agent,
        prompt: &str,
        owner_words: Option<String>,
    ) -> Result<usize, String> {
        let (mode, peers) = (
            std::mem::replace(&mut self.mode, Mode::Read),
            std::mem::take(&mut self.peers),
        );
        self.owner_words = owner_words;
        self.next_planning = true;
        let started = self.launch_agent(agent, false, prompt);
        self.next_planning = false;
        (self.mode, self.peers) = (mode, peers);
        started
    }

    /// Paths holding the open plan in Ringo's state (task-scoped when a task is selected).
    pub fn plan_paths(&self) -> Result<plan::PlanPaths, String> {
        match self.selected_task.as_deref() {
            Some(id) => Ok(plan::PlanPaths::in_dir(
                &self.task_store()?.task_dir(id).map_err(|e| e.to_string())?,
            )),
            None => Ok(plan::PlanPaths::in_dir(&self.dir)),
        }
    }

    /// Launches a turn building an approved plan using the session's current mode (never raising it).
    pub fn launch_plan_build(&mut self, agent: Agent, approved_text: &str) -> Result<usize, String> {
        if self.mode == Mode::Read {
            return Err("read mode: cannot build a plan without leaving read mode".into());
        }
        let prompt = plan::build_prompt(approved_text);
        self.owner_words = None;
        self.launch_agent(agent, !agent.spec().read, &prompt)
    }

    fn launch_turn(
        &mut self,
        agent: Agent,
        write: bool,
        prompt: &str,
        model: Option<&str>,
        by: By,
    ) -> Result<usize, String> {
        // `write` is a conversation of its own, and for a helper or follow-up no more than that: a helper works where
        // its asker does, and a follow-up works in the existing copy it continues.
        let (followup_from, mark_notes_sent) = match &by {
            By::FollowUp { from, mark_notes_sent } => (Some(*from), *mark_notes_sent),
            _ => (None, false),
        };
        if write && self.is_remote() {
            return Err("remote copies cannot be applied yet; use an in-place turn or /env local".into());
        }
        let copy = write && !matches!(by, By::Helper(_) | By::FollowUp { .. });
        let touches_copy = write && !matches!(by, By::Helper(_));
        // the owner's words are this launch's alone: one refused below never hands them to a later launch
        let owner_words = self.owner_words.take();
        let is_planning = std::mem::take(&mut self.next_planning);
        let owner_typed = owner_words.as_deref() == Some(prompt) && followup_from.is_none();
        let retry_names = self.retry_names.take();
        // A schedule's text is the owner's words. A helper or peer in a closed run is marked scheduled too, and its
        // prompt is an agent's.
        let schedules_text = matches!(by, By::Scheduled);
        if (matches!(by, By::Owner | By::Scheduled) && billing::typed_key(prompt))
            || owner_words.as_deref().is_some_and(billing::typed_key)
        {
            return Err(billing::NOT_SENT.into());
        }
        // a password manager could ask to be unlocked with nobody there, and a yes to a cost was given in the shell
        if self.scheduled_closed && billing::bills_key(&self.root, agent) {
            return Err(format!(
                "{} bills an API key, and that needs Ringo to be open",
                agent.name()
            ));
        }
        let key = billing::for_turn(&self.root, agent)?;
        if self.is_remote() && key.is_some() {
            return Err(
                "API-key billing is disabled on remote targets (Ringo never copies keys or tokens to containers or SSH hosts); sign into the agent on the remote target or turn off API-key billing"
                    .into(),
            );
        }
        if let Some(model) = model
            && let Some(problem) = routing::model_problem(agent, model)
        {
            return Err(problem);
        }
        if touches_copy && !self.git {
            return Err(format!(
                "@{}! edits in a private git worktree, so it needs a git project: start ringo inside one \
                                (or run git init here). @{} without ! works in any folder",
                agent.name(),
                agent.name()
            ));
        }
        if let Some(from) = followup_from {
            let prev = self.job(from)?;
            if let Some(next) = prev.continued_by {
                return Err(format!("#{from} continued as #{next}; use #{next}"));
            }
            if prev.running() {
                return Err(format!(
                    "#{from} is still running; wait for it to finish or /kill {from}"
                ));
            }
            let Some(wt) = prev.worktree.as_ref() else {
                return Err(format!("#{from} has no worktree to continue in"));
            };
            if !wt.is_dir() {
                return Err(format!("#{from}'s copy folder is gone ({})", wt.display()));
            }
            if prev.base.is_none() {
                return Err(format!("#{from} has no base commit"));
            }
        }
        let (name, spec) = (agent.name(), agent.spec());
        // Only a built-in agent that cannot ask is refused here: an agent the owner added runs with the arguments they
        // gave it, as it did before the adapter protocol.
        // Nor where the mode chosen here is the only one that counts.
        if self.mode == Mode::Ask
            && (self.firm_access || !spec.custom)
            && let Some(err) = spec.adapter.protocol().ask_mode_error(name)
        {
            return Err(err);
        }
        // Validate before creating a job or taking a snapshot. A failed attachment starts no model call.
        // Follow-up turns carry diff lines, notes, CI logs, or PR comments, so never scan them for `[image:...]`.
        let mut content = if followup_from.is_some() {
            serde_json::Value::String(prompt.to_string())
        } else {
            images::content(spec.adapter, prompt, prompt)?
        };
        // With the trial broker the turn runs through this process (the client holds no provider program or
        // credentials; see the Claude branch below), so the provider's own program need not be installed here.
        #[cfg(feature = "turnrun")]
        let brokered = self.trial_broker.is_some();
        #[cfg(not(feature = "turnrun"))]
        let brokered = false;
        if !brokered && !self.installed(agent) {
            return Err(format!(
                "{name} is not installed (no `{}` on PATH)",
                self.program(agent).display()
            ));
        }
        if !spec.read && !write {
            return Err(format!("{name} works only in its own copy of the folder: use @{name}!"));
        }
        if touches_copy && self.mode == Mode::Read {
            return Err(format!(
                "read mode: agents do not edit. /mode ask (or Shift-Tab) lets @{name}! edit its own copy"
            ));
        }
        if self.mode == Mode::Full && !self.has_full() {
            return Err(FULL_NEEDS_TOOL.into());
        }
        if !write && let Some(busy) = self.busy_for(agent) {
            return Err(format!(
                "busy: {name}'s #{busy} is working in this folder; one turn of each agent's at a time"
            ));
        }
        // A turn in the owner's folder edits it, unless in read mode; a write turn edits its own copy.
        let edits = touches_copy || self.mode != Mode::Read;
        // a specialist of the owner's: what makes it one, or no turn at all
        let (own, own_model, own_tools) = match own_file(spec)? {
            Some(file) => (Some(file.text), file.model, file.tools),
            None => (None, None, None),
        };
        // This turn's model: an assignment's explicit choice first, then the shell's /model (launch_agent_with_model).
        let chosen_model = model.map(str::to_string).or_else(|| self.models.get(&agent).cloned());
        if !write {
            let effective_model = chosen_model.clone().or(own_model.clone());
            if self
                .thread_models
                .get(&agent)
                .is_some_and(|previous| previous != &effective_model)
            {
                self.start_over(agent);
                self.windows.remove(&agent);
            }
            self.thread_models.insert(agent, effective_model);
        }
        let kind = Kind::Agent { agent, write };
        let (owners, mut going_on) = (matches!(by, By::Owner | By::Scheduled), None);
        // Peer questions and generated prompts can also use By::Owner. Only
        // text captured at the owner's input may open a path for this session.
        if owners
            && self.judges()
            && let Some(words) = owner_words.as_deref()
        {
            self.named.extend(workbench::sight::named_in(words));
        }
        let mut followup_wt: Option<PathBuf> = None;
        let id = match by {
            By::Owner => self.new_job(kind, prompt)?,
            By::Scheduled => {
                let id = self.new_job(kind, prompt)?;
                self.jobs[id - 1].scheduled = true;
                id
            }
            By::Handoff(from) => {
                let id = self.new_job(kind, prompt)?;
                self.jobs[id - 1].handoff_from = Some(from);
                id
            }
            By::Helper(wanted) => {
                let id = self.add_job(kind, prompt)?;
                if let Some(before) = wanted.after.map(|b| &self.jobs[b - 1]) {
                    let so_far = before.so_far;
                    going_on = before.task_thread.clone();
                    self.jobs[id - 1].so_far = so_far;
                }
                let job = &mut self.jobs[id - 1];
                job.helper = Some(Helper::new(wanted.after));
                job.asked_by = Some((wanted.asker, wanted.answer));
                id
            }
            By::FollowUp { from, .. } => {
                let prev_title = self.jobs[from - 1].title.clone();
                let prev_title_full = self.jobs[from - 1].title_full.clone();
                let id = self.new_job(kind, &prev_title_full)?;
                let prev = &self.jobs[from - 1];
                going_on = prev.task_thread.clone().or_else(|| prev.task_resume.clone());
                followup_wt = prev.worktree.clone();
                let so_far = prev.so_far;
                let job = &mut self.jobs[id - 1];
                job.title = prev_title;
                job.title_full = prev_title_full;
                job.so_far = so_far;
                // Keep `worktree` on `from` until `spawn()` succeeds so early failures never leave two owners.
                job.continued_from = Some(from);
                id
            }
        };
        self.jobs[id - 1].planning = is_planning;
        let dir = self.jobs[id - 1].dir.clone();
        if let Err(e) = state_file::replace(
            &dir.join("prompt.txt"),
            ringo_safety::secrets::without_secrets(prompt).as_bytes(),
        ) {
            self.record_diagnostic(
                "job-prompt",
                format!("could not write {}: {e}", dir.join("prompt.txt").display()),
            );
        }
        if let Some(own) = &own
            && let Err(e) = state_file::replace(&dir.join("agent.md"), own)
        {
            let e = format!("{name}'s instructions could not be kept for its turn: {e}");
            self.end(id, Status::Failed(e.clone()));
            return Err(e);
        }
        let cwd = if copy {
            // The copy starts from the folder as it is now, uncommitted changes included, so its change applies
            // back onto it.
            let wt = dir.join("wt");
            let head = self
                .snapshot_store
                .run_git(&["rev-parse", "--verify", "-q", "HEAD"])
                .ok();
            let base = self
                .snapshot(&dir.join("index"))
                .and_then(|tree| {
                    self.commit(
                        &tree,
                        head.as_deref(),
                        &format!("ringo job {id}: the folder as it began"),
                    )
                })
                .and_then(|base| {
                    self.snapshot_store
                        .run_git(&["worktree", "add", "--detach", &wt.to_string_lossy(), &base])
                        .map(|_| base)
                });
            let base = match base {
                Ok(base) => base,
                Err(e) => {
                    self.end(id, Status::Failed(e.clone()));
                    return Err(e);
                }
            };
            let job = &mut self.jobs[id - 1];
            job.worktree = Some(wt.clone());
            job.base = Some(base);
            job.head_then = head;
            job.push_log(format!("its own copy of this folder as it is now (/show {id}: where)"));
            wt
        } else {
            // a helper's edits are among those of the turn it helps
            if edits && !write && self.undoable() {
                // Kept for /undo; a turn whose before cannot be taken still runs, without an undo. Taken anew even
                // right behind another turn: an /undo or an edit of yours in between belongs to neither.
                if self.git {
                    self.jobs[id - 1].head_then = self
                        .snapshot_store
                        .run_git(&["rev-parse", "--verify", "-q", "HEAD"])
                        .ok();
                }
                match self.snapshot(&dir.join("index")) {
                    Ok(tree) => self.jobs[id - 1].before = Some(tree),
                    Err(e) => self.jobs[id - 1].push_log(format!("no /undo for this turn: {e}")),
                }
            }
            if let Some(from) = followup_from {
                self.jobs[id - 1].push_log(format!("continuing #{from} in its copy (/show {id}: where)"));
            }
            followup_wt.clone().or_else(|| self.copy_of(id)).unwrap_or_else(|| {
                if self.is_remote() {
                    PathBuf::from(self.runner().target().root_str())
                } else {
                    self.repo.clone()
                }
            })
        };
        let mut resume = if write {
            going_on
        } else {
            self.threads.get(&agent).cloned()
        };
        let mut sent = prompt.to_string();
        // put back if the turn never starts: what the handoff took as heard, and the turns before a restart it took as told
        let (heard, untold) = (self.heard.get(&agent).cloned(), self.told.get(&agent).cloned());
        // A peer brief must not activate account connectors via keywords.
        let connectors = owners
            && prompt.trim() != "/compact"
            && (self.wants_connectors(prompt)
                || (!write && self.paused_connectors.is_empty() && self.reached(agent, id)));
        // The servers of `/mcp` that the owner's own line names, or a schedule's. Not in read mode: Ringo cannot tell what
        // a server's tool does.
        let line = match schedules_text {
            true => Some(prompt),
            false => owner_words.as_deref().or(retry_names.as_deref()),
        };
        let mut servers = if self.is_remote() {
            Vec::new()
        } else {
            match line.filter(|l| l.trim() != "/compact" && self.mode != Mode::Read) {
                Some(line) => mcp_list::for_turn(&self.root, &self.repo, &self.paused_connectors, agent, line),
                None => Vec::new(),
            }
        };
        if !matches!(
            spec.adapter,
            Adapter::Claude | Adapter::Codex | Adapter::Acp | Adapter::Grok
        ) {
            for (server, _) in servers.drain(..) {
                self.jobs[id - 1].push_log(format!(
                    "@{name} takes no MCP server from Ringo: it goes without {server}"
                ));
            }
        }
        if self.scheduled_closed {
            // nobody is there to unlock a password manager
            servers.retain(|(server, spec)| {
                if !spec.secrets.is_empty() {
                    self.jobs[id - 1].push_log(format!(
                        "this turn goes without {server}: its secret is read only while Ringo is open"
                    ));
                }
                spec.secrets.is_empty()
            });
        }
        if let Some(line) = line {
            for server in mcp_list::waiting(&self.root, &self.repo, line) {
                self.jobs[id - 1].push_log(format!(
                    "this turn goes without {server}, which this project suggests: /mcp on {server} shows what it would start"
                ));
            }
        }
        for (server, spec) in &servers {
            self.jobs[id - 1].push_log(format!("this turn has the MCP server {server}"));
            for (var, from) in &spec.secrets {
                self.jobs[id - 1].push_log(format!("{server} gets {var} from {from} when it starts"));
            }
            for var in spec.env.iter().filter(|v| std::env::var_os(v).is_none()) {
                self.jobs[id - 1].push_log(format!(
                    "{server} goes without {var}: it is not set where Ringo was started"
                ));
            }
        }
        mcp_list::through_ringo(&mut servers, &self.asker, &self.root);
        let job = &mut self.jobs[id - 1];
        job.servers = servers.iter().map(|(server, _)| server.clone()).collect();
        job.billed = key.as_ref().map(|k| k.account);
        // the bytes of Ringo's records inside `sent` (the handoff record, the turns before a restart): the report's
        // anchor/record component
        let mut record_bytes = 0usize;
        if !write {
            self.jobs[id - 1].lane = self.separate.then_some(agent);
            self.owner_words = owner_words;
            if prompt.trim() != "/compact"
                && let Some((text, note, body)) = self.handoff(id, agent, &mut resume, prompt)
            {
                sent = text;
                record_bytes += body;
                self.jobs[id - 1].push_log(note);
            }
            self.owner_words = None; // the handoff took them; a /compact has none
            if resume.is_some() && !self.is_remote() {
                // a conversation that goes on may still go back to the file its start was told of
                self.jobs[id - 1].outputs = self.outputs_told(agent, id);
            }
            // the turns before a /restart that this agent had not heard, once, ahead of anything since
            if prompt.trim() != "/compact"
                && let Some(before) = self.told.remove(&agent)
            {
                let rest = if sent == prompt {
                    format!("{}:\n{prompt}", self.jobs[id - 1].message_heading())
                } else {
                    sent
                };
                sent = format!(
                    "Before Ringo restarted, other turns were taken in this conversation. Ringo's record of \
                                them (the owner's words are exact; the replies and steps are the agents' own account and \
                                can be wrong; the files here are the truth):\n\n{}\n\n{rest}",
                    before.trim_end()
                );
                record_bytes += before.trim_end().len();
                self.jobs[id - 1].push_log(format!(
                    "told {} the turns before the restart (about {} tokens)",
                    agent.name(),
                    fmt_k(before.len() as u64 / 4)
                ));
            }
            if prompt.trim() != "/compact" && self.fork_notice.remove(&agent) {
                sent = format!("{}\n\n{sent}", fork::FORK_FILES_NOTICE);
                record_bytes += fork::FORK_FILES_NOTICE.len();
                self.jobs[id - 1].had_fork_notice = true;
            }
        }
        // a helper has its task from the turn it helps, not from the task list
        let selected = if prompt.trim() != "/compact" && (copy || !write) {
            match self.selected_task() {
                Ok(task) => task,
                Err(why) => {
                    // Selected-task state is required before dispatch. Roll back the optimistic generic-handoff
                    // markers and fail the job, so it is not left Running and no model call was made.
                    self.roll_back_turn(id, agent, heard.clone(), untold.clone());
                    self.end(id, Status::Failed(why.clone()));
                    return Err(why);
                }
            }
        } else {
            None
        };
        // The resumed conversation is known even for the provider's exact /compact control command.
        self.jobs[id - 1].task_resume = resume.clone();
        let mut staged_assignment = None;
        let mut track_b_task = None;
        // Where Track B's reference block goes: ahead of the assignment and the rest, after the turn policy's
        // instruction once that is put in front.
        let mut reference_at = 0;
        if let Some(task) = selected {
            if let Some(seen) = self.jobs[id - 1].decision.as_mut() {
                seen.task = Some((task.id.clone(), task.revision));
            }
            // A conversation the provider compacted since its last complete assignment gets a complete one again
            // (its cursors were removed on disk too; this holds even if that removal failed).
            let baseline = resume
                .as_deref()
                .filter(|thread| !self.compacted_threads.contains(&(agent, thread.to_string())));
            let prepared = task_assignment::AssignmentStore::new(&self.root, &task.repository).and_then(|store| {
                store
                    .stage(&task, name, baseline, task_assignment::ContextPolicy::bounded())
                    .map(|draft| (store, draft))
            });
            let track_b = self.gateway_orchestrator || self.tools_mcp;
            let mut track_b_scope = None;
            match prepared {
                Ok((store, draft)) => {
                    // Track B (opt-in) binds its evidence and tools to the assignment this turn delivers, or to the one
                    // the resumed thread acknowledged, and to the evidence that assignment grants. Unknown: neither runs.
                    if track_b {
                        let scope = match &draft {
                            Some(draft) => Ok(Some((
                                draft.prepared().manifest.assignment_id.clone(),
                                draft.evidence_grant(),
                            ))),
                            None => store
                                .acknowledged(&task, name, baseline.unwrap_or_default())
                                .and_then(|id| {
                                    let Some(id) = id else { return Ok(None) };
                                    Ok(store.allowed_evidence(&task, &id)?.map(|grant| (id, grant)))
                                }),
                        };
                        match scope {
                            Ok(scope) => track_b_scope = scope,
                            Err(why) => self.jobs[id - 1].push_log(format!(
                                "task evidence and MCP disabled: assignment grant unavailable ({why})"
                            )),
                        }
                    }
                    if let Some(draft) = draft {
                        let prepared = draft.prepared().clone();
                        let kind = match prepared.manifest.kind {
                            task_assignment::AssignmentKind::Full => "full assignment",
                            task_assignment::AssignmentKind::Delta => "assignment delta",
                        };
                        self.jobs[id - 1].push_log(format!(
                            "prepared {} {} for task {} at revision {}",
                            kind, prepared.manifest.assignment_id, task.id, task.revision
                        ));
                        sent = format!("{}\n\n{sent}", prepared.text);
                        self.jobs[id - 1].task_assignment = Some(prepared);
                        // Only the thread this turn resumed may later stand in for an unobserved thread id.
                        self.jobs[id - 1].task_resume = resume.clone();
                        staged_assignment = Some((store, draft));
                    }
                }
                Err(why) => {
                    let why = why.to_string();
                    // Assignment state is required once a task is selected. Fail before dispatch and roll back the
                    // optimistic generic-handoff markers too; no cursor has advanced and no model call was made.
                    self.roll_back_turn(id, agent, heard.clone(), untold.clone());
                    self.end(id, Status::Failed(why.clone()));
                    return Err(why);
                }
            }
            // Track B (opt-in) runs after the assignment is published, below, so this turn's own evidence is readable.
            if track_b {
                track_b_task = Some((task, track_b_scope));
            }
        }
        // The connectors load for a message that names one, and for the conversation's turn after one that called one
        // (an @agent! turn starts fresh, so it does not continue one) ("and mine?"
        // after a ClickUp question): without them that follow-up searched Ringo's own logs for the earlier answer,
        // 104k tokens and three minutes, and said the data was a day old. Claude's load outside read mode, Codex's in
        // every mode.
        if connectors {
            let proto = spec.adapter.protocol();
            self.jobs[id - 1].connectors = proto.connectors_enabled(self.mode);
            if let Some(note) = proto.connector_note(self.mode) {
                sent.push_str(note);
            }
        }
        let ws_ctx = (prompt.trim() != "/compact")
            .then(|| self.workspace.as_ref().map(|ws| ws.prompt_context()))
            .flatten()
            .filter(|s| !s.trim().is_empty());
        // Claude and Codex carry active `/env use` workspace context inside their cached system/developer prefix
        // (falling back to the user message only if Codex has user-defined `developer_instructions` and no specialist).
        let ws_in_prefix = ws_ctx.is_some()
            && (spec.adapter == Adapter::Claude
                || (spec.adapter == Adapter::Codex
                    && (own.is_some() || !self.codex_sets(agent, "developer_instructions"))));
        if !ws_in_prefix && let Some(ctx) = &ws_ctx {
            sent.push_str(ctx);
        }
        if prompt.trim() != "/compact" && !self.turn_policy.instruction.is_empty() {
            sent = format!("{}\n\n{sent}", self.turn_policy.instruction);
            reference_at += self.turn_policy.instruction.len() + 2;
        }
        // The text is complete: account for it exactly, and hold it to the owner's opt-in ceiling before any model
        // call. Nothing below changes `sent` but Track B's optional reference block (opt-in), which is admitted only
        // within the same ceiling and accounted for again.
        let mut assembly = Assembly {
            assignment: self.jobs[id - 1]
                .task_assignment
                .as_ref()
                .map(|p| (p.text.len(), p.manifest.kind)),
            record: record_bytes,
            message: prompt.len(),
            total: sent.len(),
            resumed: resume.is_some(),
        };
        let report = assembly.report(self.prompt_ceiling);
        if self.dev_mode {
            self.jobs[id - 1].push_log(assembly.line());
        }
        self.jobs[id - 1].assembly = Some(report);
        if let Some(why) = assembly.refusal(self.prompt_ceiling, self.prompt_ceiling_error.as_deref()) {
            // Refused before dispatch, never clipped: the generic-handoff markers and a fresh start's replaced
            // conversation go back, no cursor advanced (a prepared assignment is not an acknowledged one), and no
            // model call was made.
            self.roll_back_turn(id, agent, heard.clone(), untold.clone());
            self.jobs[id - 1].task_assignment = None;
            self.end(id, Status::Failed(why.clone()));
            return Err(why);
        }
        if let Some((store, draft)) = staged_assignment
            && let Err(why) = store.publish(draft)
        {
            let why = why.to_string();
            self.roll_back_turn(id, agent, heard.clone(), untold.clone());
            self.jobs[id - 1].task_assignment = None;
            self.end(id, Status::Failed(why.clone()));
            return Err(why);
        }
        if let Some((task, scope)) = track_b_task {
            let room = self.prompt_ceiling.map(|max| max.saturating_sub(sent.len()));
            if let Some(block) = self.track_b_task_turn(id, agent, name, &task, scope, resume.as_deref(), prompt, room)
            {
                sent.insert_str(reference_at, &block);
                assembly.total = sent.len();
                self.jobs[id - 1].assembly = Some(assembly.report(self.prompt_ceiling));
            }
        }
        // Keep the validated image blocks, with the handoff added to the text alone.
        if let Some(blocks) = content.as_array_mut() {
            blocks[0]["text"] = sent.clone().into();
        } else {
            content = sent.clone().into();
        }
        // `sent` is what the agent gets; the owner's message (`prompt`) stays the job's title, prompt.txt and what
        // decides the turn's settings
        if !write && prompt.trim() != "/compact" {
            let job = &mut self.jobs[id - 1];
            job.fresh_thread = resume.is_none();
            job.sent_bytes = sent.len() as u64;
        }
        if key.is_some()
            && let Some(thread) = resume.clone()
        {
            let no_total = match spec.adapter {
                Adapter::Claude => !self.cost_so_far.contains_key(&(agent, thread)),
                _ if write => self.jobs[id - 1].so_far.total() == 0,
                _ => !self.usage_so_far.contains_key(&(agent, thread)),
            };
            if no_total {
                self.jobs[id - 1].push_log(
                    "Ringo kept no total for this conversation, so what /billing counts for this turn may include \
                     earlier turns"
                        .into(),
                );
            }
        }
        let acp_prompt = matches!(spec.adapter, Adapter::Acp | Adapter::Agy | Adapter::Grok).then(|| sent.clone());
        let agent_command::PreparedCommand {
            cmd,
            style,
            input,
            turn,
            warm_payload,
            agy,
            grok,
            asks,
        } = match self.prepare_agent_command(agent_command::CommandRequest {
            agent,
            id,
            write,
            edits,
            connectors,
            prompt,
            cwd: &cwd,
            dir: &dir,
            resume: resume.as_deref(),
            chosen_model: chosen_model.as_deref(),
            content,
            own,
            own_model,
            own_tools,
            ws_ctx: ws_ctx.as_deref(),
            ws_in_prefix,
            raw_owner_turn: raw_owner_turn(owner_typed, write, resume.as_deref(), &sent, prompt),
            sent,
            servers: &servers,
            key: key.as_ref(),
        }) {
            Ok(prepared) => prepared,
            Err(why) => {
                self.roll_back_turn(id, agent, heard, untold);
                self.end(id, Status::Failed(why.clone()));
                return Err(why);
            }
        };
        // Codex: a turn whose tier names no effort sends the thread's own (see `limits::codex_default_effort`)
        let effort_default = turn
            .as_ref()
            .is_some_and(|t| t["params"].get("effort").is_none())
            .then(|| {
                let (home, chosen) = (self.codex_home_of(agent).to_path_buf(), chosen_model.clone());
                move |model: Option<&str>| limits::codex_default_effort(&home, model.or(chosen.as_deref()))
            });
        let mut parser = Parser::new(style).billing_key(key.as_ref().map(billing::Key::claude_source));
        parser.capture_commands = self.select_record;
        parser.show_output = self.show_output;
        parser.asks = asks;
        if let Some(prompt) = acp_prompt.filter(|_| style == Style::Acp) {
            parser = parser
                .with_acp(
                    cwd.to_string_lossy().into_owned(),
                    prompt,
                    mcp_list::acp_servers(&servers),
                    resume.clone(),
                )
                .with_agy(agy)
                .with_grok(grok)
                .on_model(chosen_model.clone())
                .telling_unasked(self.firm_access && self.mode == Mode::Ask);
        }
        let parser = match turn {
            Some(turn) => parser.with_turn(turn),
            None => parser,
        };
        let parser = match effort_default {
            Some(default) => parser.with_effort_default(default),
            None => parser,
        }
        .with_questions(self.jobs[id - 1].questions_enabled)
        .with_codex_approvals(self.jobs[id - 1].codex_asks)
        .resuming(resume.is_some());
        if let Some(note) = self.warm_notes.remove(&agent) {
            self.jobs[id - 1].push_log(note);
        }
        #[cfg(feature = "turnrun")]
        let broker_active = self.trial_broker.is_some();
        #[cfg(not(feature = "turnrun"))]
        let broker_active = false;
        // A turn that can ask another agent stays cold: its ask server writes into its own job's folder, which a
        // process kept for the next turn would go on using (`take_asks` reads only running jobs' folders).
        // A turn that mounts Track B's `ringo_tools` (opt-in) stays cold too: a warmed process keeps its original MCP
        // configuration, and the task grant and usage log it is bound to are this turn's.
        // One that bills a key stays cold: its `--max-budget-usd` is for what one process spends, and no process that
        // holds the key is to outlive its turn.
        let warm_eligible = !self.is_remote()
            && !write
            && key.is_none()
            && !broker_active
            && !self.jobs[id - 1].can_ask
            && !self.jobs[id - 1]
                .optimization_telemetry
                .as_ref()
                .is_some_and(|t| t.mcp_mounted)
            && warm::enabled()
            && spec.adapter.capabilities().supports_warm_pool;
        if let Some(seen) = self.jobs[id - 1].decision.as_mut() {
            seen.requested = Some(if resume.is_some() {
                context_policy::Action::Resume
            } else {
                context_policy::Action::Fresh
            });
        }
        let cmd = if !self.is_remote()
            && self.mode != Mode::Full
            && !matches!(spec.adapter, Adapter::Local)
            && workbench::cage::agent_sandbox_enabled()
        {
            let access = self.access(id);
            let provider_rw = provider_rw_paths(spec, &self.home);
            workbench::cage::wrap_agent_command(cmd, &cwd, &dir, &access, &provider_rw)
        } else {
            cmd
        };
        let launched = if warm_eligible && let Some(init_stdin) = input.clone() {
            let key = warm::WarmKey {
                agent,
                launch: warm::launch_fingerprint(&cmd),
            };
            // what a kept process is sent instead of starting: Codex the thread request (its turn/start follows);
            // Claude the message, only for the conversation it holds
            let reuse = match spec.adapter {
                Adapter::Codex => warm_payload.map(|payload| (None, payload)),
                Adapter::Claude => resume.clone().map(|session| (Some(session), init_stdin.clone())),
                _ => None,
            };
            self.spawn_warm(id, key, reuse, cmd, parser, init_stdin)
        } else {
            // This turn goes on with the agent's conversation in a process of its own, so a kept process holding that
            // conversation is out of date from here on. A write turn starts a conversation of its own.
            if !write && let Some(note) = self.warm.recycle(agent, "this turn runs in its own process") {
                self.jobs[id - 1].push_log(note);
            }
            let spawn_cmd = if self.is_remote() {
                let spec = runner::CommandSpec::from_std_command(&cmd, Some(cwd.to_string_lossy().into_owned()), true);
                match self.runner().build_command(&spec, true) {
                    Ok(wrapped) => wrapped,
                    Err(why) => {
                        self.roll_back_turn(id, agent, heard, untold);
                        self.end(id, Status::Failed(why.clone()));
                        return Err(why);
                    }
                }
            } else {
                cmd
            };
            self.spawn(id, spawn_cmd, parser, input, None)
        };
        if let Err(e) = launched {
            // the agent never got this turn's handoff, so its next turn is told those turns again
            self.roll_back_turn(id, agent, heard, untold);
            return Err(e);
        }
        self.count_started(id);
        if let Some(from) = followup_from {
            // Ownership of the copy transfers to the new follow-up job only after spawn succeeds so COPIES, /quit,
            // overlaps, /drop, and resume.json never see two active owners for one worktree.
            let (wt, base, head_then, mut applied, touched, branch, commit_sha, pushed_remote, pr, mut notes) = {
                let prev = &mut self.jobs[from - 1];
                prev.continued_by = Some(id);
                (
                    prev.worktree.take(),
                    prev.base.clone(),
                    prev.head_then.clone(),
                    prev.applied.clone(),
                    prev.touched.clone(),
                    prev.branch.clone(),
                    prev.commit_sha.clone(),
                    prev.pushed_remote.clone(),
                    prev.pr.clone(),
                    prev.notes.clone(),
                )
            };
            applied.reopen_for_followup();
            if mark_notes_sent {
                for note in &mut notes {
                    note.sent = true;
                }
            }
            let dir_new = {
                let job = &mut self.jobs[id - 1];
                job.worktree = wt;
                job.base = base;
                job.head_then = head_then;
                job.applied = applied;
                job.touched = touched;
                job.branch = branch;
                job.commit_sha = commit_sha;
                job.pushed_remote = pushed_remote;
                job.pr = pr;
                job.notes = notes.clone();
                job.dir.clone()
            };
            if let Err(e) = copy_patch::save_notes(&dir_new, &notes) {
                self.record_diagnostic("notes", format!("could not save {}: {e}", dir_new.display()));
            }
        }
        // A turn that starts can still fail before its agent reads a word (`end_with` gives these back then).
        let before = heard.unwrap_or_default();
        let added = self
            .heard
            .get(&agent)
            .map_or(Vec::new(), |now| now.difference(&before).copied().collect());
        self.jobs[id - 1].told_now = (added, untold.filter(|_| !self.told.contains_key(&agent)));
        Ok(id)
    }

    /// A Ringo pipeline (`ringo.py ARGS`), its trace followed for calls and tokens. The pipeline's own arguments
    /// and environment are passed unchanged.
    pub fn launch_ringo(&mut self, title: &str, args: Vec<OsString>, trace: PathBuf) -> Result<usize, String> {
        let command = args
            .first()
            .map(|a| a.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.launch_ringo_as(&command, title, args, trace, None)
    }

    /// Counts a job that has started and bills a key, until its cost is recorded.
    fn count_started(&mut self, id: usize) {
        let Some(account) = self.jobs[id - 1].billed else {
            return;
        };
        let turn = self.jobs[id - 1].dir.display().to_string();
        if let Err(why) = billing::turn_started(&self.root, account, &turn) {
            self.jobs[id - 1].push_log(format!("this turn is not counted in /billing: {why}"));
        }
    }

    fn launch_ringo_as(
        &mut self,
        command: &str,
        title: &str,
        args: Vec<OsString>,
        trace: PathBuf,
        key: Option<billing::Key>,
    ) -> Result<usize, String> {
        let backend = args.iter().skip_while(|a| *a != "--backend").nth(1);
        if let (None, Some(backend)) = (&key, backend) {
            billing::on_the_plan(&backend.to_string_lossy())?;
        }
        let id = self.new_job(
            Kind::Ringo {
                command: command.into(),
            },
            title,
        )?;
        let prefix = self
            .pipeline
            .clone()
            .unwrap_or_else(|| vec![python(), self.ringo_home.join("ringo.py").into()]);
        let mut cmd = Command::new(&prefix[0]);
        cmd.args(&prefix[1..]).args(args).current_dir(&self.repo);
        if let Some((var, value)) = key.as_ref().and_then(billing::Key::give_review) {
            cmd.env(var, value);
        }
        self.jobs[id - 1].billed = key.as_ref().map(|k| k.account);
        self.spawn(id, cmd, Parser::new(Style::Trace), None, Some(trace))?;
        self.count_started(id);
        Ok(id)
    }

    /// `/review` of an agent's write job: its change becomes an unreferenced commit on the job's base (no hooks,
    /// no branch), reviewed by Ringo on `backend` with the task as the change description.
    pub fn review_job(&mut self, of: usize, backend: &str) -> Result<usize, String> {
        let job = self.job(of)?;
        if job.status != Status::Done {
            return Err(format!("#{of} has not finished"));
        }
        // A copy's change against where it began; a turn in this folder's, from its before and after.
        let (wt, base, head) = match (
            job.worktree.clone(),
            job.base.clone(),
            job.before.clone(),
            job.after.clone(),
        ) {
            (Some(wt), Some(base), ..) => {
                git(&wt, &["add", "-A"])?;
                let tree = git(&wt, &["write-tree"])?;
                let head = self.commit(&tree, Some(&base), &format!("ringo job {of}"))?;
                (wt, base, head)
            }
            // Outside a git project the trees are in Ringo's undo store, and the review reads only git objects
            // (ls-tree, cat-file, diff), so it reads them from there.
            (_, _, Some(before), Some(after)) if !job.changed.is_empty() => {
                let base = self.commit(&before, None, &format!("ringo job {of}: before"))?;
                let head = self.commit(&after, Some(&base), &format!("ringo job {of}"))?;
                (self.snapshot_store.review_repo_dir(), base, head)
            }
            _ => return Err(format!("#{of} changed no files to review")),
        };
        let job = self.job(of)?;
        let prompt = job.title_full.clone(); // the task with every line sent while it worked
        let author_adapter = match job.kind {
            Kind::Agent { agent, .. } => Some(agent.spec().adapter),
            _ => None,
        };
        let guard = guardrails::Guardrails::load(&self.repo)?;
        let mut effective_backend = backend.to_string();
        let mut pr_body = format!("The task given to the agent:\n\n{prompt}\n");
        if let Some(g) = &guard {
            if g.cross_family_review
                && let Some(adapter) = author_adapter
            {
                let available = |b: &str| {
                    let agent_name = if b.contains("claude") {
                        "claude"
                    } else if b.contains("codex") {
                        "codex"
                    } else {
                        b
                    };
                    Agent::from_name(agent_name).is_some_and(|a| self.installed(a))
                };
                if let Some((alt, reason)) = guardrails::cross_family_backend(adapter, backend, available) {
                    effective_backend = alt.to_string();
                    pr_body.push_str(&format!("\nNote: routed via {reason}.\n"));
                }
            }
            if g.flag_sandbagging_diffs
                && let Ok(diff_text) = git(&wt, &["diff", "--no-color", &base, &head])
            {
                let flags = g.check_diff_sandbagging(&diff_text);
                if !flags.is_empty() {
                    pr_body.push_str("\nGuardrail static diff flags (verify these explicitly):\n");
                    for f in flags {
                        pr_body.push_str(&format!("- {f}\n"));
                    }
                }
            }
        }
        let review = billing::for_review(&self.root, &effective_backend)?;
        let dir = self.next_dir()?;
        let pr = dir.join("pr.txt");
        state_file::replace(&pr, ringo_safety::secrets::without_secrets(&pr_body).as_bytes())
            .map_err(|e| e.to_string())?;
        let args = self.review_args(&wt, &base, &head, &dir, Some(&pr), &review.backend);
        self.launch_ringo_as(
            "review",
            &format!("review of #{of}"),
            args,
            dir.join("trace"),
            review.key,
        )
    }

    /// The folder the next job will use.
    fn next_dir(&self) -> Result<PathBuf, String> {
        let dir = self.dir.join("jobs").join((self.jobs.len() + 1).to_string());
        private_dir(&dir)?;
        Ok(dir)
    }

    /// `/review BASE [HEAD]` of the owner's repository.
    pub fn review_repo(&mut self, base: &str, head: &str) -> Result<usize, String> {
        if !self.git {
            return Err("/review BASE [HEAD] reviews a git project's commits: start ringo inside one".into());
        }
        let review = billing::for_review(&self.root, &self.backend)?;
        let dir = self.next_dir()?;
        let args = self.review_args(&self.repo, base, head, &dir, None, &review.backend);
        self.launch_ringo_as(
            "review",
            &format!("review {base}..{head}"),
            args,
            dir.join("trace"),
            review.key,
        )
    }

    /// The review context mode the owner opted into with RINGO_REVIEW_CONTEXT_MODE, if it names one; otherwise
    /// `ringo review` keeps its own default (`auto`).
    fn review_context_mode(override_val: Option<&str>) -> Option<&str> {
        override_val
            .map(str::trim)
            .filter(|m| crate::rt::context::MODES.contains(m))
    }

    fn review_args(
        &self,
        repo: &Path,
        base: &str,
        head: &str,
        dir: &Path,
        pr: Option<&Path>,
        backend: &str,
    ) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec!["review".into(), "--repo".into(), repo.into()];
        args.extend(["--base", base, "--head", head, "--backend", backend, "--timeout", "180"].map(Into::into));
        let env_mode = std::env::var("RINGO_REVIEW_CONTEXT_MODE").ok();
        if let Some(mode) = Self::review_context_mode(env_mode.as_deref()) {
            args.extend(["--context-mode", mode].map(Into::into));
        }
        if let Some(pr) = pr {
            args.extend(["--pr-text".into(), pr.into()]);
        }
        args.extend([
            "--trace".into(),
            dir.join("trace").into(),
            "--out".into(),
            dir.join("reply.md").into(),
        ]);
        args
    }

    /// `/design TEXT`: Ringo's one-call design pipeline on the brief.
    pub fn design(&mut self, brief: &str) -> Result<usize, String> {
        let dir = self.next_dir()?;
        state_file::replace(
            &dir.join("brief.md"),
            ringo_safety::secrets::without_secrets(brief).as_bytes(),
        )
        .map_err(|e| e.to_string())?;
        let mut args: Vec<OsString> = vec!["design".into(), "--input".into(), dir.join("brief.md").into()];
        args.extend(["--backend", &self.backend, "--timeout", "180"].map(Into::into));
        args.extend([
            "--trace".into(),
            dir.join("trace").into(),
            "--out".into(),
            dir.join("reply.md").into(),
        ]);
        self.launch_ringo(brief, args, dir.join("trace"))
    }

    /// A plain line: one tool-free model call through Ringo's design pipeline with the ask plan (plans/ask.json),
    /// the cheapest way to ask anything. The material is the last few questions and answers of this conversation,
    /// then the question: no agent scaffolding, no tools, no files, so a question costs a few thousand tokens where
    /// an agent turn costs 17,000 before it starts. A line that is a task (files to change, review or read, or live
    /// sources) is answered with one `ROUTE: <route>` line, which `pump` hands to the shell to start.
    pub fn ask(&mut self, question: &str) -> Result<usize, String> {
        if images::has_images(question) {
            return Err("send images to @claude or @codex on a plain line".into());
        }
        const KEEP: usize = 4; // earlier exchanges carried as context
        const ROOM: usize = 12_000; // characters of them at most, the newest kept first
        let mut earlier: Vec<String> = Vec::new();
        let mut used = 0;
        let asked = self.jobs[self.start - 1..]
            .iter()
            .rev() // since /clear: an earlier answer is not this conversation's
            .filter(|j| matches!(&j.kind, Kind::Ringo { command } if command == "ask") && j.status == Status::Done)
            .map(|j| (j, j.reply()))
            .filter(|(_, reply)| !reply.trim_start().starts_with("ROUTE:"));
        for (job, reply) in asked {
            let text = format!("Question: {}\n\nAnswer:\n{}\n", job.title_full, reply.trim());
            if earlier.len() == KEEP || used + text.len() > ROOM {
                break;
            }
            used += text.len();
            earlier.push(text);
        }
        earlier.reverse();
        let mut material = String::new();
        if !earlier.is_empty() {
            material.push_str("Earlier in this conversation:\n\n");
            material.push_str(&earlier.join("\n"));
            material.push_str("\n---\n\n");
        }
        material.push_str(&format!("Question: {question}\n"));
        let dir = self.next_dir()?;
        state_file::replace(
            &dir.join("ask.md"),
            ringo_safety::secrets::without_secrets(&material).as_bytes(),
        )
        .map_err(|e| e.to_string())?;
        let mut args: Vec<OsString> = vec![
            "design".into(),
            "--pipeline".into(),
            self.ringo_home.join("plans/ask.json").into(),
            "--input".into(),
            dir.join("ask.md").into(),
        ];
        args.extend(["--backend", &self.backend, "--timeout", "180"].map(Into::into));
        args.extend([
            "--trace".into(),
            dir.join("trace").into(),
            "--out".into(),
            dir.join("reply.md").into(),
        ]);
        let id = self.launch_ringo_as("ask", question, args, dir.join("trace"), None)?;
        Ok(id)
    }

    /// `/research TOPIC`: Ringo's research role: one search call, sources fetched and every quote checked in code,
    /// one write call citing only verified evidence (at most two calls). Pictures in the line go along as files.
    pub fn research(&mut self, topic: &str) -> Result<usize, String> {
        let (words, pictures) = images::split(topic);
        self.research_with(&words, &pictures)
    }

    /// `research` about `files` too: pictures, PDFs, documents and text, which shape the question and are never cited.
    pub fn research_with(&mut self, topic: &str, files: &[PathBuf]) -> Result<usize, String> {
        let topic = match topic.trim() {
            "" if files.is_empty() => return Err("say what to look up, or attach a file".into()),
            "" => "Find out what the attached files show, and check what they say against primary sources.",
            _ => topic,
        };
        let dir = self.next_dir()?;
        state_file::replace(
            &dir.join("brief.md"),
            ringo_safety::secrets::without_secrets(topic).as_bytes(),
        )
        .map_err(|e| e.to_string())?;
        let mut args: Vec<OsString> = vec!["research".into(), "--input".into(), dir.join("brief.md").into()];
        args.extend(["--backend", &self.backend].map(Into::into));
        for file in files {
            args.extend(["--attach".into(), file.into()]);
        }
        args.extend([
            "--trace".into(),
            dir.join("trace").into(),
            "--out".into(),
            dir.join("reply.md").into(),
        ]);
        self.launch_ringo(topic, args, dir.join("trace"))
    }

    /// `/work SPEC`: Ringo's checked work loop on a task spec.
    pub fn work(&mut self, spec: &Path) -> Result<usize, String> {
        let dir = self.next_dir()?;
        let args = vec![
            "work".into(),
            "--spec".into(),
            spec.into(),
            "--out".into(),
            dir.join("work").into(),
        ];
        self.launch_ringo(&format!("work {}", spec.display()), args, dir.join("work"))
    }

    fn spawn_warm(
        &mut self,
        id: usize,
        key: warm::WarmKey,
        reuse: Option<(Option<String>, String)>,
        cmd: Command,
        parser: Parser,
        initial_stdin: String,
    ) -> Result<(), String> {
        let job = &self.jobs[id - 1];
        let turn = warm::WarmTurn {
            id,
            dir: job.dir.clone(),
            parser,
            gate: job.gate.clone(),
            watch: job.retry.clone(),
            cancel: job.cancel.clone(),
            tx: self.tx.clone(),
        };
        let turn = if let Some((session, payload)) = reuse {
            match self.warm.try_reuse(&key, session.as_deref(), payload, turn) {
                Ok((pid, stdin_tx)) => {
                    self.jobs[id - 1].pid = Some(pid);
                    self.jobs[id - 1].input = Some(stdin_tx);
                    return Ok(());
                }
                Err((warn, turn)) => {
                    if let Some(msg) = warn {
                        self.jobs[id - 1].push_log(msg);
                    }
                    turn
                }
            }
        } else {
            if let Some(msg) = self.warm.recycle(key.agent, "fresh session") {
                self.jobs[id - 1].push_log(msg);
            }
            turn
        };
        match self.warm.spawn(key, cmd, initial_stdin, turn) {
            Ok((pid, stdin_tx)) => {
                self.jobs[id - 1].pid = Some(pid);
                self.jobs[id - 1].input = Some(stdin_tx);
                Ok(())
            }
            Err(reason) => {
                self.end(id, Status::Failed(reason.clone()));
                Err(reason)
            }
        }
    }

    fn spawn(
        &mut self,
        id: usize,
        mut cmd: Command,
        mut parser: Parser,
        stdin: Option<String>,
        trace: Option<PathBuf>,
    ) -> Result<(), String> {
        let style = parser.style();
        let whose = match self.jobs[id - 1].kind {
            Kind::Agent { agent, .. } if matches!(style, Style::Plain | Style::Acp) => Some(agent.name()),
            _ => None,
        };
        let dir = self.jobs[id - 1].dir.clone();
        // A setup failure must not leave the job Running: no child exists to end it, so a later turn would be
        // refused as busy and /kill would have no process to stop. Mark it failed here, as the spawn path below does.
        let stderr = match fs::File::create(dir.join("stderr.txt")) {
            Ok(file) => file,
            Err(e) => {
                let reason = format!("{}: {e}", cmd.get_program().to_string_lossy());
                self.end(id, Status::Failed(reason.clone()));
                return Err(reason);
            }
        };
        cmd.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .stderr(stderr);
        cmd.stdout(if trace.is_some() { Stdio::null() } else { Stdio::piped() });
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0); // its own group: /kill stops every descendant, and Ctrl-C in the shell does not
            // /kill ends a job with SIGINT (a pipeline, so Python's cleanup ends its model calls) or SIGTERM. An
            // ignored signal stays ignored across exec, so a shell started with them ignored (by `nohup`, or in
            // the background of a script) would hand that on and /kill would leave the calls running. Ctrl-C at
            // the terminal cannot reach this group, so Ringo is the only sender and the defaults are safe.
            // SAFETY: the closure runs between fork and exec and calls only signal, which is async-signal-safe.
            unsafe {
                cmd.pre_exec(|| {
                    libc::signal(libc::SIGINT, libc::SIG_DFL);
                    libc::signal(libc::SIGTERM, libc::SIG_DFL);
                    Ok(())
                });
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NEW_PROCESS_GROUP (0x0200) is the Windows stand-in for `process_group(0)`: Ctrl-C in the shell
            // does not reach the agent, and /kill's taskkill /T still takes the whole tree. CREATE_NO_WINDOW
            // (0x0800_0000) keeps a console child from flashing a window over the shell. Both are safe here because
            // every spawn in this path pipes stdin, stdout and stderr — the interactive sign-in flow spawns on its
            // own, with the owner's console inherited.
            cmd.creation_flags(0x0800_0200);
        }
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => {
                let reason = format!("{}: {e}", cmd.get_program().to_string_lossy());
                self.end(id, Status::Failed(reason.clone()));
                return Err(reason);
            }
        };
        self.jobs[id - 1].pid = Some(child.id());
        // The stdin text, then until the turn's result Claude's answers from the owner and Codex's turn request;
        // None closes the pipe.
        let (lines, queued) = channel::<Option<String>>();
        let keep_open = parser.asks || matches!(style, Style::Claude | Style::Codex | Style::Acp);
        let mut closer = None;
        if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
            let _ = lines.send(Some(text));
            if keep_open {
                self.jobs[id - 1].input = Some(lines.clone());
                closer = Some(lines);
            } else {
                let _ = lines.send(None);
            }
            thread::spawn(move || {
                while let Ok(Some(line)) = queued.recv() {
                    if pipe.write_all(line.as_bytes()).and_then(|_| pipe.flush()).is_err() {
                        break;
                    }
                } // dropping the pipe closes it
            });
        }
        let (tx, cancel, pid) = (self.tx.clone(), self.jobs[id - 1].cancel.clone(), child.id());
        let gate = self.jobs[id - 1].gate.clone();
        let watch = self.jobs[id - 1].retry.clone();
        let remote_pgid = self.jobs[id - 1].remote_pgid.clone();
        let remote_runner = self.is_remote().then(|| self.runner());
        let is_remote_ssh = self.runner().target().is_ssh();
        if style == Style::Acp {
            watch.lock().unwrap_or_else(|e| e.into_inner()).since = Some(Instant::now());
        }
        let stdout = child.stdout.take();
        thread::spawn(move || {
            // An agent's raw stream; a pipeline's would only copy its trace.jsonl.
            let mut events = EventLog::new(
                (style != Style::Trace)
                    .then(|| {
                        fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(dir.join("events.jsonl"))
                            .ok()
                    })
                    .flatten(),
                framing::MAX_EVENTS_LOG,
            );
            let mut stdin_close_requested = false;
            // an ACP agent that stayed after its answer, and was stopped: the turn is done all the same
            let stopped = Arc::new(AtomicBool::new(false));
            let mut handle = |line: &str, parser: &mut Parser| {
                events.write(line);
                for note in parser.line(line) {
                    if matches!(note, Note::Fail(_)) && style != Style::Trace {
                        watch
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .record_stop(Instant::now());
                        stop_group(pid, Duration::from_secs(3), false); // fail closed: stop the turn now
                    }
                    let _ = tx.send(Event::Note(id, note));
                }
                if style == Style::Acp && parser.acp_prompted() {
                    watch.lock().unwrap_or_else(|e| e.into_inner()).since = None;
                }
                if style == Style::Codex {
                    let mut w = watch.lock().unwrap_or_else(|e| e.into_inner());
                    (w.since, w.last) = parser
                        .retry_state()
                        .map_or((None, String::new()), |(s, l)| (Some(s), l));
                }
                for line in parser.take_writes() {
                    if let Some(pipe) = &closer {
                        let _ = pipe.send(Some(format!("{line}\n")));
                    }
                }
                if parser.completed() && closer.is_some() {
                    // the result is in and every line of the owner's taken: nothing more will be asked, so the agent
                    // may exit
                    let mut gate = gate.lock().unwrap_or_else(|e| e.into_inner());
                    if parser.settled(gate.sent)
                        && let Some(close) = closer.take()
                    {
                        gate.closed = true;
                        stdin_close_requested = close.send(None).is_ok();
                        if style == Style::Acp {
                            stop_later(watch.clone(), pid, stopped.clone());
                        }
                    }
                }
            };
            let mut violated = false;
            if let Some(out) = stdout {
                // Bounded framing: a frame over the cap or not UTF-8 fails the turn closed (the child is stopped), and
                // the pipe is still drained so nothing blocks on it. A cut final frame goes to the parser, which
                // rejects it unless it is whole JSON.
                let mut frames = framing::FrameReader::new(BufReader::new(out), framing::MAX_FRAME);
                if style == Style::Plain {
                    frames = frames.lossy(); // free text speaks no protocol: still capped, never refused for its bytes
                }
                let mut pgid_seen = remote_runner.is_none();
                while let Some(frame) = frames.next_frame() {
                    match frame {
                        framing::Frame::Line { text, .. } if !violated => {
                            let trimmed = text.trim_end();
                            if !pgid_seen && let Some(pgid) = runner::parse_pgid_line(trimmed) {
                                pgid_seen = true;
                                *remote_pgid.lock().unwrap_or_else(|e| e.into_inner()) = Some(pgid);
                                continue;
                            }
                            pgid_seen = true;
                            handle(trimmed, &mut parser);
                        }
                        framing::Frame::Line { .. } => {}
                        framing::Frame::Oversized { bytes } if !violated => {
                            violated = true;
                            let reason = format!(
                                "an output line over the {}-byte limit ({bytes} bytes seen before it was cut off)",
                                framing::MAX_FRAME
                            );
                            for note in parser.violation(reason) {
                                if style != Style::Trace {
                                    watch
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .record_stop(Instant::now());
                                    stop_group(pid, Duration::from_secs(3), false);
                                }
                                let _ = tx.send(Event::Note(id, note));
                            }
                        }
                        framing::Frame::InvalidUtf8 if !violated => {
                            violated = true;
                            for note in parser.violation("a protocol frame that is not valid UTF-8".into()) {
                                if style != Style::Trace {
                                    watch
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .record_stop(Instant::now());
                                    stop_group(pid, Duration::from_secs(3), false);
                                }
                                let _ = tx.send(Event::Note(id, note));
                            }
                        }
                        _ => {}
                    }
                }
            } else if let Some(trace) = trace {
                // A Ringo pipeline appends to its trace as it goes: poll for new whole lines.
                let (path, mut seen, mut partial) = (trace.join("trace.jsonl"), 0u64, Vec::new());
                loop {
                    let exited = matches!(child.try_wait(), Ok(Some(_)));
                    if let Ok(mut f) = fs::File::open(&path) {
                        if f.seek(SeekFrom::Start(seen)).is_ok() {
                            seen += f.read_to_end(&mut partial).unwrap_or(0) as u64;
                        }
                        while let Some(end) = partial.iter().position(|&b| b == b'\n') {
                            let line: Vec<u8> = partial.drain(..=end).collect();
                            handle(String::from_utf8_lossy(&line).trim_end(), &mut parser);
                        }
                    }
                    if exited {
                        break;
                    }
                    // A pipeline's end is seen within one poll: 50 ms, one stat and read each, instead of 300
                    thread::sleep(Duration::from_millis(50));
                }
            }
            // Its output ended: a line sent now goes next, and one it never took in (it stopped or failed first)
            // goes back.
            let (sent, taken) = {
                let mut gate = gate.lock().unwrap_or_else(|e| e.into_inner());
                gate.closed = true;
                (gate.sent, parser.taken())
            };
            for n in taken.min(sent)..sent {
                let _ = tx.send(Event::Note(id, Note::Refused(n)));
            }
            let end = watch.lock().unwrap_or_else(|e| e.into_inner()).stream_end();
            for note in parser.leftover(end) {
                let _ = tx.send(Event::Note(id, note));
            }
            // An ACP agent may close its output and stay. It gets the same moment, here, because nothing may signal it
            // once it is reaped.
            if style == Style::Acp {
                let until = Instant::now() + ACP_GRACE;
                loop {
                    let mut w = watch.lock().unwrap_or_else(|e| e.into_inner());
                    if !matches!(child.try_wait(), Ok(None)) {
                        w.done = true;
                        break;
                    }
                    if Instant::now() >= until {
                        stopped.store(true, Ordering::SeqCst);
                        stop_group(pid, Duration::from_secs(1), false);
                        break;
                    }
                    drop(w);
                    thread::sleep(Duration::from_millis(10));
                }
            }
            // Set under the watch's lock before the process is reaped: the runner signals under the same lock, so it
            // either signals a process that is still there or sees `done` and leaves it alone.
            watch.lock().unwrap_or_else(|e| e.into_inner()).done = true;
            let exit = child.wait();
            let stalled = watch.lock().unwrap_or_else(|e| e.into_inner()).stalled.clone();
            let cancelled = cancel.load(Ordering::SeqCst);
            let sigterm_exit = exit.as_ref().ok().filter(|code| {
                style == Style::Claude
                    && (code.code() == Some(SIGTERM_EXIT_CODE) || exit_signal(code) == Some(SIGTERM_NUMBER))
            });
            if !cancelled
                && (violated || stalled.is_some())
                && let Some(runner) = &remote_runner
            {
                let pgid = *remote_pgid.lock().unwrap_or_else(|e| e.into_inner());
                let confirmed = pgid.is_some_and(|id| runner.kill_remote_pgid(id, Duration::from_secs(3)) == Ok(true));
                if !confirmed {
                    let _ = tx.send(Event::Note(
                        id,
                        Note::Log("remote stop unconfirmed; check the target before retrying".into()),
                    ));
                }
            }
            let result = parser.finish();
            let result_valid = result.is_ok();
            let ssh_dropped = is_remote_ssh && !cancelled && exit.as_ref().ok().and_then(|c| c.code()) == Some(255);
            let status = if cancelled {
                Status::Cancelled
            } else if ssh_dropped {
                let pgid_note = remote_pgid
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .map(|p| format!(" (remote pgid {p})"))
                    .unwrap_or_default();
                Status::Lost(format!(
                    "SSH connection dropped (exit 255){pgid_note}; remote work may still be running and was not auto-restarted"
                ))
            } else if let Some(reason) = stalled {
                Status::Failed(reason)
            } else if let Err(reason) = result {
                if let Some(code) = sigterm_exit.filter(|_| !parser.failed_explicitly()) {
                    let why = exit_reason(code, &stderr_tail(&dir.join("stderr.txt")));
                    Status::Failed(format!("Claude stopped without a complete reply ({reason}). {why}"))
                } else {
                    Status::Failed(stopped_short(
                        reason,
                        parser.failed_explicitly(),
                        exit.as_ref().ok(),
                        || stderr_tail(&dir.join("stderr.txt")),
                    ))
                }
            } else {
                match &exit {
                    Ok(code) if code.success() || stopped.load(Ordering::SeqCst) => Status::Done,
                    Ok(code) if sigterm_exit.is_some() && stdin_close_requested && parser.settled(sent) => {
                        let why = exit_reason(code, &stderr_tail(&dir.join("stderr.txt")));
                        let _ = tx.send(Event::Note(
                            id,
                            Note::Log(format!("Claude completed its reply before shutdown ({why})")),
                        ));
                        Status::Done
                    }
                    Ok(code) => Status::Failed(exit_reason(code, &stderr_tail(&dir.join("stderr.txt")))),
                    Err(e) => Status::Failed(e.to_string()),
                }
            };
            // A program with no protocol for its limits says one in what it failed with. A plain one may print that where
            // its reply goes, as its last line, and says that it failed by its exit alone.
            if let (Some(agent), Status::Failed(why)) = (whose, &status) {
                let failed = style == Style::Plain && exit.as_ref().is_ok_and(|code| !code.success());
                let last = parser.reply().trim_end().lines().last().filter(|_| failed);
                let gist = parse::stderr_gist(&stderr_tail(&dir.join("stderr.txt")));
                let said = [Some(why.as_str()), gist.as_deref(), last];
                let limit = said
                    .into_iter()
                    .flatten()
                    .find_map(|s| limits::limit_in_words(agent, s));
                if let Some(limit) = limit {
                    let _ = tx.send(Event::Note(id, Note::Limit(limit)));
                }
            }
            if let Some(code) = sigterm_exit {
                // A numeric 143 and an OS-reported signal carry different evidence. Neither identifies a sender.
                let diagnostic = serde_json::json!({
                    "pid": pid,
                    "exit_code": code.code(),
                    "signal": exit_signal(code),
                    "result_received": parser.completed(),
                    "result_valid": result_valid,
                    "stdin_close_requested": stdin_close_requested,
                    "steering_sent": sent,
                    "steering_taken": taken,
                    "ringo_cancel_requested": cancelled,
                    "stream_reported_failure": parser.failed_explicitly(),
                    "reply_preserved": status == Status::Done,
                });
                let saved = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(dir.join("exit.json"))
                    .and_then(|mut file| file.write_all(diagnostic.to_string().as_bytes()));
                if let Err(error) = saved {
                    let _ = tx.send(Event::Note(
                        id,
                        Note::Log(format!("Could not save Claude's exit diagnostic ({error})")),
                    ));
                }
            }
            if style != Style::Trace
                && !parser.reply().is_empty()
                && let Err(e) = fs::write(dir.join("reply.md"), parser.reply())
            {
                let _ = tx.send(Event::Diagnostic(
                    "job-reply".into(),
                    format!("could not write {}: {e}", dir.join("reply.md").display()),
                ));
            }
            // Claude may say the session it was asked to resume is gone on its stderr alone, and exit with no result:
            // only a failed turn that resumed one is told so.
            if style == Style::Claude
                && parser.was_resumed()
                && matches!(status, Status::Failed(_))
                && (parser.lost_session_seen()
                    || fs::read_to_string(dir.join("stderr.txt")).is_ok_and(|e| parse::mentions_lost_session(&e)))
            {
                let _ = tx.send(Event::Note(id, Note::ResumeLost));
            }
            let _ = tx.send(Event::Ended(id, status));
        });
        Ok(())
    }

    fn end(&mut self, id: usize, status: Status) {
        let reply = (status == Status::Done).then(|| self.jobs[id - 1].reply());
        self.end_with(id, status, reply.unwrap_or_default());
    }

    /// `end` with the job's reply already read.
    fn end_with(&mut self, id: usize, status: Status, reply: String) {
        #[cfg(unix)]
        if let Some(broker) = self.jobs[id - 1].secret_broker.take() {
            broker.cancel();
        }
        // A turn another agent asked for: what it said is that agent's answer. A turn that ends takes the turns it
        // asked for with it: no one is waiting for them.
        self.helper_ended(id, &status);
        if let Some(tasks) = self.jobs[id - 1].tasks.take() {
            self.drop_tasks(&tasks);
        }
        if let Kind::Agent { agent, write: true } = self.jobs[id - 1].kind {
            self.end_behind(&self.tool_state(id, agent, true));
        }
        if let Some((asker, answer)) = self.jobs[id - 1].asked_by.clone()
            && self.jobs[id - 1].helper.as_ref().is_none_or(Helper::wanted)
        {
            let helper = self.jobs[id - 1].helper.is_some();
            let who = match self.jobs[id - 1].kind {
                Kind::Agent { agent, .. } => agent.name(),
                _ => "it",
            };
            match &status {
                Status::Done if !reply.trim().is_empty() => answer_ask(&answer, true, reply.trim()),
                Status::Done => answer_ask(&answer, false, &format!("{who} gave no answer")),
                Status::Failed(why) => answer_ask(&answer, false, &format!("{who} could not answer: {why}")),
                _ if helper && self.jobs[asker - 1].running() => answer_ask(&answer, false, "the owner stopped it"),
                _ if helper => answer_ask(
                    &answer,
                    false,
                    "it was stopped, because the turn that asked for it ended",
                ),
                _ => answer_ask(&answer, false, &format!("{who} was stopped before it answered")),
            }
        }
        let left: Vec<usize> = self
            .jobs
            .iter()
            .filter(|j| j.running() && j.asked_by.as_ref().is_some_and(|(by, _)| *by == id))
            .map(|j| j.id)
            .collect();
        for asked in &left {
            let _ = self.kill(*asked);
        }
        self.wait_for_helpers(&left);
        let base = match self.jobs[id - 1].kind {
            Kind::Agent { agent, .. } => self.base_median(agent),
            _ => None,
        };
        let price = match self.jobs[id - 1].kind {
            Kind::Agent { agent, .. } => self.price_of(agent),
            _ => context_policy::Price::TOKENS,
        };
        let now_wall = SystemTime::now();
        if let Kind::Agent { agent, write: false } = self.jobs[id - 1].kind
            && self.jobs[id - 1].title_full.trim() != "/compact"
        {
            self.last_turn_wall.insert(agent, now_wall);
        }
        let job = &mut self.jobs[id - 1];
        job.elapsed = Some(job.started.elapsed());
        job.wall_end = Some(now_wall);
        // The monotonic clock stops while the computer sleeps and the wall clock does not: a turn whose wall time ran
        // more than 60 s past its own elapsed time had the computer asleep under it, and a connection that broke then
        // is the sleep's doing, not the backend's.
        let slept = job
            .wall_start
            .elapsed()
            .ok()
            .and_then(|wall| awake::slept_secs(job.started.elapsed(), wall));
        if let Some(secs) = slept {
            job.push_log(format!(
                "the computer slept for ~{} min during this turn",
                (secs + 30) / 60
            ));
        }
        job.activity = match &status {
            Status::Done => parse::short(&reply, 80),
            Status::Failed(reason) => reason.clone(),
            _ => String::new(),
        };
        // a turn stopped for its reason has said it already ("stopping: ..."): its end row says it failed
        if let Status::Failed(reason) = &status
            && !job.announced_stops.contains(reason)
        {
            job.push_log(format!("failed: {reason}"));
        }
        // What it used, kept for /usage's last day and week (a stopped turn's messages' own counts included).
        let used = Tokens {
            input: job.tokens.input + job.live.input,
            cache_read: job.tokens.cache_read + job.live.cache_read,
            cache_write: job.tokens.cache_write + job.live.cache_write,
            output: job.tokens.output + job.live.output,
        };
        // A job that finished without reporting a count used tokens nobody counted: recorded as unknown, not left
        // out. A reported zero delta is retained; a pipeline that made no call leaves no line.
        let called = match job.kind {
            Kind::Ringo { .. } => job.calls > 0,
            Kind::Agent { .. } => job.pid.is_some(),
        };
        let unknown = !job.counted && used.total() == 0 && status == Status::Done && called;
        // Message-level counts without a final total cover only part of the call.
        if matches!(job.kind, Kind::Agent { .. }) && job.live.total() > 0 {
            job.uncounted += 1;
        }
        // On an unchanged-task follow-up (`task_assignment` was None because no new assignment delta was needed),
        // promote the pending validator once the turn completes with observed provider activity on a non-compacted thread.
        if status == Status::Done
            && job.task_assignment.is_none()
            && (job.calls > 0 || used.total() > 0 || !job.steps.is_empty() || !reply.trim().is_empty())
            && let Kind::Agent { agent, .. } = job.kind
            && let Some(thread) = job.task_thread.clone().or_else(|| job.task_resume.clone())
            && job.task_resume.as_deref() == Some(thread.as_str())
            && !self.compacted_threads.contains(&(agent, thread.clone()))
            && let Some(pending) = job.pending_task_validator.take()
        {
            if let Some(t) = job.optimization_telemetry.as_mut() {
                t.confirm_context_delivery("resumed_assignment_continuity");
            }
            self.task_validators.insert(
                (agent, pending.task_id),
                ConfirmedTaskValidator {
                    validator: pending.validator,
                    native_thread: thread,
                    delivered: pending.delivered,
                    projection: pending.projection,
                },
            );
        }
        // Track B's activation telemetry (opt-in; only a turn that had it): finished once, kept beside the job, and
        // copied into the usage row below without its per-call list.
        if let Some(t) = job.optimization_telemetry.as_mut() {
            t.fold_mcp_usage(&job.dir);
            if !t.context_delivery_confirmed {
                let observed = status == Status::Done
                    && (job.calls > 0 || used.total() > 0 || !job.steps.is_empty() || !reply.trim().is_empty());
                if observed {
                    t.observe_provider_activity("provider_activity_observed");
                } else {
                    t.mark_context_unconfirmed("failed_before_delivery");
                }
            }
            let complete = job.counted && !unknown && job.uncounted == 0;
            if !unknown && (job.counted || used.total() > 0 || job.limit.is_some()) {
                t.record_tokens(used, complete, price);
            } else {
                t.tokens_complete = false;
            }
            let _ = t.write_to_job_dir(&job.dir);
        }
        if status == Status::Done
            && let Kind::Agent { agent, write: false } = job.kind
            && matches!(agent.spec().adapter, Adapter::Codex | Adapter::Agy)
            && job.counted
            && let Some(thread) = job.task_thread.clone().or_else(|| self.threads.get(&agent).cloned())
        {
            let key = (agent, thread);
            if self.usage_synced.contains(&key) && !self.unknown_usage_fork.contains(&key) {
                job.usage_after = self.usage_so_far.get(&key).copied();
                job.reasoning_after = self.reasoning_so_far.get(&key).copied();
            }
        }
        if let Some(account) = job.billed.filter(|_| job.pid.is_some()) {
            let cost = match account {
                "claude" => job.cost_usd,
                _ => (used.total() > 0).then_some(used.total() as f64),
            };
            // a pipeline that was stopped may have had a call running, which says nothing of itself
            let whole = matches!(job.kind, Kind::Agent { .. }) || (job.uncounted == 0 && status == Status::Done);
            let kept = match cost {
                Some(cost) => billing::add_cost(&self.root, account, &job.dir.display().to_string(), cost, whole),
                None => Err("the agent did not say what it used".into()),
            };
            if let Err(why) = kept {
                job.push_log(format!("this turn is not in today's total of /billing: {why}"));
            }
        }
        // A turn that ran into a limit is a row too, with nothing used: /usage says which limit was hit and when it ends.
        let mut usage_row = None;
        if job.counted || used.total() > 0 || unknown || job.limit.is_some() {
            let who = match job.kind {
                Kind::Agent { agent, .. } => agent.name().to_string(),
                Kind::Ringo { .. } => "ringo".into(),
            };
            let at = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            // What the counts are of: the tier (it sets the effort), the model when the agent names it, a pipeline's
            // command, and the job's folder, where its events (a pipeline's trace: each call's model and effort) are.
            let mut record = serde_json::json!({"at": at, "agent": who, "tier": job.tier.name(), "job": job.dir});
            if let Some(model) = &job.model {
                record["model"] = model.as_str().into();
            }
            if let Kind::Ringo { command } = &job.kind {
                record["command"] = command.as_str().into();
            }
            // What the usage is of, for the ledger (docs/reference/TOKEN-USAGE.md): the surface and how it is billed, the model calls
            // it made when it reported them, how its context splits into fixed, carried and growth, and the sizes of the
            // record a fresh start began from. Additive: older rows lack these and every reader ignores unknown keys.
            let (surface, billing) = match &job.kind {
                Kind::Agent { agent, .. } => agent.spec().adapter.protocol().surface_and_billing(),
                Kind::Ringo { .. } => ("pipeline", "unknown"),
            };
            record["surface"] = surface.into();
            record["billing"] = job.billed.map_or(billing, |_| "api").into();
            // Additive: what the agent itself said the turn cost. On a plan it is not a bill.
            if let Some(cost) = job.cost_usd {
                record["cost_usd"] = cost.into();
            }
            if job.calls > 0 {
                record["calls"] = job.calls.into();
            }
            if let (Kind::Agent { .. }, Some(b)) = (&job.kind, base)
                && let Some((fixed, carry, growth)) = attribute(&job.call_inputs, b)
            {
                record["ctx_base"] = b.into();
                record["ctx_fixed"] = fixed.into();
                record["ctx_carry"] = carry.into();
                record["ctx_growth"] = growth.into();
            }
            if let Some((inline, whole)) = job.record_bytes {
                record["record_inline_bytes"] = inline.into();
                if let Some(whole) = whole {
                    record["record_whole_bytes"] = whole.into();
                }
            }
            if let Some(base) = job.first_base {
                record["ctx_first_base"] = base.into();
            }
            record["base_formula"] = "v2".into();
            if job.sent_bytes > 0 {
                record["sent_bytes"] = job.sent_bytes.into();
            }
            if let Some(pb) = job.prefix_bytes {
                record["prefix_bytes"] = (pb as u64).into();
            }
            if let Some(ref shape) = job.tool_shape {
                record["tool_shape"] = shape.as_str().into();
            }
            if let Some(ref mcp_hash) = job.mcp_set_hash {
                record["mcp_set_hash"] = mcp_hash.as_str().into();
            }
            if let (Some(&first_in), Some((first_cr, first_cw))) = (job.call_inputs.first(), job.opening_cache) {
                record["first_call_input"] = first_in.into();
                record["first_call_cache_read"] = first_cr.into();
                record["first_call_cache_write"] = first_cw.into();
                let sent_est = job.sent_bytes / 4;
                record["base_v2"] = first_in.saturating_sub(sent_est).into();
                if first_in > 0 {
                    let hit_pct = ((first_cr.min(first_in) as f64 / first_in as f64) * 1000.0).round() / 10.0;
                    record["first_call_hit_pct"] = hit_pct.into();
                }
                if let Some((idle_s, _, _)) = job.opening_resumed {
                    record["first_call_idle_s"] = idle_s.into();
                }
            }
            if let Some(e5m) = job.opening_ephemeral_5m {
                record["first_call_ephemeral_5m"] = e5m.into();
            }
            if let Some(e1h) = job.opening_ephemeral_1h {
                record["first_call_ephemeral_1h"] = e1h.into();
            }
            if let Some(n) = job.init_tools_count {
                record["init_tools_count"] = (n as u64).into();
            }
            if let Some(n) = job.init_mcp_count {
                record["init_mcp_count"] = (n as u64).into();
            }
            if let Some(n) = job.init_plugins_count {
                record["init_plugins_count"] = (n as u64).into();
            }
            if let Some(ovg) = job.using_overage {
                record["is_using_overage"] = ovg.into();
            }
            if let Some(ref st) = job.overage_status {
                record["overage_status"] = st.as_str().into();
            }
            // Additive too: what the turn was sent, component by component (exact bytes; tokens only as an estimate),
            // and how often the provider compacted its conversation in place.
            if let Some(assembly) = &job.assembly {
                record["assembly"] = assembly.clone();
            }
            if job.compactions > 0 {
                record["native_compactions"] = job.compactions.into();
            }
            if let Some(version) = &job.cli_version {
                record["cli_version"] = version.as_str().into(); // what `ledger.py base` groups by
            }
            if let Some(ttft) = job.first_token {
                record["ttft_ms"] = (ttft.as_millis() as u64).into();
            }
            if let Some(secs) = slept {
                record["host_slept_s"] = secs.into();
            }
            if job.uncounted > 0 {
                record["uncounted_calls"] = job.uncounted.into(); // the counts below are of its other calls alone
            }
            // The limit the turn ran into; additive, as the fields above (older rows lack it and readers ignore it).
            if let Some(limit) = &job.limit {
                record["limit"] = serde_json::json!({"kind": limit.kind.name(), "resets_at": limit.resets_at});
            }
            match unknown {
                true => record["unknown"] = true.into(),
                false => {
                    for (key, n) in [
                        ("input", used.input),
                        ("cache_read", used.cache_read),
                        ("cache_write", used.cache_write),
                        ("output", used.output),
                    ] {
                        record[key] = n.into();
                    }
                }
            }
            if let Some(seen) = &job.decision {
                record["decision_id"] = seen.id.as_str().into(); // the Resume or Fresh decision this turn began with
            }
            if let Some(t) = &job.optimization_telemetry
                && let Ok(mut val) = serde_json::to_value(t)
            {
                // the per-call list is unbounded; the job's optimization-telemetry.json keeps it, the row its counts
                if let Some(fields) = val.as_object_mut() {
                    fields.remove("mcp_tool_calls");
                }
                record["optimization_telemetry"] = val;
            }
            usage_row = Some(self.usage_ledger.append(&record));
        }
        if let Some(seen) = job.decision.as_mut() {
            seen.finish(decision_ledger::End {
                status: match &status {
                    Status::Done => "done",
                    Status::Failed(_) => "failed",
                    _ => "cancelled",
                },
                started: job.pid.is_some(),
                thread: job.task_thread.as_deref(),
                usage_row,
                counts: match (job.counted, job.uncounted > 0) {
                    (true, false) => "reported",
                    (_, true) if used.total() > 0 => "partial",
                    _ => "unknown",
                },
                model: job.model.as_deref(),
                cli_version: job.cli_version.as_deref(),
                compactions: job.compactions,
                ephemeral_5m: job.opening_ephemeral_5m,
                ephemeral_1h: job.opening_ephemeral_1h,
                is_using_overage: job.using_overage,
            });
        }
        // A turn that failed before its agent counted a token, took a step or said a word never took its message
        // in: what its start marked as told goes back, so the agent's next turn is told it again. Before, only a
        // turn whose program could not start gave it back, and one that died while starting lost it for good.
        let unread = matches!(status, Status::Failed(_))
            && job.calls == 0
            && used.total() == 0
            && job.steps.is_empty()
            && job.reply().trim().is_empty();
        let (added, untold) = if unread {
            std::mem::take(&mut job.told_now)
        } else {
            Default::default()
        };
        if let (Kind::Agent { agent, .. }, true) = (job.kind.clone(), unread && (!added.is_empty() || untold.is_some()))
        {
            job.push_log(format!(
                "{} failed before it read its message, so its next turn is told the other turns again",
                agent.name()
            ));
            if let Some(heard) = self.heard.get_mut(&agent) {
                added.iter().for_each(|id| {
                    heard.remove(id);
                });
            }
            if let Some(untold) = untold {
                self.told.entry(agent).or_insert(untold);
            }
        }
        // A conversation turn's reply goes to the local model, when one is set up. Not a copy's or a helper's (they
        // write nothing to the session's ledger), a lane's (the other agents must not hear it), a /compact's (no
        // reply of the agent's own) or one from before /clear. A read-mode turn is a conversation turn too.
        let job = &self.jobs[id - 1];
        if status == Status::Done
            && matches!(job.kind, Kind::Agent { write: false, .. })
            && job.asked_by.is_none()
            && job.lane.is_none()
            && job.title_full.trim() != "/compact"
            && id >= self.start
            && job.helper.is_none()
            && let Some(extractor) = &self.extractor
            && let reply = job.reply()
            && !reply.trim().is_empty()
            && let Err(why) = extractor.submit(id as u32, reply)
        {
            self.record_diagnostic("slm-delta", why);
        }
        // A resumed read turn whose saved session is gone, poisoned, or returned an empty `no final reply`
        // with zero work cannot recover by resuming the same session ID again (even across `/restart`).
        // Reset the agent's native session so the next turn starts fresh from Ringo's record.
        if let Kind::Agent { agent, write: false } = self.jobs[id - 1].kind {
            let job = &mut self.jobs[id - 1];
            let poisoned = !job.resume_lost
                && job.task_resume.is_some()
                && matches!(
                    &status,
                    Status::Failed(reason)
                        if error::classify_turn_failure(reason, unread, job.limit.is_some())
                            .poisons_resumed_session()
                );
            if poisoned {
                let why = match &status {
                    Status::Failed(r) => r.as_str(),
                    _ => "",
                };
                job.resume_lost = true;
                job.push_log(format!(
                    "the resumed conversation could not continue ({why}): starting fresh from Ringo's record"
                ));
            }
            if job.resume_lost {
                // Safe to auto-retry once on a fresh session when the failed turn did zero work/side effects.
                if unread && job.task_resume.is_some() && job.limit.is_none() {
                    job.retry_fresh = true;
                }
                self.start_over(agent);
            }
        }
        if status == Status::Done {
            if let Some(line) = self.check_warm_cache_bust(id) {
                self.jobs[id - 1].push_log(line);
            }
            if let Some(line) = self.learn_cache_ttl(id) {
                self.jobs[id - 1].push_log(line);
            }
        }
        let job = &mut self.jobs[id - 1];
        job.asks.clear(); // nobody is waiting for these answers any more
        job.input = None;
        job.status = status;
        for sub in job.subs.iter_mut().filter(|s| s.ended.is_none()) {
            sub.ended = Some(false);
            sub.activity = "stopped with its parent".into();
        }
        // A write job that changed nothing has nothing to apply (git's exit code says so; no patch is written). Its
        // worktree stays for /drop: removing it here would also remove what the diff cannot see (a file git ignores
        // that the agent wrote).
        if job.status == Status::Done
            && let (Some(wt), Some(base)) = (job.worktree.clone(), job.base.clone())
            && git(&wt, &["add", "-A"]).is_ok()
            && git(&wt, &["diff", "--cached", "--quiet", &base]).is_ok()
        {
            self.jobs[id - 1].unchanged = true;
        }
        if let Some(from) = self.jobs[id - 1].continued_from {
            let mut holder = id;
            if self.jobs[id - 1].status != Status::Done {
                // A failed follow-up gives the copy back, so /apply and /commit still reach the finished work. What it
                // edited before it failed is in there too, and the conversation's total has grown.
                holder = from;
                let ended = &mut self.jobs[id - 1];
                let (wt, so_far, touched) = (ended.worktree.take(), ended.so_far, ended.touched.clone());
                let (pushed_remote, pr, notes) = (ended.pushed_remote.clone(), ended.pr.clone(), ended.notes.clone());
                let job = &mut self.jobs[from - 1];
                job.worktree = wt;
                job.continued_by = None;
                job.so_far = so_far;
                job.touched.extend(touched);
                job.pushed_remote = pushed_remote.or(job.pushed_remote.take());
                job.pr = pr.or(job.pr.take());
                // its own notes were not answered and stay unsent; those written while the follow-up ran come after
                job.notes.extend(notes.into_iter().skip(job.notes.len()));
                if let Err(e) = copy_patch::save_notes(&job.dir, &job.notes) {
                    let dir = job.dir.display().to_string();
                    self.record_diagnostic("notes", format!("could not save {dir}: {e}"));
                }
            }
            // never "all applied" or "unchanged" on the word of the turn before: each file's hash says what is left
            self.jobs[holder - 1].applied.reopen_for_followup();
            if holder == from && self.jobs[from - 1].unchanged {
                self.jobs[from - 1].unchanged = self.diff(from).is_ok_and(|patch| patch.is_empty());
            }
        }
        // A turn in the owner's folder, stopped or not: what it changed there, for its last line and /undo.
        let mut snapshot_err = None;
        if let Some(before) = self.jobs[id - 1].before.clone() {
            match self.snapshot_with_reuse(&self.jobs[id - 1].dir.join("index"), true) {
                Ok(after) => {
                    let mut changed = outside::differing(self.snapshot_store.as_ref(), &before, &after);
                    let observed = changed.clone();
                    // Another agent's turn here at the same time (/separate) is in this diff too: the turn keeps only the
                    // files it said it edited and the other did not, so /undo never takes back the other's work. A command
                    // the other ran may have written any file without saying so: then the turn keeps none.
                    // ceiling: a file only a command wrote, or both edited, stays out of /undo; an edit the other turn made
                    // just before this one ended may not have been reported yet.
                    let job = &self.jobs[id - 1];
                    let others: Vec<&Job> = self
                        .jobs
                        .iter()
                        .filter(|o| {
                            o.id != id && o.before.is_some() && (o.running() || o.started + o.age() > job.started)
                        })
                        .collect();
                    if !others.is_empty() {
                        let theirs: BTreeSet<&String> = others.iter().flat_map(|o| &o.touched).collect();
                        let commands = others.iter().any(|o| o.ran);
                        let (mine, left): (Vec<String>, Vec<String>) = changed
                            .into_iter()
                            .partition(|f| !commands && job.touched.contains(f) && !theirs.contains(f));
                        if !left.is_empty() {
                            let at = others
                                .iter()
                                .map(|o| format!("#{}", o.id))
                                .collect::<Vec<_>>()
                                .join(", ");
                            let how = if commands { "ran commands" } else { "worked" };
                            self.jobs[id - 1].push_log(format!(
                                "{} changed while {at} {how} here too, so /undo leaves {}",
                                left.join(", "),
                                if left.len() == 1 { "it" } else { "them" }
                            ));
                        }
                        changed = mine;
                    }
                    let reported = self.reported(id);
                    let unreported = outside::unreported(
                        &self.repo,
                        &changed,
                        &reported,
                        self.snapshot_store.as_ref(),
                        &before,
                        &after,
                    );
                    let protected_note = if !changed.is_empty() {
                        match guardrails::Guardrails::load(&self.repo) {
                            Ok(Some(g)) => {
                                let hits = g.protected_hits(&changed);
                                (!hits.is_empty()).then(|| format!(
                                    "⚠ guardrail: #{id} modified protected path(s): {} — inspect with /diff {id} or revert with /undo{}",
                                    hits.join(", "), if hits.iter().any(|f| unreported.contains(f)) { " all (includes other changes during the turn)" } else { "" }
                                ))
                            }
                            Err(why) => Some(format!("⚠ guardrail: {why}")),
                            Ok(None) => None,
                        }
                    } else {
                        None
                    };
                    let job = &mut self.jobs[id - 1];
                    job.unreported = unreported;
                    job.changed = changed;
                    job.after = Some(after);
                    if let Some(note) = protected_note {
                        job.push_log(note);
                    }
                    self.persist_folder_patch(id, observed);
                }
                Err(e) => {
                    snapshot_err = Some(e);
                }
            }
        }
        if self.jobs[id - 1].after.is_none()
            && matches!(self.jobs[id - 1].kind, Kind::Agent { write: false, .. })
            && (snapshot_err.is_some()
                || self.jobs[id - 1].before.is_some()
                || !self.jobs[id - 1].touched.is_empty()
                || self.jobs[id - 1].ran)
        {
            match snapshot_err {
                Some(reason) => self.persist_unavailable_folder_patch_reason(id, reason),
                None => self.persist_unavailable_folder_patch(id),
            }
        }
        if matches!(self.jobs[id - 1].kind, Kind::Agent { write: true, .. }) {
            self.persist_copy_patch(id);
        }
        self.close_outside(id);
        self.record_turn_trace(id);
    }

    /// The current provider thread, shortened for the side panel.
    pub fn trace_thread(&self, agent: Agent) -> Option<&str> {
        self.threads.get(&agent).map(|thread| trace::short_thread_id(thread))
    }

    /// Computes recorded lane, native thread and pending peer counts for `agent`.
    pub fn coverage_for(&self, agent: Agent) -> trace::CoverageSummary {
        let lane = self.lane(agent, self.jobs.len() + 1);
        let unheard = self.unheard(agent, &lane).len();
        let active = self.threads.get(&agent).map(String::as_str);
        self.trace.coverage_for(agent.name(), active, self.separate, unheard)
    }

    /// Formatted `/trace` report showing thread lineage, compaction/handoff splits, and per-agent coverage.
    pub fn trace_report(&self, agents: &[Agent]) -> String {
        let names: Vec<&str> = agents.iter().map(|a| a.name()).collect();
        let mut active: HashMap<&str, &str> = HashMap::new();
        let mut unheard: HashMap<&str, usize> = HashMap::new();
        for &agent in agents {
            if let Some(t) = self.threads.get(&agent) {
                active.insert(agent.name(), t.as_str());
            }
            let lane = self.lane(agent, self.jobs.len() + 1);
            unheard.insert(agent.name(), self.unheard(agent, &lane).len());
        }
        let mut view = self.trace.format_trace_view(&names, &active, &unheard, self.separate);
        let (audit, _) = trace::TraceChain::audit(&self.dir);
        if audit.total_spans > 0 {
            let badge = if audit.chain_intact && audit.causal_dag_valid && !audit.provenance_drift_detected {
                "INTACT"
            } else {
                "CHECK FAILED"
            };
            view.push_str(&format!(
                "\n  Causal SHA-256 Chain: {badge} ({} spans · merkle={} · {} uncached in / {} cached / {} out · ringo trace-audit {})",
                audit.total_spans,
                trace::head(&audit.merkle_root, 12),
                audit.total_input_tokens,
                audit.total_cache_read_tokens,
                audit.total_output_tokens,
                self.dir.display()
            ));
        }
        view
    }

    /// Keeps a subscription CLI's reasoning-token report on the turn. Codex's count is a thread total, so only
    /// the increase since the watermark is this turn's. Agy's result replaces the sum of its calls.
    fn record_reasoning(&mut self, id: usize, tokens: u64, scope: parse::ReasoningScope) {
        if id == 0 || id > self.jobs.len() {
            return;
        }
        match scope {
            parse::ReasoningScope::Call => {
                let job = &mut self.jobs[id - 1];
                if !job.reasoning_closed {
                    job.reported_reasoning = Some(job.reported_reasoning.unwrap_or(0).saturating_add(tokens));
                }
            }
            parse::ReasoningScope::ResultTotal | parse::ReasoningScope::ThreadTotal => {
                let job = &mut self.jobs[id - 1];
                let Kind::Agent { agent, write: false } = job.kind else {
                    return;
                };
                let Some(thread) = job
                    .task_thread
                    .as_ref()
                    .or(job.task_resume.as_ref())
                    .or(self.threads.get(&agent))
                else {
                    return;
                };
                let previous = self.reasoning_so_far.insert((agent, thread.clone()), tokens);
                if previous.is_none() && job.task_resume.as_ref() == Some(thread) {
                    return;
                }
                let Some(delta) = tokens.checked_sub(previous.unwrap_or(0)) else {
                    return;
                };
                if scope == parse::ReasoningScope::ResultTotal {
                    job.reported_reasoning = Some(delta);
                    job.reasoning_closed = true;
                } else {
                    job.reported_reasoning = Some(job.reported_reasoning.unwrap_or(0).saturating_add(delta));
                }
            }
        }
    }

    /// Persists a structured `TurnTrace` for completed/failed/stopped agent job `id`.
    fn record_turn_trace(&mut self, id: usize) {
        let Some(job) = self.jobs.get(id.saturating_sub(1)) else {
            return;
        };
        let Kind::Agent { agent, write: false } = job.kind else {
            return;
        };
        if job.title_full.trim() == "/compact" {
            return;
        }
        // A turn refused before dispatch never entered the thread. A lost resume still contributes a split.
        let no_work = matches!(job.status, Status::Failed(_))
            && job.calls == 0
            && job.tokens_so_far() == 0
            && job.steps.is_empty()
            && job.reply().trim().is_empty();
        let uid = self.trace.turn_uid(id);
        let thread_id = job.task_thread.clone().or_else(|| self.threads.get(&agent).cloned());
        let parent_thread_id = if job.resume_lost {
            job.task_resume.clone()
        } else {
            job.fresh_rollback.as_ref().map(|rb| rb.thread.clone())
        };
        let split_reason: Option<String> = if job.resume_lost {
            Some("lost_session".into())
        } else if job.started_fresh && parent_thread_id.is_some() {
            Some("compaction_handoff".into())
        } else {
            None
        };
        let edge = split_reason.as_ref().map(|reason| trace::ThreadEdge {
            agent: agent.name().to_string(),
            from_thread: parent_thread_id.clone(),
            to_thread: if job.resume_lost { None } else { thread_id.clone() },
            at_turn_uid: uid.clone(),
            reason: reason.clone(),
        });
        let split_saved = edge.map_or(Ok(()), |edge| self.trace.record_split(edge, &self.dir));
        if no_work {
            self.trace_diagnostic(split_saved);
            return;
        }
        let steps_failed = job
            .steps
            .iter()
            .filter(|s| parse::StepMeta::from_display(s).is_failed())
            .count();
        let status = match &job.status {
            Status::Done => "done",
            Status::Failed(_) => "failed",
            Status::Cancelled => "stopped",
            Status::Running => "running",
            Status::Lost(_) => "lost",
        }
        .to_string();
        let lane = match job.lane {
            Some(a) => format!("separate:{}", a.name()),
            None => "shared".into(),
        };
        let subagents = job
            .subs
            .iter()
            .map(|s| trace::SubagentTrace {
                id: s.id.clone(),
                label: s.label.clone(),
                ok: s.ended,
            })
            .collect();
        let files_changed = if !job.changed.is_empty() {
            job.changed.clone()
        } else {
            job.touched.iter().cloned().collect()
        };
        let compacted_by_provider = job.compactions > 0;
        let traced: Vec<trace::ThoughtTrace> = job.thoughts.iter().map(trace::ThoughtTrace::from_thought).collect();
        let shown = traced.len().min(trace::MAX_TRACE_THOUGHTS);
        let thoughts_omitted = job.thoughts_omitted.saturating_add((traced.len() - shown) as u32);
        let thought_tokens = traced
            .iter()
            .filter_map(|t| t.tokens)
            .fold(0u64, u64::saturating_add)
            .saturating_add(job.omitted_thought_tokens);
        let (reasoning_tokens, reasoning_source) = trace::reasoning_account(job.reported_reasoning, thought_tokens);
        let thoughts = traced.into_iter().take(shown).collect();
        let trace_entry = trace::TurnTrace {
            uid,
            epoch: self.trace.epoch,
            shell_id: id,
            agent: agent.name().to_string(),
            model: job.model.clone(),
            lane,
            thread_id,
            parent_thread_id,
            started_fresh: job.started_fresh,
            split_reason,
            handoff_from: job.handoff_from,
            asked_by: job.asked_by.as_ref().map(|(by, _)| *by),
            subagents,
            status,
            owner_intent: if job.handoff_from.is_some() {
                String::new()
            } else {
                parse::short(job.title_full.trim(), 180)
            },
            files_read: job.read.iter().take(24).cloned().collect(),
            files_changed,
            steps_total: job.steps.len(),
            steps_failed,
            tokens: job.tokens_so_far(),
            compacted_by_provider,
            unknown_events: job.unknown_events,
            first_unknown_event: job.first_unknown_event.clone(),
            thoughts,
            thoughts_omitted,
            reasoning_tokens,
            reasoning_source,
            patch_sha256: turn_patch::load_record(&job.dir).and_then(|r| r.patch_sha256),
        };
        let turn_saved = self.trace.record_turn(trace_entry.clone(), &self.dir);
        trace_bridge::emit_subscription_turn_spans(&self.dir, agent, job, &trace_entry, compacted_by_provider);
        self.trace_diagnostic(split_saved);
        self.trace_diagnostic(turn_saved);
    }

    fn record_trace_split(
        &mut self,
        agent: Agent,
        from_thread: Option<String>,
        to_thread: Option<String>,
        at_turn_uid: String,
        reason: String,
    ) {
        let result = self.trace.record_split(
            trace::ThreadEdge {
                agent: agent.name().to_string(),
                from_thread,
                to_thread,
                at_turn_uid,
                reason,
            },
            &self.dir,
        );
        self.trace_diagnostic(result);
    }

    fn trace_diagnostic(&mut self, result: std::io::Result<()>) {
        if let Err(e) = result {
            self.record_diagnostic(
                "thread-trace",
                format!("could not write {}: {e}", self.dir.join(trace::TRACE_FILE).display()),
            );
        }
    }

    /// Acknowledge a prepared task assignment after provider-backed activity. A process spawn, thread initialization or
    /// clean exit alone does not get here. Failed persistence leaves the previous cursor intact for the next turn.
    fn acknowledge_assignment(&mut self, id: usize) {
        let Some(prepared) = self.jobs[id - 1].task_assignment.take() else {
            return;
        };
        let Kind::Agent { agent, .. } = self.jobs[id - 1].kind else {
            return;
        };
        // Only the thread this turn resumed may stand in for an unobserved thread id; a fresh turn's activity must
        // never acknowledge an older conversation's cursor.
        let thread = self.jobs[id - 1]
            .task_thread
            .clone()
            .or(self.jobs[id - 1].task_resume.clone());
        let Some(thread) = thread else {
            self.jobs[id - 1].task_assignment = Some(prepared); // a native activity note can supply it later
            return;
        };
        let full = prepared.manifest.kind == task_assignment::AssignmentKind::Full;
        let refreshing = full && self.compacted_threads.contains(&(agent, thread.clone()));
        // On a conversation compacted earlier, every task's cursor there must be gone before the marker may clear: a
        // failed removal at compaction time is retried first (under the same per-task cursor locks). If it fails again,
        // nothing is acknowledged and the marker stays, so every task's next turn on this conversation is complete.
        let mut stale = None;
        let result = self.task_store().map_err(|e| e.to_string()).and_then(|store| {
            let task = store.load(&prepared.manifest.task_id).map_err(|e| e.to_string())?;
            let assignments =
                task_assignment::AssignmentStore::new(&self.root, &task.repository).map_err(|e| e.to_string())?;
            if refreshing && let Err(why) = assignments.invalidate_thread(agent.name(), &thread) {
                stale = Some(why.to_string());
                return Ok(());
            }
            assignments
                .acknowledge(&task, agent.name(), &thread, &prepared.manifest.assignment_id)
                .map_err(|e| e.to_string())
        });
        match result {
            Ok(()) if stale.is_some() => {
                let why = stale.unwrap_or_default();
                self.jobs[id - 1].push_log(format!("task assignment was not acknowledged: this conversation was compacted and \
                                                    its task assignment cursors still could not be invalidated ({why}); \
                                                    every task's next turn on it sends complete owner state again"));
            }
            // A complete assignment acknowledged on a conversation compacted earlier is the refresh it was owed, once
            // no other task's cursor on it survives.
            Ok(()) if refreshing => {
                self.compacted_threads.remove(&(agent, thread.clone()));
                if let Some(t) = self.jobs[id - 1].optimization_telemetry.as_mut() {
                    t.confirm_context_delivery("assignment_acknowledged");
                }
                if let Some(pending) = self.jobs[id - 1].pending_task_validator.take() {
                    self.task_validators.insert(
                        (agent, pending.task_id),
                        ConfirmedTaskValidator {
                            validator: pending.validator,
                            native_thread: thread,
                            delivered: pending.delivered,
                            projection: pending.projection,
                        },
                    );
                }
            }
            Ok(()) => {
                if let Some(t) = self.jobs[id - 1].optimization_telemetry.as_mut() {
                    t.confirm_context_delivery("assignment_acknowledged");
                }
                if let Some(pending) = self.jobs[id - 1].pending_task_validator.take() {
                    self.task_validators.insert(
                        (agent, pending.task_id),
                        ConfirmedTaskValidator {
                            validator: pending.validator,
                            native_thread: thread,
                            delivered: pending.delivered,
                            projection: pending.projection,
                        },
                    );
                }
            }
            Err(why) => {
                // Do not retry every event in this turn: the durable cursor is authoritative and unadvanced. The next
                // assignment preparation will repeat the still-pending state.
                self.jobs[id - 1].push_log(format!(
                    "task assignment was not acknowledged: {why}; its state will be included again next turn"
                ));
            }
        }
    }

    /// Track B for turn `id` on a selected task (opt-in: `gateway_orchestrator` or `tools_mcp`). Starts the turn's
    /// activation telemetry and, with the orchestrator on, returns the reference block to put into the prompt
    /// (with its trailing blank line), or `None`. It runs after the assignment is published, so evidence this turn
    /// registered is readable. What the resumed conversation was already given (its confirmed validator and the
    /// `(evidence_id, digest)` pairs delivered on it) is not sent again. `room` is what the owner's prompt ceiling
    /// leaves: a block that does not fit is left out, never clipped, and the turn is not refused for it.
    /// `scope` is the turn's assignment and the evidence it grants: only granted evidence is read, and the
    /// `ringo_tools` mount is bound to that assignment. Without a known scope neither the block nor the mount happens.
    #[allow(clippy::too_many_arguments)]
    fn track_b_task_turn(
        &mut self,
        id: usize,
        agent: Agent,
        name: &str,
        task: &task::Task,
        scope: Option<(String, BTreeSet<String>)>,
        resume: Option<&str>,
        prompt: &str,
        room: Option<usize>,
    ) -> Option<String> {
        let (assignment_id, grant) = match scope {
            Some(scope) if self.gateway_orchestrator => scope,
            scope => {
                let mut telemetry =
                    gateway::telemetry::OptimizationTelemetry::new(name, self.mode.name(), Some(task.id.clone()));
                match scope {
                    Some((assignment_id, _)) => telemetry.assignment_id = Some(assignment_id),
                    None => telemetry.fallbacks.push("assignment_grant_unavailable".into()),
                }
                if !self.gateway_orchestrator {
                    telemetry.fallbacks.push("orchestrator_off".into());
                }
                self.jobs[id - 1].optimization_telemetry = Some(telemetry);
                return None;
            }
        };
        // Only the same resumed, uncompacted native thread carries what an earlier turn confirmed it was given.
        let prior = resume
            .filter(|thread| !self.compacted_threads.contains(&(agent, thread.to_string())))
            .and_then(|thread| {
                self.task_validators
                    .get(&(agent, task.id.clone()))
                    .filter(|confirmed| confirmed.native_thread == thread)
            });
        let prior_validator = prior.map(|confirmed| confirmed.validator.clone());
        let prior_projection = prior.and_then(|confirmed| confirmed.projection.clone());
        let mut delivered = prior.map(|confirmed| confirmed.delivered.clone()).unwrap_or_default();
        let mut orch = gateway::orchestrator::orchestrate_task_turn_with_projection(
            &self.root,
            task,
            name,
            self.mode.name(),
            prompt,
            prior_validator.as_deref(),
            prior_projection.as_ref(),
            &delivered,
            &grant,
        );
        orch.telemetry.assignment_id = Some(assignment_id);
        let block = orch.evidence_block.take().map(|block| format!("{block}\n\n"));
        if let Some(over) = block
            .as_ref()
            .filter(|block| room.is_some_and(|room| block.len() > room))
        {
            // Left out whole. The thread's confirmed validator stays as it was, so a later turn reads the task again
            // and can still offer what this one could not fit.
            orch.telemetry.fallbacks.push(format!("prompt_ceiling:{}", over.len()));
            orch.telemetry.delivered_evidence.clear();
            orch.telemetry.delivered_bytes = 0;
            self.jobs[id - 1].optimization_telemetry = Some(orch.telemetry);
            return None;
        }
        delivered.extend(
            orch.telemetry
                .delivered_evidence
                .iter()
                .map(|e| (e.evidence_id.clone(), e.digest.clone())),
        );
        if let Some(validator) = orch.updated_validator {
            self.jobs[id - 1].pending_task_validator = Some(PendingTaskValidator {
                task_id: task.id.clone(),
                validator,
                delivered,
                projection: orch.task_projection,
            });
        }
        self.jobs[id - 1].optimization_telemetry = Some(orch.telemetry);
        block
    }

    /// The provider compacted turn `id`'s root conversation in place (`Note::Compacted`). Its summary is opaque, so
    /// owner task state delivered on that conversation is no longer known to be retained: an assignment this turn
    /// prepared and has not yet had acknowledged is never acknowledged now (it was sent before the compaction), and
    /// every acknowledgement cursor of this agent on the conversation is removed on disk, so the NEXT turn that
    /// prepares an assignment there sends the complete owner state, at the same task revision too. The conversation
    /// itself goes on (no reset), and its token accounting is untouched. Nothing is re-injected into the provider's
    /// current turn: that is opaque to Ringo, so this is a next-turn refresh, not a real-time restoration.
    fn native_compacted(&mut self, id: usize) {
        let Kind::Agent { agent, .. } = self.jobs[id - 1].kind else {
            return;
        };
        let job = &mut self.jobs[id - 1];
        if !job.native_compaction_expected {
            job.push_log(format!(
                "warning: {} ran native compaction despite Ringo compaction being active; next turn will re-sync full owner state",
                agent.name()
            ));
        }
        job.pending_task_validator = None;
        let dropped = job.task_assignment.take();
        if let Some(prepared) = &dropped {
            job.push_log(format!(
                "the provider compacted the conversation before assignment {} was acknowledged: it is \
                                  not counted as retained",
                prepared.manifest.assignment_id
            ));
        }
        let Some(thread) = job.task_thread.clone().or(job.task_resume.clone()) else {
            self.task_validators.retain(|(a, _), _| *a != agent);
            return;
        };
        self.compacted_threads.insert((agent, thread.clone()));
        self.task_validators
            .retain(|(a, _), v| !(*a == agent && v.native_thread == thread));
        let invalidated = self.task_store().and_then(|store| {
            task_assignment::AssignmentStore::new(&self.root, store.repository())
                .and_then(|assignments| assignments.invalidate_thread(agent.name(), &thread))
                .map_err(|e| e.to_string())
        });
        let job = &mut self.jobs[id - 1];
        match invalidated {
            Ok(0) if dropped.is_none() => {}
            Ok(n) => job.push_log(format!("native compaction: {n} task assignment cursor(s) on this conversation invalidated; \
                                           the next turn re-sends the complete owner task state (this turn is not restored)")),
            Err(why) => job.push_log(format!("native compaction: the task assignment cursors could not be invalidated on disk \
                                              ({why}); this session still sends complete owner task state next turn")),
        }
    }

    /// Has `wake` called when a job has something for `pump`, so a front end can sleep until then. It is called from
    /// the jobs' own threads: it should only signal. An agent's question to another agent arrives as a file, so while
    /// `wants_looking_at` a front end still calls `pump` now and then.
    pub fn on_event(&self, wake: impl Fn() + Send + Sync + 'static) {
        self.tx.on_event(Arc::new(wake));
    }

    /// Whether a running turn may leave something for `pump` that no event announces.
    pub fn wants_looking_at(&self) -> bool {
        self.jobs.iter().any(|j| j.running())
    }

    /// Reads this folder's changes apart from the session, from any thread.
    pub fn change_reader(&self) -> change_reader::ChangeReader {
        change_reader::ChangeReader::new(self.snapshot_store.clone(), self.dir.join("changes.index"))
    }

    /// Folds pending events into the jobs; true when anything changed.
    /// Hold the computer awake while a backend process runs and the owner is not the one being waited on.
    fn keep_awake(&mut self) {
        let wanted = self
            .jobs
            .iter()
            .any(|j| j.running() && j.pid.is_some() && j.asks.is_empty());
        let line = self.awake.as_mut().and_then(|a| a.tick(wanted, Instant::now()));
        self.say_awake(line);
    }

    /// Gives a keep-awake warning to the job that is running. With none running (the helper died during the grace
    /// after the last turn, and the hold is then given up for the session) the warning is kept, and the next job to
    /// start gets it in its log, so the owner is not left with no hold and no reason.
    fn say_awake(&mut self, line: Option<String>) {
        let Some(line) = line else { return };
        match self.jobs.iter_mut().rev().find(|j| j.running()) {
            Some(job) => job.push_log(line),
            None => self.awake_note = Some(line),
        }
    }

    /// Retires idle warm agent subprocesses whose TTL has elapsed, freeing memory proactively
    /// while the shell sits idle.
    fn reap_idle_warm(&mut self) {
        for (_, why) in self.warm.reap_idle() {
            self.record_diagnostic("warm", why);
        }
    }

    /// Earliest background timer owned by the session (sleep-inhibitor grace release or warm-pool
    /// idle reaping), so the TUI event loop can sleep until needed instead of polling.
    pub fn next_idle_deadline(&self) -> Option<Instant> {
        [
            self.awake.as_ref().and_then(|a| a.next_expiry()),
            self.warm.next_idle_expiry(),
            self.next_transfer_deadline(),
            self.next_look_behind(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Stops an ACP turn whose agent has not taken its prompt within `ACP_START_LIMIT`, and a Codex turn that has been
    /// retrying for `CODEX_RETRY_STALL` with no progress at `now`, with its last error as the failure. The parser counts
    /// the same ten minutes when another retry error arrives; this is the look from outside for the turn that retries
    /// and then says nothing more. `now` is a parameter so a test can say what time it is.
    pub fn check_retry_stalls(&mut self, now: Instant) {
        for job in self.jobs.iter_mut().filter(|j| j.running()) {
            let Some(pid) = job.pid else { continue };
            let acp = job.speaks_acp();
            let limit = match acp {
                true => limits::ACP_START_LIMIT,
                false => limits::codex_retry_stall(),
            };
            let stalled = {
                let mut w = job.retry.lock().unwrap_or_else(|e| e.into_inner());
                match w.since {
                    Some(since) if !w.done && w.stalled.is_none() && now.saturating_duration_since(since) >= limit => {
                        let message = match acp {
                            true => format!(
                                "the agent did not start its turn within {} s: check that its command speaks ACP and \
                                 that it is signed in",
                                limit.as_secs()
                            ),
                            false => limits::retry_stall_message_for(limit, &w.last),
                        };
                        w.stalled = Some(message.clone());
                        w.stopped_at.get_or_insert(now);
                        // still under the lock: the process cannot have been reaped, so its pid is still its own
                        stop_group(pid, Duration::from_secs(3), false);
                        Some(message)
                    }
                    _ => None,
                }
            };
            if let Some(message) = stalled {
                job.announce_stop(message);
            }
        }
    }

    pub fn pump(&mut self) -> bool {
        let mut changed = self.take_asks() | self.take_tasks();
        self.keep_awake();
        self.mark_access();
        self.hold_claude();
        self.reap_idle_warm();
        changed |= self.look_behind();
        while let Some(why) = self.extractor.as_ref().and_then(slm_delta::Extractor::failure) {
            self.record_diagnostic("slm-delta", why);
            changed = true;
        }
        while let Ok(event) = self.rx.try_recv() {
            changed = true;
            match event {
                Event::Ended(id, status) => {
                    let job = &mut self.jobs[id - 1];
                    let reply = job.reply(); // read once, for the route, the conversation and the job's last line
                    if matches!(&job.kind, Kind::Ringo { command } if command == "ask") && status == Status::Done {
                        // The ask prompt answers a task with one line, `ROUTE: edit|read|review|research`.
                        if let Some(route) = reply.trim().strip_prefix("ROUTE:") {
                            // the route word alone: "ROUTE: edit." or a line of reasons after it still starts the task
                            let word = route.split(|c: char| !c.is_ascii_alphabetic()).find(|w| !w.is_empty());
                            self.routed.push_back((id, word.unwrap_or("").to_lowercase()));
                        }
                    }
                    if matches!(job.kind, Kind::Ringo { .. }) {
                        let report = job.dir.join("work").join("report.json");
                        if !reply.is_empty() {
                            job.push(Said::Reply(reply.clone()));
                        } else if let Ok(text) = fs::read_to_string(&report) {
                            let state = serde_json::from_str::<serde_json::Value>(&text)
                                .ok()
                                .and_then(|v| v.get("status").and_then(|s| s.as_str()).map(str::to_string));
                            job.push_log(format!("work {}: {}", state.unwrap_or_default(), report.display()));
                        }
                    }
                    self.end_with(id, status, reply);
                }
                Event::Diagnostic(source, detail) => {
                    self.record_diagnostic(source, detail);
                }
                Event::Note(id, Note::Session(session)) => {
                    if let Kind::Agent { agent, write: false } = self.jobs[id - 1].kind
                        && let Some(old_sid) = self.pending_fork.get(&agent).cloned()
                    {
                        if session == old_sid {
                            self.jobs[id - 1].announce_stop(
                                "claude returned the parent session id instead of a forked session; stopping to protect the parent conversation".into(),
                            );
                            let _ = self.kill(id);
                            continue;
                        }
                        self.pending_fork.remove(&agent);
                    }
                    self.jobs[id - 1].task_thread = Some(session.clone());
                    if let Kind::Agent { agent, write: false } = self.jobs[id - 1].kind {
                        self.threads.insert(agent, session);
                    }
                }
                Event::Note(id, Note::Permission(p)) => {
                    let root = self.copy_of(id).unwrap_or_else(|| self.repo.clone());
                    let job = &self.jobs[id - 1];
                    let codex = matches!(job.kind, Kind::Agent { agent, .. } if agent.spec().adapter == Adapter::Codex);
                    let mut p = p;
                    if p.tool == parse::WORK {
                        let root = workbench::tree::canonical(&root).unwrap_or(root);
                        let state = self.jobs[id - 1].leave.is_some().then(|| self.state_of(id)).flatten();
                        p = parse::work_permission(p.id, &p.input, &root, state.as_deref());
                        let later = self.changes_what_runs_later(id, &p, &root);
                        if self.asks_each(id) || later {
                            p.with_edits(&root, state.as_deref());
                        }
                        if later {
                            p.rule.clear(); // a rule here is for a whole folder
                        }
                        if codex {
                            p.kind = parse::PermissionKind::CodexElicitation;
                        }
                    } else if self.firm_access && EDITS.contains(&p.tool.as_str()) && !self.is_plain_file_here(id, &p) {
                        // a yes for the session is for this file, and one for edits is not for it
                        let file = named_file(&p).map(|f| resolved(&root.join(f)));
                        p.rule = file.map_or(String::new(), |f| format!("Edit({})", f.display()));
                    }
                    if p.is_question() {
                        if !job.questions_enabled
                            || !job.planning
                            || job.talk
                            || job.helper.is_some()
                            || job.asked_by.is_some()
                        {
                            self.send_question_answer(id, &p, None);
                            self.jobs[id - 1]
                                .push_log(format!("refused question (not allowed in this turn): {}", p.what));
                        } else {
                            let job = &mut self.jobs[id - 1];
                            job.push_log(format!("asks a question: {}", p.what));
                            job.activity = "waiting for your answer".into();
                            job.asks.push_back(p);
                        }
                    } else if job.planning {
                        self.answer(
                            id,
                            &p,
                            false,
                            "refused (a /plan turn is read-only and may only ask questions)",
                        );
                    } else if codex
                        && p.kind == parse::PermissionKind::CodexElicitation
                        && !(job.judged || self.firm_access && job.codex_asks)
                    {
                        self.answer(
                            id,
                            &p,
                            false,
                            "refused (this turn was not started so that Codex may ask)",
                        );
                    } else if codex
                        && matches!(
                            p.kind,
                            parse::PermissionKind::CodexCommandApproval | parse::PermissionKind::CodexFileApproval
                        )
                        && !job.codex_asks
                    {
                        self.answer(id, &p, false, "refused (this Codex turn is not in ask mode)");
                    } else if !p.wants.secrets.is_empty() {
                        let job = &self.jobs[id - 1];
                        let total_steps = workbench::script::parse(&workbench::gate::steps_of(&p.input)).len();
                        let refuse = if total_steps != 1 || p.wants.secrets.len() != 1 {
                            Some("refused: a `run --secret` step must be the only step in its `do` call".to_string())
                        } else if let Some(why) = p
                            .wants
                            .secrets
                            .iter()
                            .find_map(|s| secrets::refusal(&s.name, &s.command))
                        {
                            Some(why.into())
                        } else if self.mode == Mode::Read {
                            Some("refused: read mode cannot ask for secrets".into())
                        } else if job.helper.is_some() || job.asked_by.is_some() {
                            Some("refused: helpers and peer turns cannot ask for secrets".into())
                        } else if job.scheduled || self.scheduled_closed {
                            Some("refused: scheduled runs cannot ask for secrets".into())
                        } else if !(self.native_tools || self.judges()) {
                            Some("refused: `run --secret` requires RINGO_NATIVE_TOOLS".into())
                        } else {
                            #[cfg(unix)]
                            {
                                job.secret_broker
                                    .is_none()
                                    .then(|| "refused: secret runner is not available for this turn".into())
                            }
                            #[cfg(not(unix))]
                            {
                                Some("refused: `run --secret` requires Unix domain sockets in this build".into())
                            }
                        };
                        if let Some(why) = refuse {
                            self.refuse_secret(id, &p, &why);
                        } else {
                            // without a sandbox nothing keeps the command from the network, whatever the settings say
                            let boxed = self.jobs[id - 1].leave.as_ref().is_some_and(|l| l.boxed);
                            let net = match (boxed, self.access(id).net) {
                                (false, _) => "yes (it runs outside a sandbox)",
                                (true, true) => "yes",
                                (true, false) => "no",
                            };
                            let ask = &p.wants.secrets[0];
                            let why = ask.why.as_deref().unwrap_or("not said");
                            // The command is last and on lines of its own, so that nothing in it passes for Ringo's words.
                            p.what = format!(
                                "secret: {}\nwhy: {why}\nnetwork: {net}\nRingo hides the value from the output, but the command, \
                                 or a script it runs, can still keep it, send it on or show it in another form.\ncommand:\n{}",
                                ask.name, ask.command,
                            );
                            p.rule.clear();
                            let job = &mut self.jobs[id - 1];
                            job.push_log(format!("asks for secret {}: {}", ask.name, ask.command));
                            job.activity = format!("waiting for secret: {}", ask.name);
                            job.asks.push_back(p);
                        }
                    } else if !p.wants.schedules.is_empty() {
                        match self.schedule_shown(id, &p) {
                            Err(why) => self.refuse_schedule(id, &p, &why),
                            Ok(shown) => {
                                p.what = shown;
                                p.rule.clear();
                                let job = &mut self.jobs[id - 1];
                                job.push_log(format!("suggests a schedule: {}", parse::short(&p.wants.said(), 200)));
                                job.activity = "waiting for you: a schedule".into();
                                job.asks.push_back(p);
                            }
                        }
                    } else if self.firm_access
                        && self.mode_of(id) == Mode::Read
                        && match p.tool == parse::WORK {
                            // a local model's does not
                            true => self.is_local(id) && !self.only_looks(id, &p),
                            false => !RINGOS_OWN.contains(&p.tool.as_str()),
                        }
                    {
                        // a turn that began with more; Ringo's own tool looks at the mode itself
                        self.send_said(id, &p, false, "The owner has this turn only read from here on.");
                        self.note_answer(id, &p, false, "refused (read mode)");
                    } else if self.judges() && p.tool == parse::WORK && p.wants.is_empty() {
                        // looking, and edits the tool holds to the workspace: nothing to ask, and its steps are logged
                        self.send_answer(id, &p, true);
                    } else if let Some(said) = self.may(id, &p) {
                        match said {
                            "" => {
                                // A plain run can still leave the sandbox under a configured allow rule.
                                if self.mode != Mode::Read
                                    && p.wants
                                        .commands
                                        .iter()
                                        .any(|c| workbench::gate::goes_ahead(&c.command, &self.free_rules))
                                {
                                    self.keep_what_changes(id, &p);
                                }
                                self.send_answer(id, &p, true);
                            }
                            said => self.answer_by(id, &p, said),
                        }
                    } else {
                        // The whole request in the job's log too, where a long one can be read before answering.
                        let job = &mut self.jobs[id - 1];
                        job.push_log(format!("asks before it acts: {}", p.what));
                        if p.tool == parse::WORK {
                            job.activity = p.waits_for();
                        }
                        job.asks.push_back(p);
                    }
                }
                Event::Note(id, Note::Withdraw(request)) => {
                    let job = &mut self.jobs[id - 1];
                    let before = job.asks.len();
                    job.asks.retain(|q| q.id != request);
                    if job.asks.len() < before {
                        job.push_log(format!("withdrawn request {request}"));
                        if job.asks.is_empty() {
                            job.activity = "working".into();
                        }
                    }
                }
                Event::Note(id, Note::Unserved(request)) => {
                    let line = serde_json::json!({"type": "control_response", "response": {"subtype": "error",
                        "request_id": request, "error": "Ringo does not serve this request"}});
                    if let Some(input) = &self.jobs[id - 1].input {
                        let _ = input.send(Some(format!("{line}\n")));
                    }
                }
                Event::Note(id, Note::ReasoningReported { tokens, scope }) => {
                    self.record_reasoning(id, tokens, scope);
                }
                Event::Note(id, note) => {
                    if let Note::Turn { thread, .. } = &note {
                        self.jobs[id - 1].task_thread = Some(thread.clone());
                    }
                    // Turn and thread creation identify the conversation but are not delivery: a turn that is
                    // created and then fails before its first model request must leave the assignment pending.
                    // A model action is delivery; usage is judged below, where this turn's own increment is known —
                    // a resumed thread's unchanged cumulative total is history, not work.
                    let acted = note_acknowledges_delivery(&note);
                    let mut used = false;
                    let compacted = matches!(note, Note::Compacted);
                    let copy = self.copy_of(id);
                    // what a helper does to files is a part of the turn it helps
                    let mut helped = None;
                    let job = &mut self.jobs[id - 1];
                    let so_far = matches!(note, Note::TokensSoFar(_));
                    match note {
                        Note::Session(_) => {}
                        // Handled before this match, where the session watermark can move with the job.
                        Note::ReasoningReported { .. } => {}
                        Note::Activity { node: None, text } => job.activity = text,
                        Note::Activity { node: Some(node), text } => {
                            if let Some(sub) = job.subs.iter_mut().find(|s| s.id == node) {
                                sub.activity = text;
                            }
                        }
                        Note::Log(line) => job.push_log(line),
                        Note::Reply(text) => {
                            if job.first_token.is_none() && !text.is_empty() {
                                job.first_token = Some(job.started.elapsed());
                            }
                            job.push(Said::Reply(text));
                        }
                        Note::Partial(text) => {
                            if job.first_token.is_none() && !text.is_empty() {
                                job.first_token = Some(job.started.elapsed());
                            }
                            job.push(Said::Partial(text));
                        }
                        Note::Thought(thought) => {
                            job.thought_time += thought.duration;
                            if thought.worth_a_row() {
                                job.push(Said::Thought(thought.line()));
                            }
                            if job.thoughts.len() < MAX_JOB_THOUGHTS {
                                job.thoughts.push(thought);
                            } else {
                                job.thoughts_omitted = job.thoughts_omitted.saturating_add(1);
                                job.omitted_thought_tokens = job.omitted_thought_tokens.saturating_add(thought.tokens);
                            }
                        }
                        Note::Step(text) => job.push(Said::Step(text)),
                        Note::Printed(text) => job.push(Said::Printed(text)),
                        Note::Looked { kind, text } => job.push(Said::Looked(kind, text)),
                        Note::Subagent { id: sub, label } => {
                            job.activity = format!("started subagent {label}");
                            job.subs.push(Sub {
                                id: sub,
                                label,
                                activity: "starting".into(),
                                ended: None,
                            });
                        }
                        Note::SubagentEnd { id: sub, ok } => {
                            if let Some(s) = job.subs.iter_mut().find(|s| s.id == sub) {
                                s.ended = Some(ok);
                            }
                        }
                        Note::Model(model) => job.model = Some(model),
                        Note::CliVersion(version) => job.cli_version = Some(version),
                        Note::Uncounted => job.uncounted += 1,
                        Note::Tokens(t) | Note::TokensSoFar(t) => {
                            // A resumed Codex or agy turn reports its conversation's usage so far (Codex 16,829
                            // then 34,835 input tokens for a one-word follow-up; agy 6,981 then 14,260), so only
                            // what this turn added is counted. Claude reports each run on its own, and where it
                            // cannot (`TokensSoFar`) its total is counted the same way. A running total never
                            // falls, so a result without usage (zero) keeps the last one.
                            job.counted = true;
                            // A cumulative total only proves this turn worked when this process has already seen the
                            // thread's earlier total. A watermark restored from a kept file can be behind a turn that
                            // crashed after the provider advanced, so the first report after a restart is history, not
                            // evidence; a model action or reply acknowledges that turn instead.
                            let mut trusted = true;
                            let mut unknown_fork = false;
                            let t = match job.kind {
                                Kind::Agent { agent, write: false }
                                    if so_far || matches!(agent.spec().adapter, Adapter::Codex | Adapter::Agy) =>
                                {
                                    let key = (agent, self.threads.get(&agent).cloned().unwrap_or_default());
                                    // taken off in either case: a live count may have marked this turn already,
                                    // and the next one is counted from the total this one leaves
                                    let first = self.unknown_usage_fork.remove(&key);
                                    if job.unknown_fork_turn || first {
                                        job.unknown_fork_turn = true;
                                        let before = self.usage_so_far.get(&key).copied().unwrap_or_default();
                                        if t.total() >= before.total() {
                                            self.usage_so_far.insert(key.clone(), t);
                                        }
                                        self.usage_synced.insert(key);
                                        unknown_fork = true;
                                        job.counted = false;
                                        job.live = Tokens::default();
                                        Tokens::default()
                                    } else {
                                        let known = self.usage_synced.contains(&key);
                                        let before = self.usage_so_far.get(&key).copied().unwrap_or_default();
                                        if t.total() >= before.total() {
                                            self.usage_so_far.insert(key.clone(), t);
                                        }
                                        // Observed here from now on: a later delta in this turn is a real increment.
                                        self.usage_synced.insert(key);
                                        trusted = known;
                                        // agy tells each model call's own count as it goes (`Live`), and an agy
                                        // turn takes no line while it works, so one result ends it: the calls
                                        // summed are the turn's own, whatever total was kept. A total kept before
                                        // agy's cache reads were counted in full (2026-11-14) holds too few of
                                        // them, and taking it off would count the conversation's earlier cache
                                        // reads in this turn again. A turn whose calls told no count is still
                                        // counted by what its total added.
                                        if matches!(agent.spec().adapter, Adapter::Agy) && job.live.total() > 0 {
                                            job.live
                                        } else {
                                            t.since(before)
                                        }
                                    }
                                }
                                // a job with a conversation of its own (a write job) can still report its total
                                // more than once: a line the owner sent while it worked ends in a result of its own. A
                                // helper that is asked more goes on with a conversation that has a total already
                                Kind::Agent { agent, write }
                                    if so_far
                                        || (write || job.helper.is_some())
                                            && matches!(agent.spec().adapter, Adapter::Codex | Adapter::Agy) =>
                                {
                                    let before = job.so_far;
                                    if t.total() >= before.total() {
                                        job.so_far = t;
                                    }
                                    t.since(before)
                                }
                                _ => t,
                            };
                            if !unknown_fork {
                                job.tokens.add(t);
                            }
                            // Only usage this turn added proves the model worked. A resumed Codex or agy report
                            // that repeats the thread's earlier total adds nothing, and a first report after a
                            // restart may be history the restored watermark missed.
                            if !unknown_fork && t.total() > 0 {
                                if trusted {
                                    used = true;
                                }
                                // the turn's own count replaces what its messages said; a result without one (an
                                // error result) keeps them
                                job.live = Tokens::default();
                            }
                        }
                        Note::Live(t) => {
                            let unknown_fork = job.unknown_fork_turn
                                || matches!(
                                    job.kind,
                                    Kind::Agent { agent, write: false }
                                        if matches!(agent.spec().adapter, Adapter::Codex)
                                            && self.unknown_usage_fork.contains(&(
                                                agent,
                                                self.threads.get(&agent).cloned().unwrap_or_default()
                                            ))
                                );
                            if unknown_fork {
                                job.unknown_fork_turn = true;
                                job.live = Tokens::default();
                                continue;
                            }
                            job.counted = true;
                            // Codex's live total is its thread's so far (its updates carry the earlier turns of a
                            // resumed conversation), so the turn's own is told the same way its final count is.
                            // Claude's and agy's totals are each run's own already. A live total is delivery evidence
                            // only when this process already knew the thread's earlier total; after a restart the
                            // restored watermark can lag a crashed turn, so a model action or reply settles it.
                            let mut trusted = true;
                            job.live = match job.kind {
                                Kind::Agent { agent, write: false }
                                    if matches!(agent.spec().adapter, Adapter::Codex) =>
                                {
                                    let key = (agent, self.threads.get(&agent).cloned().unwrap_or_default());
                                    trusted = self.usage_synced.contains(&key);
                                    let before = self.usage_so_far.get(&key).copied().unwrap_or_default();
                                    t.since(before)
                                }
                                Kind::Agent { agent, write: true }
                                    if matches!(agent.spec().adapter, Adapter::Codex) =>
                                {
                                    t.since(job.so_far)
                                }
                                _ => t,
                            };
                            // A live total that equals the thread's earlier one added nothing this turn.
                            if trusted && job.live.total() > 0 {
                                used = true;
                            }
                            // The turn's tokens so far (final counts plus live ones: a line the owner sends while
                            // it works ends in a final count of its own, and the live count starts again from 0)
                            // past the next line: a warning in its log, with /kill named.
                            let so_far = job.tokens_so_far();
                            let next = if job.warned == 0 { LIVE_WARN_AT } else { job.warned * 2 };
                            if so_far >= next {
                                let mut line = next;
                                while so_far >= line * 2 {
                                    line *= 2;
                                }
                                job.warned = line;
                                let who = match job.kind {
                                    Kind::Agent { agent, .. } => agent.name(),
                                    Kind::Ringo { .. } => "ringo",
                                };
                                job.push_log(format!("⚠ {who}'s turn has used {} tokens so far and goes on. /kill {} stops it if it is wandering; the next warning is at {}.",
                                                     fmt_k(so_far), job.id, fmt_k(line * 2)));
                            }
                        }
                        Note::Window(n) => {
                            if let Kind::Agent { agent, write: false } = job.kind {
                                self.windows.insert(agent, n);
                            }
                        }
                        Note::Context(n) => {
                            if let Kind::Agent { agent, write: false } = job.kind {
                                self.context.insert(agent, n);
                                // the first call of a new conversation read the fixed base plus what was sent
                                if job.fresh_thread && !job.measured && n > 0 {
                                    job.measured = true;
                                    let bases = self.bases.entry(agent).or_default();
                                    let base = n.saturating_sub(job.sent_bytes / 4).max(1_000);
                                    job.first_base = Some(base);
                                    bases.push_back(base);
                                    while bases.len() > 3 {
                                        bases.pop_front();
                                    }
                                }
                            }
                        }
                        Note::Call => job.calls += 1,
                        Note::CallInput(n) => job.call_inputs.push(n),
                        Note::OpeningCache { read, write } if job.calls == 0 => {
                            job.opening_cache = read.zip(write);
                        }
                        Note::OpeningCache { .. } => {}
                        Note::OpeningCacheTtl {
                            ephemeral_5m,
                            ephemeral_1h,
                        } if job.calls == 0 => {
                            job.opening_ephemeral_5m = ephemeral_5m;
                            job.opening_ephemeral_1h = ephemeral_1h;
                        }
                        Note::OpeningCacheTtl { .. } => {}
                        Note::InitMeta { tools, mcp, plugins } => {
                            job.init_tools_count = tools;
                            job.init_mcp_count = mcp;
                            job.init_plugins_count = plugins;
                        }
                        Note::Overage { using_overage, status } => {
                            job.using_overage = using_overage.or(job.using_overage);
                            if status.is_some() {
                                job.overage_status = status;
                            }
                        }
                        Note::Touched(path) => {
                            let cwd = copy.clone().unwrap_or_else(|| self.repo.clone());
                            let path = Path::new(&path);
                            let rel = path
                                .strip_prefix(&cwd)
                                .or_else(|_| path.strip_prefix(cwd.canonicalize().unwrap_or_default()))
                                .unwrap_or(path);
                            let rel = rel.to_string_lossy().into_owned();
                            job.touched.insert(rel.clone());
                            helped = Some(Some(rel));
                        }
                        Note::Read(path) => {
                            let cwd = copy.clone().unwrap_or_else(|| self.repo.clone());
                            let path = Path::new(&path);
                            // The agents' own session files and Ringo's state say nothing of the work (/tmp stays).
                            let at = resolved(&cwd.join(path));
                            let provider_state = [
                                self.home.join(".claude").join("projects"),
                                self.codex_home.join("sessions"),
                            ]
                            .iter()
                            .any(|dir| at.starts_with(resolved(dir)));
                            // Write jobs keep their project worktree under the state root.
                            let ringo_state = at.starts_with(resolved(&self.root))
                                && !copy.as_ref().is_some_and(|wt| at.starts_with(resolved(wt)));
                            if !provider_state && !ringo_state {
                                let rel = path
                                    .strip_prefix(&cwd)
                                    .or_else(|_| path.strip_prefix(cwd.canonicalize().unwrap_or_default()))
                                    .unwrap_or(path)
                                    .to_string_lossy()
                                    .into_owned();
                                job.read.retain(|r| *r != rel);
                                job.read.push(rel);
                                if job.read.len() > READ_FILES {
                                    job.read.remove(0);
                                }
                            }
                        }
                        Note::Ran => {
                            job.ran = true;
                            helped = Some(None);
                        }
                        Note::Command(command) => job.keep_command(&command),
                        // a server of `/mcp` is no connector: the next turn has it when its line names it
                        Note::Connector => job.reached |= job.connectors || job.servers.is_empty(),
                        Note::Turn { thread, turn } => job.codex_turn = Some((thread, turn)),
                        Note::Refused(n) => {
                            if let (Some(text), Kind::Agent { agent, .. }) =
                                (job.steered.get(n).cloned(), job.kind.clone())
                            {
                                // it is the next turn's message, not this one's
                                job.title_full =
                                    job.title_full
                                        .replacen(&format!("\n\nthen, while it worked: {text}"), "", 1);
                                job.push_log(format!(
                                    "{} ended before taking in your line, so it is not part of this turn: {}",
                                    agent.name(),
                                    parse::short(&text, 60)
                                ));
                                self.returned.push((id, agent, text));
                            }
                        }
                        Note::Fail(reason) => job.announce_stop(reason),
                        Note::Limits(info) => self.claude_limits = Some(info),
                        Note::CodexLimits(snapshot) => {
                            job.rate_limits = Some(snapshot.clone());
                            self.codex_limits = Some(snapshot);
                        }
                        Note::Limit(limit) => {
                            job.push_log(format!("{}: {} ({})", limit.agent, limit.describe(), limit.message));
                            job.limit = Some(limit);
                        }
                        Note::ResumeLost => {
                            if !job.resume_lost {
                                job.push_log(
                                    "the saved conversation is gone from the agent's own store: the next turn starts \
                                              fresh from Ringo's record of this one"
                                        .into(),
                                );
                            }
                            job.resume_lost = true;
                        }
                        Note::Compacted => job.compactions += 1,
                        Note::UnknownEvent(kind) => {
                            job.unknown_events = job.unknown_events.saturating_add(1);
                            if job.first_unknown_event.is_none() {
                                job.first_unknown_event = Some(kind);
                            }
                        }
                        Note::CostUsd(total) => {
                            if let Kind::Agent { agent, .. } = job.kind {
                                let session = job.task_thread.clone().or_else(|| job.task_resume.clone());
                                let before = [session.as_ref(), job.task_resume.as_ref()]
                                    .into_iter()
                                    .flatten()
                                    .find_map(|s| self.cost_so_far.get(&(agent, s.clone())).copied())
                                    .unwrap_or(0.0);
                                // a session that crashed can report zero, which counts nothing
                                if total > 0.0 || before == 0.0 {
                                    // a total below the one before is a count that started again
                                    let added = if total >= before { total - before } else { total };
                                    job.cost_usd = Some(job.cost_usd.unwrap_or(0.0) + added);
                                    if let Some(session) = session {
                                        self.cost_so_far.insert((agent, session), total);
                                    }
                                }
                            } else {
                                // a pipeline's: of one call, and each call has its own
                                job.cost_usd = Some(job.cost_usd.unwrap_or(0.0) + total);
                            }
                        }
                        Note::Permission(_) | Note::Withdraw(_) | Note::Unserved(_) => {} // handled above
                    }
                    if let Some(touched) = helped
                        && self.jobs[id - 1].helper.is_some()
                        && let Some((asker, _)) = self.jobs[id - 1].asked_by
                    {
                        match touched {
                            Some(path) => drop(self.jobs[asker - 1].touched.insert(path)),
                            None => self.jobs[asker - 1].ran = true,
                        }
                    }
                    if (acted || used || compacted)
                        && self.jobs[id - 1].helper.is_none()
                        && let Kind::Agent { agent, .. } = self.jobs[id - 1].kind
                        && let Some(report) = self.jobs[id - 1].assembly.clone()
                    {
                        self.last_assembly.insert(agent, report);
                    }
                    if compacted {
                        self.native_compacted(id);
                    }
                    // Provider-backed delivery, not process creation: a model action, or usage this turn added.
                    if acted || used {
                        if let Some(seen) = self.jobs[id - 1].decision.as_mut() {
                            seen.delivered = true;
                        }
                        self.acknowledge_assignment(id);
                    }
                }
            }
        }
        // after the events above, so a job that ended (its `Ended` was queued) is not looked at as still running
        self.check_retry_stalls(Instant::now());
        changed
    }

    /// What finished jobs used in the last `secs` seconds, by agent, from `usage.jsonl` (every session's), and when its
    /// first record was written.
    pub fn used_since(&self, secs: u64) -> (BTreeMap<String, Tokens>, Option<u64>) {
        let (mut windows, first) = self.used_windows(&[secs]);
        (windows.remove(0), first)
    }

    /// Replaces the session's usage ledger backend (for dependency injection and testing).
    pub fn set_usage_ledger(&mut self, ledger: std::sync::Arc<dyn usage_ledger::UsageLedger>) {
        self.usage_ledger = ledger;
    }

    /// How many non-blank lines of `usage.jsonl` are not a readable JSON row (a torn or hand-edited line). Every
    /// reader skips them, so /usage says how many there were rather than silently under-counting.
    pub fn unreadable_usage_rows(&self) -> usize {
        usage_ledger::unreadable_rows(self.usage_ledger.as_ref())
    }

    /// The same counts for each of several windows in one read of `usage.jsonl`: /usage asks for a day and a week,
    /// and the record is one short line a job (a year of daily use is a few MB).
    pub fn used_windows(&self, secs: &[u64]) -> (Vec<BTreeMap<String, Tokens>>, Option<u64>) {
        usage_ledger::used_windows(self.usage_ledger.as_ref(), secs)
    }

    /// The agents with a turn in the last `secs` seconds whose tokens are unknown: their counts above are not all.
    pub fn unknown_since(&self, secs: u64) -> std::collections::BTreeSet<String> {
        usage_ledger::unknown_since(self.usage_ledger.as_ref(), secs)
    }

    /// The limits turns ran into in the last `secs` seconds, from `usage.jsonl` (every session's): for each agent the
    /// latest one, as (agent, kind, when it was hit, when it starts over when known). A row without a `limit` is
    /// not one; rows from before the field was added read as they always did.
    pub fn limits_hit_since(&self, secs: u64) -> Vec<(String, String, u64, Option<u64>)> {
        usage_ledger::limits_hit_since(self.usage_ledger.as_ref(), secs)
    }

    /// The live job whose durable private folder is `dir`. A job from an earlier shell has no entry: its record and
    /// evidence on disk are the only evidence left.
    pub fn job_by_dir(&self, dir: &Path) -> Option<&Job> {
        self.jobs.iter().find(|job| job.dir == dir)
    }

    /// A finished job's usage record, read from `usage.jsonl` by its durable folder. An operation with no record is
    /// unknown, never a free call.
    pub fn job_usage(&self, dir: &Path) -> JobUsage {
        usage_ledger::job_usage(self.usage_ledger.as_ref(), dir)
    }

    /// Per-agent Time to First Token (p50_ms, p95_ms, sample_count) from `usage.jsonl` over the last `secs` seconds.
    pub fn ttft_summary(&self, secs: u64) -> BTreeMap<String, (u64, u64, usize)> {
        usage_ledger::ttft_summary(self.usage_ledger.as_ref(), secs)
    }

    /// The oldest action an agent waits on the owner for, across every job: (job, what it asks).
    pub fn pending(&self) -> Option<(usize, &Permission)> {
        let held = self.held_ask.as_ref().and_then(|(id, request)| {
            let asks = &self.jobs.get(id.wrapping_sub(1))?.asks;
            asks.iter().find(|p| p.id == *request).map(|p| (*id, p))
        });
        held.or_else(|| self.jobs.iter().find_map(|j| j.asks.front().map(|p| (j.id, p))))
    }

    /// How many actions wait on the owner, across every job.
    pub fn waiting(&self) -> usize {
        self.jobs.iter().map(|j| j.asks.len()).sum()
    }

    /// The owner's answer to job `id`'s waiting action matching `request_id` (3.1). Does nothing if that question is
    /// gone, so a late key press can never answer a newer request. "This session" adds its rule to the session's
    /// allowed rules and answers every other waiting action with the same rule too.
    pub fn decide(&mut self, id: usize, request_id: &str, decision: Decision) -> Result<String, String> {
        let pos = self
            .jobs
            .get(id.wrapping_sub(1))
            .and_then(|j| j.asks.iter().position(|p| p.id == request_id))
            .ok_or_else(|| format!("#{id} is no longer waiting for that question"))?;
        if self.jobs[id - 1].asks[pos].is_question() {
            return match decision {
                Decision::Deny => self.answer_question(id, request_id, None),
                _ => Err("a question card cannot be answered as a permission".into()),
            };
        }
        if !self.jobs[id - 1].asks[pos].wants.secrets.is_empty() && decision != Decision::Deny {
            return Err("enter the secret in the hidden box (or decline with Esc)".into());
        }
        if !self.jobs[id - 1].asks[pos].wants.schedules.is_empty() && decision != Decision::Deny {
            return self.agree_to_schedule(id, pos);
        }
        let p = self.jobs[id - 1]
            .asks
            .remove(pos)
            .ok_or_else(|| format!("#{id} is no longer waiting for that question"))?;
        if !p.wants.secrets.is_empty() {
            self.answer_secret_log(id, &p, "you declined");
            self.send_answer(id, &p, false);
            let job = &mut self.jobs[id - 1];
            job.push_log(format!("you declined secret: {}", p.wants.secrets[0].name));
            if job.asks.is_empty() {
                job.activity = "declined; carrying on".into();
            }
            return Ok(format!("you declined secret {}", p.wants.secrets[0].name));
        }
        // An always-ask action is allowed one at a time: "this session" counts as once for it.
        // Nor is there a "this session" for a call no rule describes (`gate::rules`).
        let decision = if decision == Decision::Session && (self.always_asks(&p) || p.rule.is_empty()) {
            Decision::Once
        } else {
            decision
        };
        let said = match decision {
            Decision::Once => "you allowed",
            Decision::Session => "you allowed for this session",
            Decision::Deny => "you declined",
        };
        if decision == Decision::Session {
            match p.tool == parse::WORK {
                true => {
                    self.allowed.extend(p.wants.rules());
                    self.allowed_free.extend(p.wants.free_command_rules());
                }
                false => {
                    self.allowed.insert(p.rule.clone());
                }
            }
            self.mark_access(); // before the answer, which the command follows at once
        }
        match decision {
            Decision::Deny => self.answer(id, &p, false, said),
            _ => self.answer_by(id, &p, said),
        }
        if decision == Decision::Session {
            for job in 1..=self.jobs.len() {
                let same: Vec<Permission> = self.jobs[job - 1]
                    .asks
                    .iter()
                    .filter(|q| self.may(job, q).is_some())
                    .cloned()
                    .collect();
                self.jobs[job - 1].asks.retain(|q| !same.contains(q));
                for q in same {
                    self.answer_by(job, &q, ALLOWED);
                }
            }
        }
        Ok(format!("{said}: {}", parse::short(&p.what, 120)))
    }

    /// Whether job `id` is a turn the owner asked for in this shell, and not a helper's, another agent's or a schedule's.
    fn is_owners_turn(&self, id: usize) -> bool {
        let job = &self.jobs[id - 1];
        !(self.scheduled_closed || job.scheduled || job.helper.is_some() || job.asked_by.is_some())
    }

    /// What a turn's `schedule WHEN TEXT` would make, or why the owner is not asked about it.
    fn schedule_wanted(&self, id: usize, p: &Permission) -> Result<(Agent, Mode, schedules::ScheduleSpec), String> {
        let job = &self.jobs[id - 1];
        let steps = workbench::script::parse(&workbench::gate::steps_of(&p.input)).len();
        let ([asked], 1) = (p.wants.schedules.as_slice(), steps) else {
            return Err("a `schedule` step must be the only step in its `do` call".into());
        };
        if !self.is_owners_turn(id) {
            return Err("helpers, peer turns and scheduled runs cannot suggest a schedule".into());
        }
        let mode = peer_handoff::restrict(job.launch_mode, self.mode);
        let Kind::Agent { agent, .. } = job.kind else {
            return Err("only an agent's turn can suggest a schedule".into());
        };
        if mode == Mode::Read || job.leave.is_none() {
            return Err("this turn cannot suggest a schedule".into());
        }
        if billing::typed_key(asked) {
            return Err(billing::NOT_SENT.into());
        }
        let spec = schedules::parse_schedule_args(asked, &schedules::SystemTz, schedules::now_unix())?;
        match &spec {
            schedules::ScheduleSpec::Create { agent: Some(name), .. } if Agent::from_name(name).is_none() => {
                Err(format!("unknown agent `{}`", parse::short(name, 40)))
            }
            schedules::ScheduleSpec::Create { .. } => Ok((agent, mode, spec)),
            _ => Err("only a new schedule can be suggested: schedule in|at|every TIME TEXT".into()),
        }
    }

    /// The question about a suggested schedule. What the agent wrote comes last, so that nothing in it passes for Ringo's
    /// words, and a character that would hide or move text is written out.
    fn schedule_shown(&self, id: usize, p: &Permission) -> Result<String, String> {
        let (asker, mode, spec) = self.schedule_wanted(id, p)?;
        let schedules::ScheduleSpec::Create {
            cadence,
            due_at,
            agent,
            text,
            max_runs,
            ends_at,
        } = spec
        else {
            return Err(schedules::SCHEDULE_USAGE.into());
        };
        let at = |unix| schedules::fmt_local(&schedules::SystemTz, unix);
        let runs_on = agent.as_deref().and_then(Agent::from_name).unwrap_or(asker);
        // one that bills a key does not run with Ringo closed (`schedules::closed`), and a yes to it costs money
        let billed = billing::bills_key(&self.root, runs_on);
        let closed = !billed && schedules::load_store(&self.root).is_ok_and(|store| store.closed_timer_enabled);
        let ends = ends_at.map_or(String::new(), |t| format!(", none after {}", at(t)));
        Ok(format!(
            "schedule: {} · first run {}, if you say yes now · {max_runs} run{} at most{ends}\nagent: @{} · mode: {} · {}\n\
             Each run is sent this as your own words, and {}:\n{}",
            cadence.describe(),
            at(due_at),
            if max_runs == 1 { "" } else { "s" },
            runs_on.name(),
            schedules::ScheduleMode::from_session(mode).name(),
            match closed {
                true => "runs with Ringo closed too",
                false => "runs only while Ringo is open here",
            },
            match billed {
                true => "bills your API key",
                false => "uses your plan",
            },
            mcp_list::plain(&text),
        ))
    }

    /// Makes the schedule the owner said yes to, as this shell and not as the agent. Its time counts from the yes.
    fn agree_to_schedule(&mut self, id: usize, pos: usize) -> Result<String, String> {
        let p = self.jobs[id - 1].asks[pos].clone();
        // The mode or the billing may have changed since the question: a yes is only to what was shown. All but the first
        // line, whose times move with the clock.
        let terms = |what: &str| what.lines().skip(1).map(str::to_string).collect::<Vec<_>>();
        if let Ok(now) = self.schedule_shown(id, &p)
            && terms(&now) != terms(&p.what)
        {
            self.jobs[id - 1].asks[pos].what = now;
            return Err(
                "its mode, what it bills, or whether it runs with Ringo closed changed since you were asked: look \
                        again"
                    .into(),
            );
        }
        self.jobs[id - 1].asks.remove(pos);
        let made = self
            .schedule_wanted(id, &p)
            .and_then(|(agent, mode, spec)| schedules::create(&self.root, &self.repo, agent, mode, spec));
        match made {
            Ok(made) => {
                self.answer_by(id, &p, "you allowed");
                Ok(format!(
                    "schedule #{} set: {} · @{} · next {} · /schedule drop {} takes it back",
                    made.id,
                    made.cadence.describe(),
                    made.agent,
                    schedules::fmt_local(&schedules::SystemTz, made.due_at),
                    made.id,
                ))
            }
            Err(why) => {
                self.refuse_schedule(id, &p, &why);
                Err(why)
            }
        }
    }

    /// Turns a suggested schedule away and says why: told that the owner declined, an agent would not write it right.
    fn refuse_schedule(&mut self, id: usize, p: &Permission, why: &str) {
        self.send_said(id, p, false, &format!("not scheduled: {why}"));
        let mut p = p.clone();
        if billing::typed_key(&p.what) {
            p.what = "a schedule, not shown because it holds what looks like an API key".into();
        }
        self.note_answer(id, &p, false, &format!("refused ({why})"));
    }

    /// Answer a `run --secret` request identified by `request_id` (3.1, 5.1, 5.2).
    /// Keeps the value strictly in memory, never logs the value or its length, and never offers "for this session".
    pub fn decide_secret(
        &mut self,
        id: usize,
        request_id: &str,
        input: Option<secrets::SecretInput>,
    ) -> Result<String, String> {
        let pos = self
            .jobs
            .get(id.wrapping_sub(1))
            .and_then(|j| j.asks.iter().position(|p| p.id == request_id))
            .ok_or_else(|| format!("#{id} is no longer waiting for that question"))?;
        if self.jobs[id - 1].asks[pos].wants.secrets.len() != 1 {
            return Err(format!("#{id} question is not a single-secret request"));
        }
        let Some(secret_input) = input else {
            return self.decide(id, request_id, Decision::Deny);
        };
        if self.mode == Mode::Read
            || self.scheduled_closed
            || self.jobs[id - 1].scheduled
            || self.jobs[id - 1].helper.is_some()
            || self.jobs[id - 1].asked_by.is_some()
        {
            return self.decide(id, request_id, Decision::Deny);
        }
        let p = self.jobs[id - 1]
            .asks
            .remove(pos)
            .ok_or_else(|| format!("#{id} is no longer waiting for that question"))?;
        let ask = &p.wants.secrets[0];
        if let Some(why) = secrets::refusal(&ask.name, &ask.command) {
            self.refuse_secret(id, &p, why);
            return Err(why.into());
        }
        let steps = workbench::gate::steps_of(&p.input);
        if workbench::script::parse(&steps).len() != 1 {
            let why = "refused: a `run --secret` step must be the only step in its `do` call";
            self.refuse_secret(id, &p, why);
            return Err(why.into());
        }
        let steps_hash = trace::sha256_hex(steps.as_bytes())[..32].to_string();
        let cwd = self.copy_of(id).unwrap_or_else(|| self.repo.clone());
        let wrap = if self.jobs[id - 1].leave.as_ref().is_some_and(|l| l.boxed) {
            let now = self.access(id);
            let file = self.jobs[id - 1]
                .leave
                .as_ref()
                .map(|l| l.file.clone())
                .unwrap_or_else(|| self.dir.join("access"));
            workbench::cage::wrap(&cwd, file.parent().unwrap_or(&self.dir), &now)
        } else {
            Vec::new()
        };
        #[cfg(unix)]
        {
            let Some(broker) = self.jobs[id - 1].secret_broker.as_ref() else {
                self.refuse_secret(id, &p, "refused: secret runner is not available for this turn");
                return Err("secret runner is not available for this turn".into());
            };
            broker.approve(secrets::ApprovedSecret {
                steps_hash,
                name: ask.name.clone(),
                command: ask.command.clone(),
                input: secret_input,
                cwd,
                wrap,
                limit: Duration::from_secs(600),
            });
            self.keep_what_changes(id, &p);
            self.answer_secret_log(id, &p, "you allowed (secret)");
            self.answer_by(id, &p, "you allowed (secret)");
            Ok(format!("you allowed secret {} once", p.wants.secrets[0].name))
        }
        #[cfg(not(unix))]
        {
            let _ = (steps_hash, cwd, wrap, secret_input);
            self.refuse_secret(
                id,
                &p,
                "refused: `run --secret` requires Unix domain sockets in this build",
            );
            Err("`run --secret` requires Unix domain sockets in this build".into())
        }
    }

    /// Turns a secret request away without the owner, and says why to the agent: told that the owner declined, it would
    /// neither mend its call nor report what happened.
    fn refuse_secret(&mut self, id: usize, p: &Permission, why: &str) {
        self.answer_secret_log(id, p, why);
        self.jobs[id - 1].push_log(why.to_string());
        self.send_said(id, p, false, why);
    }

    /// Log a secret request decision to `actions.jsonl` with only name, command, and answer (never value or length).
    fn answer_secret_log(&mut self, id: usize, p: &Permission, said: &str) {
        let who = match self.jobs[id - 1].kind {
            Kind::Agent { agent, .. } => agent.name().to_string(),
            Kind::Ringo { .. } => "ringo".into(),
        };
        let (name, command) = p
            .wants
            .secrets
            .first()
            .map(|s| (s.name.as_str(), s.command.as_str()))
            .unwrap_or(("", ""));
        let record = serde_json::json!({
            "job": id,
            "agent": who,
            "tool": p.tool,
            "secret_name": name,
            "command": command,
            "answer": said,
            "mode": self.mode.name(),
        });
        let actions_path = self.dir.join("actions.jsonl");
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&actions_path) {
            let _ = writeln!(f, "{record}");
        }
    }

    /// Whether an always-ask rule covers this action: such an action reaches the owner every time. A command named
    /// by its path (`/usr/bin/sudo`) counts as its name, and any push that can overwrite or delete what is on the
    /// remote asks however it is spelled (`git push origin main -f`, `+main`, `--force-with-lease`, `--delete`).
    pub fn always_asks(&self, p: &Permission) -> bool {
        always_asks(&self.always_ask, p)
    }

    /// Says yes to an action, and by whose word. The tool is left a note of a yes that is the owner's or a rule's of
    /// theirs, before the answer that the call follows at once; without it the tool would refuse what is asked.
    fn answer_by(&mut self, id: usize, p: &Permission, said: &str) {
        self.keep_what_changes(id, p);
        if p.tool == parse::WORK
            && said != FULL_ACCESS
            && self.jobs[id - 1].leave.is_some()
            && let Some(state) = self.state_of(id)
            && let Err(e) = workbench::gate::allow(&state, &workbench::gate::steps_of(&p.input))
        {
            self.record_diagnostic("strict-tools", format!("{}: {e}", state.display()));
        }
        self.answer(id, p, true, said);
    }

    /// Where the tool of an agent's turn keeps its state.
    fn state_of(&self, id: usize) -> Option<PathBuf> {
        match self.jobs[id - 1].kind {
            Kind::Agent { agent, write } => Some(self.tool_state(id, agent, write)),
            _ => None,
        }
    }

    /// Whether the commands of job `id` go ahead as the mode is now: with full access, or in Ringo's sandbox. A switch
    /// down reaches a running turn and a switch up does not. In ask mode Claude's commands wait for the owner; Codex's
    /// run in a sandbox with no network, as its own do.
    fn unasked(&self, id: usize) -> bool {
        let job = &self.jobs[id - 1];
        let claude = matches!(job.kind, Kind::Agent { agent, .. } if agent.spec().adapter == Adapter::Claude);
        match &job.leave {
            Some(leave) if leave.boxed => {
                leave.edit
                    && match claude || self.firm_access {
                        true => self.mode_of(id).acts(),
                        false => self.mode_of(id) != Mode::Read,
                    }
            }
            _ => (job.launch_mode, self.mode_of(id)) == (Mode::Full, Mode::Full),
        }
    }

    /// Whether the owner is asked about each edit and each command of job `id`, those in the folder too.
    fn asks_each(&self, id: usize) -> bool {
        self.asks_edits() && self.mode_of(id) == Mode::Ask
    }

    /// The mode chosen here counts and nothing else, as `/mode` tells it: ask mode lets edits in the folder through.
    pub fn hold_agents_to_the_mode(&mut self) {
        (self.firm_access, self.folder_edits_go) = (true, true);
    }

    /// Whether ask mode asks about an edit in the folder too.
    fn asks_edits(&self) -> bool {
        self.firm_access && !self.folder_edits_go
    }

    /// The mode job `id` is held to now. A scheduled turn never gets more than it was started with, also when the owner
    /// moves the shell to a wider mode while it runs.
    fn mode_of(&self, id: usize) -> Mode {
        let job = &self.jobs[id - 1];
        match job.scheduled {
            true => peer_handoff::restrict(job.launch_mode, self.mode),
            false => self.mode,
        }
    }

    /// Answers (or declines, when `answers` is `None`) a waiting structured question card. Never adds anything to `allowed` and never approves any command or file change.
    pub fn answer_question(
        &mut self,
        id: usize,
        request_id: &str,
        answers: Option<Vec<Vec<String>>>,
    ) -> Result<String, String> {
        let (pos, p) = self
            .jobs
            .get(id.wrapping_sub(1))
            .and_then(|j| {
                let pos = j.asks.iter().position(|p| p.id == request_id)?;
                Some((pos, j.asks[pos].clone()))
            })
            .ok_or_else(|| format!("#{id} is no longer waiting for that question"))?;
        let Some(qs) = p.questions.as_deref() else {
            return Err(format!("#{id} request {request_id} is not a question card"));
        };
        let is_codex =
            matches!(self.jobs[id - 1].kind, Kind::Agent { agent, .. } if agent.spec().adapter == Adapter::Codex);
        let payload = match &answers {
            None => None,
            Some(vals) if is_codex => Some(questions::encode_codex_response(qs, vals)?),
            Some(vals) => Some(questions::encode_claude_updated_input(&p.input, qs, vals)?),
        };
        let removed = self.jobs[id - 1].asks.remove(pos).expect("checked above");
        self.write_question_response(id, &removed, payload);
        let said = match answers {
            Some(_) => "you answered",
            None => "you declined the question",
        };
        let job = &mut self.jobs[id - 1];
        job.push_log(format!("{said}: {}", removed.what));
        if job.asks.is_empty() {
            job.activity = if answers.is_some() {
                "working".into()
            } else {
                "declined; carrying on".into()
            };
        }
        let who = match job.kind {
            Kind::Agent { agent, .. } => agent.name().to_string(),
            Kind::Ringo { .. } => "ringo".into(),
        };
        let record = serde_json::json!({
            "job": id,
            "agent": who,
            "tool": removed.tool,
            "action": removed.what,
            "rule": "",
            "answer": said,
            "mode": self.mode.name(),
        });
        let actions_path = self.dir.join("actions.jsonl");
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&actions_path) {
            let _ = writeln!(f, "{record}");
        }
        Ok(format!("{said}: {}", parse::short(&removed.what, 120)))
    }

    fn send_question_answer(&self, id: usize, p: &Permission, payload: Option<serde_json::Value>) {
        self.write_question_response(id, p, payload);
    }

    fn write_question_response(&self, id: usize, p: &Permission, payload: Option<serde_json::Value>) {
        let is_codex =
            matches!(self.jobs[id - 1].kind, Kind::Agent { agent, .. } if agent.spec().adapter == Adapter::Codex);
        let line = if is_codex {
            let request: serde_json::Value = serde_json::from_str(&p.id).unwrap_or_default();
            match payload {
                Some(result) => serde_json::json!({"id": request, "result": result}),
                None => serde_json::json!({
                    "id": request,
                    "error": {"code": -32000, "message": "The owner declined to answer."}
                }),
            }
        } else {
            let response = match payload {
                Some(updated) => serde_json::json!({"behavior": "allow", "updatedInput": updated}),
                None => serde_json::json!({"behavior": "deny", "message": "The owner declined to answer."}),
            };
            serde_json::json!({
                "type": "control_response",
                "response": {"subtype": "success", "request_id": p.id, "response": response}
            })
        };
        if let Some(input) = &self.jobs[id - 1].input {
            let _ = input.send(Some(format!("{line}\n")));
        }
    }

    /// Whether an action of job `id`'s goes ahead without the owner, and by what: the rules allowed for this session,
    /// full access, or the sandbox its commands run in, which needs no word (an empty one).
    fn may(&self, id: usize, p: &Permission) -> Option<&'static str> {
        if p.is_question() {
            return None;
        }
        // Secret commands always require the owner's hidden box, and schedules their yes: neither auto-approves through any
        // rule, mode, or session grant.
        if !(p.wants.secrets.is_empty() && p.wants.schedules.is_empty()) {
            return None;
        }
        let job = &self.jobs[id - 1];
        if p.tool == parse::WORK
            && self.mode_of(id) == Mode::Read
            && job.leave.as_ref().is_some_and(|l| l.boxed || p.wants.reads.is_empty())
        {
            // the tool holds it to looking from here on, whatever it says, and refuses a change. What an always-ask
            // rule names is still put to the owner.
            let mut looks = p.clone();
            looks.wants.writes.clear();
            looks.wants.edits.clear();
            return (!self.always_asks(&looks)).then_some("");
        }
        if self.always_asks(p) {
            return None;
        }
        if p.tool != parse::WORK {
            if self.firm_access {
                if RINGOS_OWN.contains(&p.tool.as_str()) {
                    return Some("");
                }
                // Codex puts every call to a connected service to Ringo here, in full mode too
                let full = (job.launch_mode, self.mode_of(id)) == (Mode::Full, Mode::Full);
                if self.is_routine(id, p) {
                    return Some("");
                }
                if full && p.kind == parse::PermissionKind::CodexElicitation {
                    return Some(FULL_ACCESS);
                }
            }
            return self.allowed.contains(&p.rule).then_some(ALLOWED);
        }
        if !self.judges() && p.wants.is_empty() {
            return None;
        }
        use workbench::{cage, gate};
        let boxed = job.leave.as_ref().is_some_and(|l| l.boxed);
        if !boxed && self.unasked(id) {
            return Some(FULL_ACCESS);
        }
        let held = boxed && self.unasked(id);
        let rules = self.rules();
        let private = held && self.are_private(id, &p.wants.reads);
        // into a program that may do no more than the turn may now
        let now = self.access(id);
        let caged = |t: &gate::Typing| held && t.held.as_ref().is_some_and(|h| h.is_within(&now));
        let by_cage = held
            && !private
            && p.wants.commands.iter().all(|c| !c.free)
            && p.wants.typing.iter().all(caged)
            && p.wants.edits.is_empty()
            && p.wants.writes.iter().all(|w| cage::is_temporary(Path::new(w)));
        if by_cage {
            return Some("");
        }
        let free_rules: Vec<String> = self.free_rules.iter().chain(&self.allowed_free).cloned().collect();
        let runs = |c: &gate::Asked| match c.free {
            true => gate::goes_ahead(&c.command, &free_rules),
            false => held || gate::goes_ahead(&c.command, &rules),
        };
        let writes = |w: &String| held && cage::is_temporary(Path::new(w)) || gate::reaches(&rules, "Edit", w);
        let types = |t: &gate::Typing| caged(t) || t.rule().is_some_and(|rule| rules.contains(&rule));
        let kept = |r: &String| {
            let regular_key = |p: &Path| {
                if !p.symlink_metadata().is_ok_and(|m| m.is_file()) {
                    return None;
                }
                let parent = p.parent().and_then(|d| workbench::tree::canonical(d).ok())?;
                Some(parent.join(p.file_name()?))
            };
            let asked = regular_key(Path::new(r));
            asked.is_some()
                && [&job.archive, &job.outputs]
                    .iter()
                    .any(|f| f.as_deref().and_then(regular_key) == asked)
        };
        let reads = |r: &String| kept(r) || gate::reaches(&rules, "Read", r);
        let all = p.wants.commands.iter().all(runs)
            && p.wants.typing.iter().all(types)
            && (held && !private || p.wants.reads.iter().all(reads))
            && p.wants.writes.iter().all(writes)
            && p.wants.edits.iter().all(|e| {
                gate::reaches(&self.free_rules, "Edit", e)
                    || gate::reaches(&rules, "Edit", e) && self.is_plain_file_here(id, &gate::file("Edit", e))
            });
        all.then_some(ALLOWED)
    }

    /// Whether an action an agent put to Ringo goes ahead by the mode alone: an edit in the folder where ask mode lets
    /// those through, and in auto mode what an agent with no judge of its own would do. Ringo has no sandbox for what
    /// these run, so a local model's commands count only where its owner turned them on.
    fn is_routine(&self, id: usize, p: &Permission) -> bool {
        let job = &self.jobs[id - 1];
        let Kind::Agent { agent, .. } = job.kind else {
            return false;
        };
        let adapter = agent.spec().adapter;
        let mode = self.mode_of(id);
        let judged_here = matches!(adapter, Adapter::Agy | Adapter::Grok | Adapter::Local);
        let acts = mode.acts() && judged_here;
        match p.tool.as_str() {
            tool if EDITS.contains(&tool) => {
                (acts || mode == Mode::Ask && self.folder_edits_go) && self.is_plain_file_here(id, p)
            }
            "Bash" if adapter == Adapter::Local => {
                acts && (p.input["turnedOn"] == true || (job.launch_mode, mode) == (Mode::Full, Mode::Full))
            }
            "Bash" => acts,
            // each thing its helper then does is asked about by itself
            "Task" if adapter == Adapter::Grok => mode != Mode::Read,
            "WebFetch" if adapter == Adapter::Grok => acts,
            // a tool of Grok's own that Ringo does not know: only where everything goes
            "acp" if adapter == Adapter::Grok => (job.launch_mode, mode) == (Mode::Full, Mode::Full),
            tool => acts && tool.starts_with("mcp__"),
        }
    }

    fn is_local(&self, id: usize) -> bool {
        matches!(self.jobs[id - 1].kind, Kind::Agent { agent, .. } if agent.spec().adapter == Adapter::Local)
    }

    /// Whether a call of Ringo's tool neither changes nor runs anything.
    fn only_looks(&self, id: usize, p: &Permission) -> bool {
        let root = self.copy_of(id).unwrap_or_else(|| self.repo.clone());
        let mut all = p.clone();
        all.with_edits(&workbench::tree::canonical(&root).unwrap_or(root), None);
        let w = &all.wants;
        // `undo` names no file here
        w.edits.is_empty()
            && w.writes.is_empty()
            && w.commands.is_empty()
            && w.typing.is_empty()
            && !workbench::script::parse(&workbench::gate::steps_of(&p.input))
                .iter()
                .any(|step| matches!(step, workbench::script::Step::Undo))
    }

    /// Whether a call of Ringo's tool changes a file in the folder that is no plain one, where the mode lets edits go.
    fn changes_what_runs_later(&self, id: usize, p: &Permission, root: &Path) -> bool {
        self.firm_access
            && matches!(self.mode_of(id), Mode::Ask | Mode::Auto)
            && !workbench::gate::edits(&p.input, root, None)
                .iter()
                .all(|file| self.is_plain_file_here(id, &workbench::gate::file("Edit", file)))
    }

    /// Whether the file is in the folder the turn works in, and no settings of git's, an editor's or an agent's: those
    /// decide what runs later.
    fn is_plain_file_here(&self, id: usize, p: &Permission) -> bool {
        let Some(named) = named_file(p) else {
            return false;
        };
        let root = resolved(&self.copy_of(id).unwrap_or_else(|| self.repo.clone()));
        let file = resolved(&root.join(named));
        let Ok(inside) = file.strip_prefix(&root) else {
            return false;
        };
        // what is still a link leads to nothing yet, and a write would make it wherever that is
        if file.ancestors().any(Path::is_symlink) {
            return false;
        }
        const KEPT: [&str; 12] = [
            ".git",
            ".claude",
            ".codex",
            ".gemini",
            ".grok",
            ".cursor",
            ".agents",
            ".vscode",
            ".idea",
            ".husky",
            ".mcp.json",
            ".ringo",
        ];
        !inside.components().any(|c| {
            let name = c.as_os_str().to_string_lossy();
            KEPT.iter().any(|kept| name.eq_ignore_ascii_case(kept))
        })
    }

    /// The rules that let something go ahead: the owner's own, and those allowed for this session.
    fn rules(&self) -> Vec<String> {
        self.free_rules.iter().chain(&self.allowed).cloned().collect()
    }

    /// Whether any of these paths is the owner's own business (`workbench::sight`), and not opened to job `id`.
    fn are_private(&self, id: usize, paths: &[String]) -> bool {
        if paths.is_empty() {
            return false;
        }
        use workbench::tree::{canonical, real};
        let root = self.copy_of(id).unwrap_or_else(|| self.repo.clone());
        let sight = workbench::cage::seen(&canonical(&root).unwrap_or(root), &self.access(id));
        let open = |path: &String| sight.is_open(&real(Path::new(path)).unwrap_or_else(|| path.into()));
        !paths.iter().all(open)
    }

    /// Whether there is a tool of Ringo's that full access can be given to.
    pub fn has_full(&self) -> bool {
        self.native_strict || self.native_choice || self.asks_edits()
    }

    /// Whether the calls of Ringo's tool are Ringo's to answer.
    fn judges(&self) -> bool {
        self.has_full() || self.firm_access
    }

    /// Whether job `id` was started with full access. Not every turn in full mode is: an agent whose commands do not pass
    /// through Ringo, or a Claude whose settings here hold rules of their own, runs as in auto mode.
    pub fn got_full(&self, id: usize) -> bool {
        self.job(id)
            .is_ok_and(|job| job.judged && job.launch_mode == Mode::Full)
    }

    /// Whether a turn's commands run in Ringo's own sandbox: with the whole tool, where there is one, unless the owner sees
    /// each command (Claude in ask mode) or gave full access.
    fn caged(&self, adapter: Adapter, edits: bool) -> bool {
        self.judges()
            && matches!(adapter, Adapter::Claude | Adapter::Codex)
            && !(edits && self.mode == Mode::Full)
            && !(edits && (adapter == Adapter::Claude || self.firm_access) && !self.mode.acts())
            && workbench::cage::available()
    }

    /// Where the tool of an agent finds what its commands may do.
    fn access_file(&self, agent: Agent, write: bool, id: usize) -> PathBuf {
        self.dir.join(match write {
            true => format!("access-{id}.json"),
            false => format!("access-{}.json", agent.name()),
        })
    }

    /// What job `id` may do now.
    fn access(&self, id: usize) -> workbench::cage::Access {
        let job = &self.jobs[id - 1];
        let edit = job.leave.as_ref().is_some_and(|l| l.edit) && self.mode_of(id) != Mode::Read;
        let rules = self.rules();
        let mut read = workbench::gate::opened(&rules);
        read.extend(self.named.iter().cloned());
        read.extend(job.archive.iter().chain(&job.outputs).cloned());
        read.sort();
        read.dedup();
        workbench::cage::Access {
            edit,
            unasked: self.unasked(id),
            write: if edit {
                workbench::gate::folders(&rules)
            } else {
                Vec::new()
            },
            read,
            net: edit && job.launch_mode.acts() && self.mode_of(id).acts() && self.web_access,
        }
    }

    /// Has a running Claude, which began on its own judgement, ask from here on once the owner says so. It looks at its
    /// own mode before each action and not at Ringo's (checked live, Claude Code's `set_permission_mode`).
    fn hold_claude(&mut self) {
        for id in 1..=self.jobs.len() {
            let claude = |k: &Kind| matches!(k, Kind::Agent { agent, .. } if agent.spec().adapter == Adapter::Claude);
            let job = &self.jobs[id - 1];
            let narrowed = job.launch_mode.acts() && !self.mode_of(id).acts();
            if !(self.firm_access && narrowed && job.running() && claude(&job.kind)) || job.held_to_ask {
                continue;
            }
            let line = serde_json::json!({"type": "control_request", "request_id": format!("ringo-ask-{id}"),
                "request": {"subtype": "set_permission_mode", "mode": "default"}});
            let sent = job.input.as_ref().map(|input| input.send(Some(format!("{line}\n"))));
            self.jobs[id - 1].held_to_ask = matches!(sent, Some(Ok(())));
        }
    }

    /// Writes down what running turns may do, where that changed. A turn whose file cannot be written is left with
    /// none: its edits and commands are refused rather than run by an older word.
    fn mark_access(&mut self) {
        for id in 1..=self.jobs.len() {
            if self.jobs[id - 1].leave.is_none() || !self.jobs[id - 1].running() {
                continue;
            }
            let now = self.access(id);
            if self.jobs[id - 1].leave.as_ref().is_none_or(|l| l.access == now) {
                continue;
            }
            if let Err(e) = self.put_access(id, now) {
                self.jobs[id - 1].push_log(format!("its edits and commands are refused from here on: {e}"));
            }
        }
    }

    fn put_access(&mut self, id: usize, access: workbench::cage::Access) -> Result<(), String> {
        let Some(leave) = &mut self.jobs[id - 1].leave else {
            return Ok(());
        };
        leave.access = access;
        self.keep_opened(id);
        let Some(leave) = &self.jobs[id - 1].leave else {
            return Ok(());
        };
        let new = leave.file.with_extension("new");
        let text = serde_json::to_vec(&leave.access).unwrap_or_default();
        let put = fs::write(&new, text).and_then(|()| fs::rename(&new, &leave.file));
        put.map_err(|e| {
            let _ = fs::remove_file(&leave.file);
            format!("{} could not be written: {e}", leave.file.display())
        })
    }

    fn send_answer(&self, id: usize, p: &Permission, allow: bool) {
        self.send_said(id, p, allow, "The owner declined this action.");
    }

    /// The same, with what an agent whose protocol has room for it (Claude's) is told of a no.
    fn send_said(&self, id: usize, p: &Permission, allow: bool, why_not: &str) {
        if self.jobs[id - 1].speaks_acp() {
            if let Some(input) = &self.jobs[id - 1].input {
                let _ = input.send(Some(format!("{}\n", parse::acp_permission_answer(p, allow))));
            }
            return;
        }
        if matches!(self.jobs[id - 1].kind, Kind::Agent { agent, .. } if agent.spec().adapter == Adapter::Codex) {
            // Codex's id is a number or a string, kept as its JSON (`Parser::codex`)
            let request: serde_json::Value = serde_json::from_str(&p.id).unwrap_or_default();
            let result = match (p.kind, allow) {
                // Never `acceptForSession` or a policy amendment: Codex would stop asking, and the always-ask list with it.
                (parse::PermissionKind::CodexCommandApproval | parse::PermissionKind::CodexFileApproval, _) => {
                    serde_json::json!({"decision": if allow { "accept" } else { "decline" }})
                }
                (_, true) => serde_json::json!({"action": "accept", "content": {}}),
                (_, false) => serde_json::json!({"action": "decline"}),
            };
            if let Some(input) = &self.jobs[id - 1].input {
                let _ = input.send(Some(format!(
                    "{}\n",
                    serde_json::json!({"id": request, "result": result})
                )));
            }
            return;
        }
        let response = if allow {
            serde_json::json!({"behavior": "allow", "updatedInput": p.input})
        } else {
            serde_json::json!({"behavior": "deny", "message": why_not})
        };
        let line = serde_json::json!({"type": "control_response", "response": {"subtype": "success", "request_id": p.id,
                                      "response": response}});
        if let Some(input) = &self.jobs[id - 1].input {
            let _ = input.send(Some(format!("{line}\n")));
        }
    }

    /// Writes an answer to the agent, logs it in the job, and keeps it in the session's action log.
    fn answer(&mut self, id: usize, p: &Permission, allow: bool, said: &str) {
        self.send_answer(id, p, allow);
        self.note_answer(id, p, allow, said);
    }

    fn note_answer(&mut self, id: usize, p: &Permission, allow: bool, said: &str) {
        let job = &mut self.jobs[id - 1];
        job.push_log(format!("{said}: {}", p.what));
        if job.asks.is_empty() {
            job.activity = if allow {
                "working".into()
            } else {
                "declined; carrying on".into()
            };
        }
        let who = match job.kind {
            Kind::Agent { agent, .. } => agent.name().to_string(),
            Kind::Ringo { .. } => "ringo".into(),
        };
        if !p.wants.secrets.is_empty() {
            // Secret decisions are written solely via `answer_secret_log` (never value or length).
            let job = &mut self.jobs[id - 1];
            job.push_log(format!("{said}: secret {}", p.wants.secrets[0].name));
            if job.asks.is_empty() {
                job.activity = if allow {
                    "working".into()
                } else {
                    "declined; carrying on".into()
                };
            }
            return;
        }
        let record = serde_json::json!({"job": id, "agent": who, "tool": p.tool, "action": p.what, "rule": p.rule,
                                        "answer": said, "mode": self.mode.name()});
        let actions_path = self.dir.join("actions.jsonl");
        match fs::OpenOptions::new().create(true).append(true).open(&actions_path) {
            Ok(mut f) => {
                if let Err(e) = writeln!(f, "{record}") {
                    self.record_diagnostic(
                        "actions-log",
                        format!("could not append to {}: {e}", actions_path.display()),
                    );
                }
            }
            Err(e) => {
                self.record_diagnostic("actions-log", format!("could not open {}: {e}", actions_path.display()));
            }
        }
    }

    /// Other unapplied write jobs that edit the same files as job `id`: (job, shared files). Zero tokens: it is
    /// the agents' own edit events, compared as they arrive. Uses `Job::applied` so files already taken no longer warn.
    pub fn overlaps(&self, id: usize) -> Vec<(usize, Vec<String>)> {
        let Ok(job) = self.job(id) else { return Vec::new() };
        if job.worktree.is_none() || job.is_fully_applied() {
            return Vec::new();
        }
        let mine: BTreeSet<&String> = job.touched.iter().filter(|f| !job.applied.is_file_applied(f)).collect();
        if mine.is_empty() {
            return Vec::new();
        }
        self.jobs
            .iter()
            .filter(|o| o.id != id && o.worktree.is_some() && !o.is_fully_applied() && o.status != Status::Cancelled)
            .filter_map(|o| {
                let shared: Vec<String> = mine
                    .iter()
                    .filter(|f| o.touched.contains(**f) && !o.applied.is_file_applied(f))
                    .map(|f| (*f).clone())
                    .collect();
                (!shared.is_empty()).then_some((o.id, shared))
            })
            .collect()
    }

    pub fn kill(&mut self, id: usize) -> Result<(), String> {
        #[cfg(unix)]
        if let Some(job) = self.jobs.get(id.wrapping_sub(1))
            && let Some(broker) = &job.secret_broker
        {
            broker.cancel();
        }
        let job = self.job(id)?;
        let remote_pgid = *job.remote_pgid.lock().unwrap_or_else(|e| e.into_inner());
        let is_lost = matches!(job.status, Status::Lost(_));
        let is_ringo = matches!(job.kind, Kind::Ringo { .. });
        if is_lost {
            if let Some(pgid) = remote_pgid {
                let runner = runner::Runner::new(job.execution_target.clone().ok_or("missing remote target")?);
                let confirmed = runner.kill_remote_pgid(pgid, Duration::from_secs(3))?;
                let note = if confirmed {
                    format!("confirmed remote pgid {pgid} stopped")
                } else {
                    format!("warning: remote pgid {pgid} still responded after SIGKILL")
                };
                self.jobs[id - 1].push_log(note);
                return Ok(());
            }
            return Err(format!("#{id} has no recorded remote process ID to stop"));
        }
        let pid = job
            .pid
            .filter(|_| job.running())
            .ok_or(format!("#{id} is not running"))?;
        job.request_cancel();
        let speaks_acp = job.speaks_acp();
        let acp_session = job.task_thread.clone().unwrap_or_default();
        let acp_retry = job.retry.clone();
        let execution_target = job.execution_target.clone();
        if speaks_acp && let Some(input) = &job.input {
            // before its session is open an agent can still be waiting for an answer, which the cancel gives
            let cancel = parse::acp_cancel(&acp_session, job.asks.iter());
            if !cancel.is_empty() && input.send(Some(cancel)).is_ok() {
                self.jobs[id - 1].asks.clear();
                if remote_pgid.is_none() {
                    // the agent gets a moment to act on the cancel before the signal; its questions are answered by it
                    stop_later(acp_retry, pid, Default::default());
                    return Ok(());
                }
            } else {
                // session not opened yet: close stdin cleanly before signalling
                let _ = input.send(None);
            }
        }
        if let Some(pgid) = remote_pgid
            && let Some(target) = execution_target
        {
            let runner = runner::Runner::new(target);
            match runner.kill_remote_pgid(pgid, Duration::from_secs(3)) {
                Ok(true) => self.jobs[id - 1].push_log(format!("confirmed remote pgid {pgid} stopped")),
                Ok(false) => self.jobs[id - 1].push_log(format!(
                    "warning: remote pgid {pgid} may still be running after SIGKILL"
                )),
                Err(e) => {
                    self.jobs[id - 1].push_log(format!("warning: could not verify remote pgid {pgid} stopped: {e}"))
                }
            }
        }
        stop_group(pid, Duration::from_secs(3), is_ringo);
        Ok(())
    }

    /// Refuses operations on a copy job whose ownership moved to a follow-up turn.
    pub fn active_copy(&self, id: usize) -> Result<&Job, String> {
        let job = self.job(id)?;
        if let Some(next) = job.continued_by {
            return Err(format!("#{id} continued as #{next}; use #{next}"));
        }
        Ok(job)
    }

    /// The job's change as a binary patch. A live copy diffs against its base; an in-folder turn, a dropped
    /// copy, or a restored job reads the patch saved at turn end.
    pub fn diff(&self, id: usize) -> Result<String, String> {
        if let Ok(job) = self.active_copy(id)
            && let (Some(wt), Some(base)) = (&job.worktree, &job.base)
        {
            git(wt, &["add", "-A"])?;
            let patch = copy_patch::git_literal_raw(
                wt,
                &[
                    "diff",
                    "--cached",
                    "--no-renames",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--binary",
                    base,
                ],
            )?;
            turn_patch::refresh_patch(&job.dir, &patch)?;
            return Ok(String::from_utf8_lossy(&patch).into_owned());
        }
        self.saved_patch(id)
    }

    /// `/diff N`: list changed files with lines added/removed, rename cross-links, and applied markers.
    pub fn diff_summary(&self, id: usize) -> Result<String, String> {
        if let Ok(job) = self.active_copy(id)
            && let (Some(wt), Some(base)) = (&job.worktree, &job.base)
        {
            let entries = copy_patch::list_diff_files(wt, base)?;
            return Ok(copy_patch::format_file_list(id, &entries, &job.applied));
        }
        let job = self.job(id)?;
        let record = turn_patch::load_record(&job.dir).ok_or_else(|| self.missing_patch(id))?;
        let patch = turn_patch::load_patch(&job.dir).unwrap_or_default();
        Ok(turn_patch::format_summary(id, &record, &patch))
    }

    fn saved_patch(&self, id: usize) -> Result<String, String> {
        let job = self.job(id)?;
        if let Some(record) = turn_patch::load_record(&job.dir)
            && record.capture != "git"
        {
            return Err(self.missing_patch(id));
        }
        match turn_patch::load_patch(&job.dir) {
            Ok(patch) => Ok(String::from_utf8_lossy(&patch).into_owned()),
            Err(_) => {
                if let (Some(before), Some(after)) = (&job.before, &job.after) {
                    let patch = self.folder_patch(before, after)?;
                    return Ok(String::from_utf8_lossy(&patch).into_owned());
                }
                Err(self.missing_patch(id))
            }
        }
    }

    fn missing_patch(&self, id: usize) -> String {
        if let Ok(job) = self.job(id)
            && let Some(record) = turn_patch::load_record(&job.dir)
            && let Some(reason) = record.reason
        {
            return format!("#{id} has no saved patch: {reason}");
        }
        format!("#{id} has no saved patch")
    }

    fn folder_patch(&self, before: &str, after: &str) -> Result<Vec<u8>, String> {
        if before == after {
            return Ok(Vec::new());
        }
        self.snapshot_store.run_git_raw(&[
            "-c",
            "core.quotepath=false",
            "diff",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--binary",
            before,
            after,
        ])
    }

    fn job_status_label(job: &Job) -> String {
        match &job.status {
            Status::Done => "done".into(),
            Status::Failed(_) => "failed".into(),
            Status::Cancelled => "stopped".into(),
            Status::Running => "running".into(),
            Status::Lost(_) => "lost".into(),
        }
    }

    fn persist_folder_patch(&mut self, id: usize, observed: Vec<String>) {
        let Some(job) = self.jobs.get(id.saturating_sub(1)) else {
            return;
        };
        let (Some(before), Some(after)) = (job.before.clone(), job.after.clone()) else {
            return;
        };
        let patch = match self.folder_patch(&before, &after) {
            Ok(patch) => patch,
            Err(e) => {
                self.persist_unavailable_folder_patch_reason(id, e);
                return;
            }
        };
        let job = &self.jobs[id - 1];
        let agent = match job.kind {
            Kind::Agent { agent, .. } => agent.name().to_string(),
            _ => "unknown".into(),
        };
        let record = turn_patch::TurnRecord {
            job: id,
            kind: "folder".into(),
            status: Self::job_status_label(job),
            agent,
            before: Some(before),
            after: Some(after),
            observed,
            undoable: job.changed.clone(),
            capture: "git".into(),
            reason: None,
            patch_sha256: None,
            undone: job.undone && job.left.is_empty(),
            applied: false,
            dropped: false,
        };
        if let Err(e) = turn_patch::save(&job.dir, &record, &patch) {
            self.record_diagnostic("turn-patch", format!("#{id}: {e}"));
        }
    }

    fn persist_unavailable_folder_patch(&mut self, id: usize) {
        let reason = self
            .no_undo
            .clone()
            .unwrap_or_else(|| "no before/after snapshot for this turn".into());
        self.persist_unavailable_folder_patch_reason(id, reason);
    }

    fn persist_unavailable_folder_patch_reason(&mut self, id: usize, reason: String) {
        let Some(job) = self.jobs.get(id.saturating_sub(1)) else {
            return;
        };
        if !matches!(job.kind, Kind::Agent { write: false, .. }) {
            return;
        }
        let agent = match job.kind {
            Kind::Agent { agent, .. } => agent.name().to_string(),
            _ => "unknown".into(),
        };
        let observed: Vec<String> = if !job.changed.is_empty() {
            job.changed.clone()
        } else {
            job.touched.iter().cloned().collect()
        };
        let record = turn_patch::TurnRecord {
            job: id,
            kind: "folder".into(),
            status: Self::job_status_label(job),
            agent,
            before: job.before.clone(),
            after: job.after.clone(),
            observed,
            undoable: job.changed.clone(),
            capture: "unavailable".into(),
            reason: Some(reason),
            patch_sha256: None,
            undone: job.undone && job.left.is_empty(),
            applied: false,
            dropped: false,
        };
        if let Err(e) = turn_patch::save_unavailable(&job.dir, &record) {
            self.record_diagnostic("turn-patch", format!("#{id}: {e}"));
        }
    }

    fn persist_copy_patch(&mut self, id: usize) {
        let holder = self.jobs[id - 1]
            .continued_from
            .filter(|_| self.jobs[id - 1].status != Status::Done && self.jobs[id - 1].worktree.is_none());
        let target = holder.unwrap_or(id);
        let Some(job) = self.jobs.get(target.saturating_sub(1)) else {
            return;
        };
        let (Some(wt), Some(base)) = (job.worktree.clone(), job.base.clone()) else {
            return;
        };
        let patch = git(&wt, &["add", "-A"]).and_then(|_| {
            copy_patch::git_literal_raw(
                &wt,
                &[
                    "diff",
                    "--cached",
                    "--no-renames",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--binary",
                    &base,
                ],
            )
        });
        let patch = match patch {
            Ok(patch) => patch,
            Err(e) => {
                self.record_diagnostic("turn-patch", format!("#{target}: {e}"));
                let job = &self.jobs[target - 1];
                if turn_patch::load_record(&job.dir).is_none() {
                    let agent = match job.kind {
                        Kind::Agent { agent, .. } => agent.name().to_string(),
                        _ => "unknown".into(),
                    };
                    let record = turn_patch::TurnRecord {
                        job: target,
                        kind: "copy".into(),
                        status: Self::job_status_label(job),
                        agent,
                        before: Some(base),
                        after: None,
                        undoable: Vec::new(),
                        observed: job.touched.iter().cloned().collect(),
                        capture: "unavailable".into(),
                        reason: Some(e),
                        patch_sha256: None,
                        undone: false,
                        applied: job.is_fully_applied(),
                        dropped: false,
                    };
                    if let Err(save_err) = turn_patch::save_unavailable(&job.dir, &record) {
                        self.record_diagnostic("turn-patch", format!("#{target}: {save_err}"));
                    }
                }
                return;
            }
        };
        let job = &self.jobs[target - 1];
        let agent = match job.kind {
            Kind::Agent { agent, .. } => agent.name().to_string(),
            _ => "unknown".into(),
        };
        let observed = turn_patch::patch_paths(&patch);
        let record = turn_patch::TurnRecord {
            job: target,
            kind: "copy".into(),
            status: Self::job_status_label(job),
            agent,
            before: Some(base),
            after: None,
            undoable: Vec::new(),
            observed,
            capture: "git".into(),
            reason: None,
            patch_sha256: None,
            undone: false,
            applied: job.is_fully_applied(),
            dropped: false,
        };
        if let Err(e) = turn_patch::save(&job.dir, &record, &patch) {
            self.record_diagnostic("turn-patch", format!("#{target}: {e}"));
        }
    }

    /// `/diff N PATH`: show one file's change with numbered hunks and persist the snapshot for `/apply N PATH:1,3`.
    pub fn diff_file(&self, id: usize, path: &str) -> Result<String, String> {
        let job = match self.active_copy(id) {
            Ok(job) if job.worktree.is_some() && job.base.is_some() => job,
            _ => {
                let patch = self.saved_patch(id)?;
                if patch.is_empty() {
                    return Ok(format!("  #{id} changed nothing"));
                }
                return turn_patch::extract_file_patch(&patch, path)
                    .ok_or_else(|| format!("#{id} did not change {path}"));
            }
        };
        let (Some(wt), Some(base)) = (&job.worktree, &job.base) else {
            return Err(format!("#{id} is not a write job with a worktree"));
        };
        let entry = copy_patch::load_file_entry(wt, base, path)?;
        if entry.supports_hunks() {
            let mut snaps = copy_patch::load_snapshots(&job.dir);
            snaps.insert(
                path.to_string(),
                copy_patch::DiffSnapshot {
                    patch_sha: copy_patch::patch_sha(&entry.raw_patch),
                    hunks: entry.hunks.iter().map(|h| h.fingerprint.clone()).collect(),
                },
            );
            copy_patch::save_snapshots(&job.dir, &snaps)?;
        }
        Ok(copy_patch::format_file_diff(id, &entry, &job.applied))
    }

    /// Applies all remaining unapplied parts of a finished write job's change to the owner's files.
    pub fn apply(&mut self, id: usize) -> Result<String, String> {
        self.apply_with_override(id, false)
    }

    /// Like `apply`, with an explicit `allow_protected` override for diffs that touch paths listed
    /// in `ringo.guardrails.json`.
    pub fn apply_with_override(&mut self, id: usize, allow_protected: bool) -> Result<String, String> {
        self.apply_selection(id, &[], allow_protected)
    }

    /// Applies all remaining changes (`specs` empty), specific files (`PATH...`), or selected hunks (`PATH:1,3`).
    /// Checks guardrails against only what is being applied, validates the patch before touching disk, and leaves
    /// the folder, index, and job untouched on any refusal.
    pub fn apply_selection(&mut self, id: usize, specs: &[String], allow_protected: bool) -> Result<String, String> {
        let (wt, base, job_dir, applied_before) = {
            let job = self.active_copy(id)?;
            if job.status != Status::Done {
                return Err(format!("#{id} has not finished successfully"));
            }
            if job.is_fully_applied() && specs.is_empty() {
                return Err(format!("#{id} was already applied"));
            }
            let (Some(wt), Some(base)) = (&job.worktree, &job.base) else {
                return Err(format!("#{id} is not a write job with a worktree"));
            };
            (wt.clone(), base.clone(), job.dir.clone(), job.applied.clone())
        };
        self.idle(&format!("/apply {id}"))?;

        let entries = copy_patch::list_diff_files(&wt, &base)?;
        if entries.is_empty() {
            return Err(format!("#{id} changed nothing"));
        }

        let mut selected_patch: Vec<u8> = Vec::new();
        let mut selected_paths: Vec<String> = Vec::new();
        let mut apply_whole: Vec<(String, String)> = Vec::new();
        let mut apply_hunks: Vec<(String, String, usize)> = Vec::new();
        let selecting_all = specs.is_empty();

        if selecting_all {
            for entry in &entries {
                if let Some(bytes) = copy_patch::build_remaining_hunk_patch(entry, &applied_before) {
                    selected_patch.extend_from_slice(&bytes);
                    selected_paths.push(entry.path.clone());
                    apply_whole.push((entry.path.clone(), copy_patch::patch_sha(&entry.raw_patch)));
                }
            }
            if selected_paths.is_empty() {
                self.jobs[id - 1].applied.mark_all(
                    entries
                        .into_iter()
                        .map(|e| (e.path, copy_patch::patch_sha(&e.raw_patch))),
                );
                return Err(format!("#{id} was already applied"));
            }
        } else {
            let mut snaps = copy_patch::load_snapshots(&job_dir);
            let mut seen_paths = BTreeSet::new();
            for raw_spec in specs {
                let (path, wanted_hunks) = copy_patch::parse_hunk_spec(raw_spec)?;
                let entry = entries
                    .iter()
                    .find(|e| e.path == path)
                    .ok_or_else(|| format!("#{id}: `{path}` is not changed in this copy"))?;
                if applied_before.is_entry_applied(entry) {
                    return Err(format!("#{id}: `{path}` was already applied"));
                }
                if !seen_paths.insert(path.clone()) {
                    return Err(format!("#{id}: `{path}` was named more than once"));
                }
                match wanted_hunks {
                    None => {
                        let Some(bytes) = copy_patch::build_remaining_hunk_patch(entry, &applied_before) else {
                            return Err(format!("#{id}: `{path}` was already applied"));
                        };
                        selected_patch.extend_from_slice(&bytes);
                        selected_paths.push(path.clone());
                        apply_whole.push((path, copy_patch::patch_sha(&entry.raw_patch)));
                    }
                    Some(indices) => {
                        if !entry.supports_hunks() {
                            let reason = entry.whole_reason().unwrap_or("whole file only");
                            return Err(format!(
                                "#{id}: `{path}` ({reason}) cannot be applied by hunk; apply it whole with `/apply {id} {path}`"
                            ));
                        }
                        let live_sha = copy_patch::patch_sha(&entry.raw_patch);
                        let stale = snaps.get(&path).is_none_or(|snap| snap.patch_sha != live_sha);
                        if stale {
                            snaps.insert(
                                path.clone(),
                                copy_patch::DiffSnapshot {
                                    patch_sha: live_sha,
                                    hunks: entry.hunks.iter().map(|h| h.fingerprint.clone()).collect(),
                                },
                            );
                            let _ = copy_patch::save_snapshots(&job_dir, &snaps);
                            let refreshed = copy_patch::format_file_diff(id, entry, &applied_before);
                            return Err(format!(
                                "the copy changed since `/diff {id} {path}` was shown (or it was not shown yet); nothing was applied. Showing it again:\n{refreshed}"
                            ));
                        }
                        let (bytes, picked) = copy_patch::build_hunk_patch(&entry.raw_patch, &indices)?;
                        for hunk in &picked {
                            if applied_before.is_hunk_applied(&path, &hunk.fingerprint) {
                                return Err(format!(
                                    "#{id}: `{path}` hunk {} was already applied; nothing was applied",
                                    hunk.index
                                ));
                            }
                        }
                        let total = entry.hunks.len();
                        selected_patch.extend_from_slice(&bytes);
                        selected_paths.push(path.clone());
                        for hunk in picked {
                            apply_hunks.push((path.clone(), hunk.fingerprint, total));
                        }
                    }
                }
            }
        }

        // Guardrails check ONLY what is being applied, not the whole change.
        if let Some(g) = guardrails::Guardrails::load(&self.repo)? {
            let hits = g.protected_hits(&selected_paths);
            if !hits.is_empty() && !allow_protected {
                return Err(format!(
                    "guardrail blocked /apply #{id}: touches protected path(s): {}.\nInspect with /diff {id}, or run `/apply {id} --allow-protected` if intentional.",
                    hits.join(", ")
                ));
            }
        }

        let tmp_patch = job_dir.join("apply.patch");
        fs::write(&tmp_patch, &selected_patch).map_err(|e| e.to_string())?;
        let file = tmp_patch.to_string_lossy().into_owned();
        let stat_result = (|| -> Result<String, String> {
            let use_3way = if git(&self.repo, &["apply", "--check", &file]).is_ok() {
                false
            } else if git(&self.repo, &["--no-optional-locks", "status", "--porcelain"])?.is_empty() {
                git(&self.repo, &["apply", "--check", "--3way", &file])
                    .map_err(|e| format!("{e}\n#{id} is untouched; inspect it with /diff {id}"))?;
                true
            } else {
                return Err(format!(
                    "your files changed where #{id} edits them, so nothing was applied; /diff {id} shows its \
                                    change (commit or stash yours and /apply {id} again for a three-way merge)"
                ));
            };
            let stat = git(&self.repo, &["apply", "--stat", &file])?;
            if use_3way {
                git(&self.repo, &["apply", "--3way", &file])?;
            } else {
                git(&self.repo, &["apply", &file])?;
            }
            Ok(stat)
        })();
        let _ = fs::remove_file(&tmp_patch);
        let stat = stat_result?;

        let applied = &mut self.jobs[id - 1].applied;
        if selecting_all {
            applied.mark_all(
                entries
                    .iter()
                    .map(|e| (e.path.clone(), copy_patch::patch_sha(&e.raw_patch))),
            );
        } else {
            for (p, sha) in apply_whole {
                applied.mark_file_applied_with_sha(&p, sha);
            }
            for (p, fp, total) in apply_hunks {
                applied.mark_hunk_applied(&p, fp, total);
            }
            if entries.iter().all(|e| applied.is_entry_applied(e)) {
                applied.applied_all = true;
            }
        }
        let fully = self.jobs[id - 1].is_fully_applied();
        if let Err(e) = turn_patch::update_flags(&self.jobs[id - 1].dir, None, Some(fully), None) {
            self.record_diagnostic("turn-patch", format!("#{id}: {e}"));
        }
        Ok(stat)
    }

    /// Removes a finished write job's worktree (its folder and logs stay). Refuses when changes were not applied
    /// unless `force` is true; an unchanged copy goes at once.
    pub fn drop_worktree(&mut self, id: usize) -> Result<(), String> {
        self.drop_worktree_with_force(id, false)
    }

    pub fn drop_worktree_with_force(&mut self, id: usize, force: bool) -> Result<(), String> {
        let job = self.active_copy(id)?;
        if job.running() {
            return Err(format!("#{id} is running; /kill it first"));
        }
        let wt = job.worktree.clone().ok_or(format!("#{id} has no worktree"))?;
        if !force && !job.unchanged && !job.is_fully_applied() {
            let has_unapplied = match &job.base {
                Some(base) if wt.is_dir() => {
                    copy_patch::git_literal_raw(&wt, &["diff", "--no-renames", "--name-status", "-z", base])
                        .and_then(|raw| copy_patch::parse_name_status_z(&raw))
                        .map(|statuses| {
                            statuses.iter().any(|(_, path)| {
                                if !job.applied.is_file_applied(path) {
                                    return true;
                                }
                                if let Some(saved_sha) = job.applied.file_hashes.get(path) {
                                    let live = copy_patch::git_literal_raw(
                                        &wt,
                                        &[
                                            "diff",
                                            "--no-renames",
                                            "--no-ext-diff",
                                            "--no-textconv",
                                            "--binary",
                                            base,
                                            "--",
                                            path,
                                        ],
                                    );
                                    return match live {
                                        Ok(bytes) => &copy_patch::patch_sha(&bytes) != saved_sha,
                                        Err(_) => true,
                                    };
                                }
                                false
                            })
                        })
                        .unwrap_or(true)
                        || git(&wt, &["ls-files", "--others", "--exclude-standard"])
                            .map(|u| !u.is_empty())
                            .unwrap_or(true)
                }
                _ => true,
            };
            if has_unapplied {
                return Err(format!(
                    "#{id} has changes that were not applied; inspect with /diff {id}, apply with /apply {id}, or run /drop {id} --force to remove it"
                ));
            }
        }
        self.persist_copy_patch(id);
        git(&self.repo, &["worktree", "remove", "--force", &wt.to_string_lossy()])?;
        self.jobs[id - 1].worktree = None;
        if let Err(e) = turn_patch::update_flags(&self.jobs[id - 1].dir, None, None, Some(true)) {
            self.record_diagnostic("turn-patch", format!("#{id}: {e}"));
        }
        Ok(())
    }

    /// `/note N PATH:LINE TEXT`: saves a comment on a line of job N's change beside the job.
    pub fn add_note(&mut self, id: usize, path: &str, line: usize, text: &str) -> Result<ReviewNote, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("note text cannot be empty".into());
        }
        let (wt, base, job_dir) = {
            let job = self.active_copy(id)?;
            let (Some(wt), Some(base)) = (&job.worktree, &job.base) else {
                return Err(format!("#{id} is not a write job with a worktree"));
            };
            (wt.clone(), base.clone(), job.dir.clone())
        };
        let line_text = copy_patch::extract_line_from_patch(&wt, &base, path, line)?;
        let note = ReviewNote {
            path: path.to_string(),
            line,
            line_text,
            text: text.to_string(),
            sent: false,
        };
        let job = &mut self.jobs[id - 1];
        job.notes.push(note.clone());
        copy_patch::save_notes(&job_dir, &job.notes)?;
        Ok(note)
    }

    /// `/note N`: returns all comments kept beside job N.
    pub fn list_notes(&self, id: usize) -> Result<Vec<ReviewNote>, String> {
        let job = self.active_copy(id)?;
        Ok(job.notes.clone())
    }

    /// `/note N send`: sends all unsent notes in one turn in the same copy and same conversation.
    pub fn send_notes(&mut self, id: usize) -> Result<usize, String> {
        let (agent, unsent) = {
            let job = self.active_copy(id)?;
            let Kind::Agent { agent, write: true } = job.kind else {
                return Err(format!("#{id} is not a write job"));
            };
            let unsent: Vec<ReviewNote> = job.notes.iter().filter(|n| !n.sent).cloned().collect();
            (agent, unsent)
        };
        if unsent.is_empty() {
            return Err(format!("#{id} has no unsent notes"));
        }
        let mut prompt = String::from(
            "Please address these review comments in this copy. Each lists the file, line, line text from the change, and comment:\n",
        );
        for (i, n) in unsent.iter().enumerate() {
            prompt.push_str(&format!(
                "\n{}. {}:{}\n   Line: {}\n   Comment: {}\n",
                i + 1,
                n.path.replace("[image:", "[image :"),
                n.line,
                n.line_text.replace("[image:", "[image :"),
                n.text.replace("[image:", "[image :")
            ));
        }
        let new_id = self.launch_turn(
            agent,
            true,
            &prompt,
            None,
            By::FollowUp {
                from: id,
                mark_notes_sent: true,
            },
        )?;
        Ok(new_id)
    }

    /// Starts a follow-up turn in the same copy and same conversation as job `id`.
    /// Never runs `{#N}`, `@file`, or `[image:...]` expansion on `prompt`, and leaves unsent `/note` comments intact.
    pub fn launch_copy_followup(&mut self, id: usize, agent: Agent, prompt: &str) -> Result<usize, String> {
        self.launch_turn(
            agent,
            true,
            prompt,
            None,
            By::FollowUp {
                from: id,
                mark_notes_sent: false,
            },
        )
    }

    /// Prepares `/commit N [NAME]` without mutating the repo, index, branch, or stash.
    pub fn prepare_commit(&self, id: usize, requested_name: Option<&str>) -> Result<copy_git::CommitPlan, String> {
        if !self.git {
            return Err("/commit needs a git project".into());
        }
        let job = self.active_copy(id)?;
        if job.running() {
            return Err(format!("#{id} is running; wait for it to finish"));
        }
        if job.status != Status::Done {
            return Err(format!("#{id} has not finished successfully"));
        }
        let (head_then, base_tree, result_tree) = match (&job.worktree, &job.base, &job.before, &job.after) {
            (Some(wt), Some(base), ..) => {
                git(wt, &["add", "-A"])?;
                let result_tree = git(wt, &["write-tree"])?;
                let base_tree = git(&self.repo, &["rev-parse", "--verify", &format!("{base}^{{tree}}")])?;
                let head_then = job
                    .head_then
                    .clone()
                    .or_else(|| git(&self.repo, &["rev-parse", "--verify", "-q", &format!("{base}^")]).ok())
                    .ok_or_else(|| format!("the folder had no commit when #{id} began"))?;
                (head_then, base_tree, result_tree)
            }
            (_, _, Some(before), Some(after)) => {
                let head_then = job
                    .head_then
                    .clone()
                    .ok_or_else(|| format!("the folder's starting commit was not recorded for #{id}"))?;
                (head_then, before.clone(), after.clone())
            }
            _ => {
                return Err(format!(
                    "#{id} has no recorded change (neither a copy nor a before/after snapshot)"
                ));
            }
        };
        copy_git::prepare_commit_plan(
            &self.repo,
            id,
            &job.title_full,
            requested_name,
            &head_then,
            &base_tree,
            &result_tree,
        )
    }

    /// Executes a previously shown `CommitPlan` without running any commit hooks.
    pub fn execute_commit(&mut self, plan: &copy_git::CommitPlan) -> Result<String, String> {
        let sha = copy_git::execute_commit_plan(&self.repo, plan)?;
        self.record_committed(plan, sha)
    }

    /// Records a committed branch on job `plan.job_id`, clearing any stale push/PR linkage.
    pub fn record_committed(&mut self, plan: &copy_git::CommitPlan, sha: String) -> Result<String, String> {
        let _ = self.job(plan.job_id)?;
        let job = &mut self.jobs[plan.job_id - 1];
        job.branch = Some(plan.branch.clone());
        job.commit_sha = Some(sha.clone());
        job.pushed_remote = None;
        job.pr = None;
        Ok(copy_git::format_commit_result(plan, &sha))
    }

    /// Records the remote to which job `id`'s branch was pushed.
    pub fn record_pushed(&mut self, id: usize, remote: String) -> Result<(), String> {
        let job = self.job(id)?;
        let _ = job;
        self.jobs[id - 1].pushed_remote = Some(remote);
        Ok(())
    }

    /// Records the pull request linked to job `id`.
    pub fn record_pr(&mut self, id: usize, pr: copy_git::PrState) -> Result<(), String> {
        let job = self.job(id)?;
        let _ = job;
        self.jobs[id - 1].pr = Some(pr);
        Ok(())
    }

    /// Inlines `{#N}`: job N's reply, and its change for a write job. Only finished jobs can be handed off.
    pub fn expand(&self, prompt: &str) -> Result<String, String> {
        let mut out = String::new();
        let mut rest = prompt;
        while let Some(start) = rest.find("{#") {
            // Only `{#` digits `}` is a handoff; anything else (a template comment `{# note #}`) stays as written.
            let tail = &rest[start + 2..];
            let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
            if digits == 0 || !tail[digits..].starts_with('}') {
                out.push_str(&rest[..start + 2]);
                rest = tail;
                continue;
            }
            let n: usize = tail[..digits].parse().map_err(|_| "write {#N} with a job number")?;
            let job = self.job(n)?;
            if job.status != Status::Done {
                return Err(format!(
                    "#{n} has not finished successfully, so it cannot be handed off"
                ));
            }
            out.push_str(&rest[..start]);
            out.push_str(&format!(
                "\n--- reply of job #{n} ---\n{}\n",
                job.reply().trim_end().replace("[image:", "[image :")
            ));
            // The change as text: a binary file is one "Binary files ... differ" line, not base85 the agent cannot
            // read (a 20 KB binary file was 19,546 tokens of it). /apply keeps the binary patch.
            let patch = match (&job.worktree, &job.base, &job.before, &job.after) {
                (Some(wt), Some(base), ..) => {
                    git(wt, &["add", "-A"])?;
                    Some(git_raw(wt, &["diff", "--cached", base])?)
                }
                (_, _, Some(before), Some(after)) => Some(run_git(self.folder(), &["diff", before, after])?),
                _ => None,
            };
            if let Some(patch) = patch.filter(|p| !p.is_empty()) {
                out.push_str(&format!(
                    "--- change made by job #{n} ---\n{}\n",
                    String::from_utf8_lossy(&patch).replace("[image:", "[image :")
                ));
            }
            out.push_str("---\n");
            rest = &tail[digits + 1..];
        }
        out.push_str(rest);
        Ok(out)
    }

    /// `prompt` with `{#N}` inlined, then what the mentions in `words`, the owner's own part of it, add. Text a mention
    /// or a handoff brought in is not scanned again.
    pub fn expand_owner(&self, prompt: &str, words: &str, agents: &[&str]) -> Result<(String, Option<String>), String> {
        let mentioned = mentions::expand(words, &self.repo, self.git, agents)?;
        let mut text = self.expand(prompt)?;
        text.push_str(mentioned.text.strip_prefix(words).unwrap_or(""));
        Ok((text, mentioned.note))
    }

    /// Stops every running job (the shell is closing).
    pub fn shutdown(&mut self) {
        if let Ok(checks) = self.check_store() {
            checks.shutdown();
        }
        // the kept processes between turns: their input closes, and they exit at its end (the stops below are for turns)
        self.warm.shutdown_all();
        #[cfg(unix)]
        for broker in self.jobs.iter_mut().filter_map(|j| j.secret_broker.take()) {
            broker.stop();
        }
        for job in self.jobs.iter().filter(|j| j.running()) {
            if let Some(pid) = job.pid {
                job.request_cancel();
                stop_group(pid, Duration::from_millis(1500), matches!(job.kind, Kind::Ringo { .. }));
            }
        }
        // Let the last signal land before the process exits: on Unix only until every group is gone (most go within a
        // millisecond of TERM), at most the 3.1 s the TERM, INT and KILL steps take.
        let groups: Vec<u32> = self.jobs.iter().filter(|j| j.running()).filter_map(|j| j.pid).collect();
        let deadline = Instant::now() + Duration::from_millis(3100);
        while !groups.is_empty() && Instant::now() < deadline {
            #[cfg(unix)]
            {
                // SAFETY: signal 0 only checks whether the group exists. EPERM: only zombies are left.
                if groups
                    .iter()
                    .all(|&g| unsafe { libc::killpg(g as libc::pid_t, 0) } != 0)
                {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(15));
        }
        // Their last events, so every stopped job ends here and is in the usage record.
        let until = Instant::now() + Duration::from_millis(500);
        while self.jobs.iter().any(Job::running) && Instant::now() < until {
            self.pump();
            thread::sleep(Duration::from_millis(10));
        }
        self.pump();
        // A Unix restart keeps this PID. Explicitly retire commands whose
        // state will no longer be reachable from the new session.
        self.end_background();
    }
}

// --- Agents the owner has set up, and their sign-in -------------------------------------------------------------

/// True when a provider note is a model action that proves the turn's prompt reached the model. Turn and thread
/// creation identify the conversation but are not delivery, and a usage note is not either: a resumed thread's
/// unchanged cumulative total is history, so the token accounting decides from the turn's own increment.
fn note_acknowledges_delivery(note: &Note) -> bool {
    matches!(
        note,
        Note::Step(_) | Note::Looked { .. } | Note::Partial(_) | Note::Reply(_)
    )
}

/// Whether a turn's `sent` is the owner's own message and nothing else: they typed it (`owner_typed`: no /discuss
/// opener, revision or asking agent's question), it reads, it starts a fresh thread, and Ringo put no record, earlier
/// turns or context around it. Only such a turn lets the local worker read the files it names (`--raw-user-prompt`).
fn raw_owner_turn(owner_typed: bool, write: bool, resume: Option<&str>, sent: &str, prompt: &str) -> bool {
    owner_typed && !write && resume.is_none() && sent == prompt
}

fn agents_file(root: &Path) -> PathBuf {
    root.join("agents.json")
}

/// The owner's agents.json: `agents` (the ones set up) and `custom` (entries they added), or an empty one.
fn read_agents_file(root: &Path) -> serde_json::Value {
    fs::read(agents_file(root))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}))
}

/// Runs a read-modify-write of agents.json holding an exclusive lock, so two shells saving at once cannot drop each
/// other's change (std's File::lock: flock on Unix, LockFileEx on Windows).
fn with_agents_lock<T>(root: &Path, change: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    private_dir(root)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join("agents.json.lock"))
        .map_err(|e| format!("agents.json.lock: {e}"))?;
    lock.lock().map_err(|e| format!("agents.json.lock: {e}"))?; // released when `lock` closes
    let result = change();
    drop(lock);
    result
}

/// Written whole and renamed into place, so a crash or a second shell cannot leave half a file.
fn write_agents_file(root: &Path, value: &serde_json::Value) -> Result<(), String> {
    private_dir(root)?;
    let (path, tmp) = (
        agents_file(root),
        root.join(format!("agents.json.tmp{}", std::process::id())),
    );
    fs::write(&tmp, format!("{value:#}\n"))
        .and_then(|_| fs::rename(&tmp, &path))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Registers the owner's own entries from `root`/agents.json; the reason for each one that cannot run.
pub fn load_custom_agents(root: &Path) -> Vec<String> {
    register_custom(&read_agents_file(root))
}

fn register_custom(file: &serde_json::Value) -> Vec<String> {
    let mut problems = Vec::new();
    for entry in file.get("custom").and_then(|c| c.as_array()).into_iter().flatten() {
        match Spec::from_json(entry, true) {
            Ok(spec) if Agent::from_name(&spec.name).is_some_and(|a| a.spec() == &spec) => {} // loaded already
            Ok(spec) => {
                if let Err(e) = Agent::register(spec) {
                    problems.push(e);
                }
            }
            Err(e) => problems.push(e),
        }
    }
    problems
}

/// The vendor account folder an agent's turns sign in from, as (vendor, folder): `CODEX_HOME=` or
/// `CLAUDE_CONFIG_DIR=` in its command when the owner set one, else the vendor CLI's usual folder. None for agents
/// whose credentials Ringo cannot see (agy, local models, other programs).
pub fn credential_home(spec: &Spec) -> Option<(&'static str, String)> {
    if let Some(folder) = &spec.account {
        let vendor = match spec.adapter {
            Adapter::Codex => "OpenAI",
            _ => "Anthropic",
        };
        return Some((vendor, folder.display().to_string()));
    }
    let words = std::iter::once(spec.program.as_str()).chain(spec.args.iter().map(String::as_str));
    for word in words.clone() {
        if let Some(dir) = word.strip_prefix("CODEX_HOME=") {
            return Some(("OpenAI", dir.to_string()));
        }
        if let Some(dir) = word.strip_prefix("CLAUDE_CONFIG_DIR=") {
            return Some(("Anthropic", dir.to_string()));
        }
    }
    let runs = |name: &str| {
        words
            .clone()
            .any(|w| Path::new(w).file_stem().and_then(|s| s.to_str()) == Some(name))
    };
    let from_env = |var: &str, default: &str| {
        std::env::var(var)
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or(default.into())
    };
    if spec.adapter == Adapter::Codex || (spec.adapter == Adapter::Plain && runs("codex")) {
        return Some(("OpenAI", from_env("CODEX_HOME", "~/.codex")));
    }
    if spec.adapter == Adapter::Claude || (spec.adapter == Adapter::Plain && runs("claude")) {
        return Some(("Anthropic", from_env("CLAUDE_CONFIG_DIR", "~/.claude")));
    }
    None
}

/// Why `candidate` would pool vendor accounts with one of `others`: two agents of one vendor signing in from
/// different account folders. Ringo never spreads work over accounts, so such an agent is refused, unless it says it is
/// an account of its own (`Spec::account`), which the owner alone chooses and which Ringo gives no work by itself.
pub fn pooling_conflict<'a>(candidate: &Spec, others: impl IntoIterator<Item = &'a Spec>) -> Option<String> {
    let (vendor, home) = credential_home(candidate).filter(|_| candidate.account.is_none())?;
    others
        .into_iter()
        .filter(|o| o.name != candidate.name && o.account.is_none())
        .find_map(|other| {
            let (other_vendor, other_home) = credential_home(other)?;
            (other_vendor == vendor && other_home != home).then(|| {
                format!(
                    "{} signs in to {vendor} from {home}, but {} uses {other_home}: Ringo does not pool accounts. An \
                 account you choose yourself is added in Ringo's window",
                    candidate.name, other.name
                )
            })
        })
}

/// Adds the owner's entry for an agent Ringo does not ship, kept in `root`/agents.json for next time.
pub fn add_custom_agent(root: &Path, entry: serde_json::Value) -> Result<Agent, String> {
    let spec = Spec::from_json(&entry, true)?;
    if Agent::from_name(&spec.name).is_some() {
        return Err(format!("Ringo already has an agent called {}", spec.name));
    }
    let known: Vec<Agent> = Agent::all();
    if let Some(why) = pooling_conflict(&spec, known.iter().map(|a| a.spec())) {
        return Err(why);
    }
    with_agents_lock(root, || {
        let mut file = read_agents_file(root);
        if !file["custom"].is_array() {
            file["custom"] = serde_json::json!([]);
        }
        file["custom"].as_array_mut().unwrap().push(entry);
        write_agents_file(root, &file)
    })?;
    Agent::register(spec)
}

/// Adds another account of the owner's for `of` (Claude or Codex), called `name`: an agent on the same program with a
/// folder of its own to sign in from. It is not signed in yet, and only the owner chooses it (`Spec::account`).
pub fn add_account(root: &Path, of: Agent, name: &str) -> Result<Agent, String> {
    let base = of.spec();
    if base.custom || base.adapter.account_variable().is_none() {
        return Err(format!("{} takes no other account", base.name));
    }
    if !registry::valid_name(name) {
        return Err(format!("`{name}` cannot be a name: use letters, digits, - _ or ."));
    }
    if Agent::from_name(name).is_some() {
        return Err(format!("Ringo already has an agent called {name}"));
    }
    let folder = std::path::absolute(root.join("accounts").join(name)).map_err(|e| e.to_string())?;
    let mut make = fs::DirBuilder::new();
    make.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut make, 0o700);
    make.create(&folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    let entry = serde_json::json!({
        "name": name,
        "company": format!("{} (another account of yours)", base.company),
        "adapter": base.adapter.protocol().id(),
        "program": base.program,
        "install": base.install,
        "login": base.login,
        "read": true,
        "account": folder,
    });
    add_custom_agent(root, entry)
}

/// Takes the owner's entry `name` out of `root`/agents.json, out of the agents set up there, and out of this
/// process's active registry (`Agent::unregister`) so the name can be reused without restarting Ringo.
/// False when there was no such entry.
pub fn remove_custom_agent(root: &Path, name: &str) -> Result<bool, String> {
    let removed = with_agents_lock(root, || {
        let mut file = read_agents_file(root);
        let named = |v: &serde_json::Value| v.as_str().or(v["name"].as_str()) == Some(name);
        let Some(custom) = file["custom"].as_array_mut().filter(|c| c.iter().any(named)) else {
            return Ok(false);
        };
        custom.retain(|v| !named(v));
        if let Some(agents) = file["agents"].as_array_mut() {
            agents.retain(|v| !named(v));
        }
        write_agents_file(root, &file).map(|_| true)
    })?;
    if removed {
        let _ = Agent::unregister(name);
    }
    Ok(removed)
}

/// The agents set up with `ringo setup` (state_root()/agents.json), the owner's own entries registered first;
/// None before the first setup.
pub fn configured_agents() -> Option<Vec<Agent>> {
    let file = read_agents_file(&state_root());
    register_custom(&file);
    let agents: Vec<Agent> = file
        .get("agents")?
        .as_array()?
        .iter()
        .filter_map(|a| a.as_str().and_then(Agent::from_name))
        .collect();
    Some(agents)
}

/// Saves which agents are set up; the owner's own entries are kept as they are.
pub fn save_agents(agents: &[Agent]) -> Result<(), String> {
    save_agents_in(&state_root(), agents)
}

/// `save_agents` for the state folder `root`.
pub fn save_agents_in(root: &Path, agents: &[Agent]) -> Result<(), String> {
    with_agents_lock(root, || {
        let mut file = read_agents_file(root);
        file["agents"] = agents.iter().map(|a| a.name()).collect::<Vec<_>>().into();
        write_agents_file(root, &file)
    })
}

#[derive(Clone, Debug, PartialEq)]
pub enum SignIn {
    /// Signed in with the subscription login; the detail names it.
    Yes(String),
    No(String),
    /// The agent has no status command Ringo can read.
    Unknown,
}

/// Whether the agent is signed in the way Ringo runs it: a subscription login, with API keys removed from the
/// environment. Reads the agent's own status command; no model call is made.
/// A boolean environment switch: `1`, `true`, `yes` or `on`.
fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| is_on(&v))
}

fn is_on(value: &str) -> bool {
    matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

/// What a value of `RINGO_NATIVE_TOOLS` turns on: `Session::native_tools`, `native_choice`, `native_strict` and `native_cli`.
fn native_tools(value: &str) -> [bool; 4] {
    match value.trim().to_ascii_lowercase().as_str() {
        "strict" => [true, false, true, false],
        "choice" => [false, true, false, false],
        "additive" => [true, false, false, false],
        "cli" => [false, false, false, true],
        other => [is_on(other), is_on(other), false, false],
    }
}

pub fn sign_in(agent: Agent, program: &Path) -> SignIn {
    let adapter = agent.spec().adapter;
    if adapter == Adapter::Local {
        return SignIn::Yes("local".into());
    }
    if adapter == Adapter::Grok {
        return grok_sign_in(agent, program);
    }
    let console = match billing::signed_in(&state_root(), agent) {
        Some(Err(why)) => return SignIn::No(why),
        Some(Ok(billing::SignedIn::Key(which))) => return SignIn::Yes(which),
        Some(Ok(billing::SignedIn::Login)) => true,
        None => false,
    };
    let Some(args) = adapter.protocol().sign_in_status_args() else {
        return SignIn::Unknown;
    };
    let (ok, text) = match sign_in_status(agent, program, args) {
        Ok(said) => said,
        Err(why) => return SignIn::No(why),
    };
    match adapter {
        Adapter::Codex if ok && text.contains("ChatGPT") => SignIn::Yes("ChatGPT".into()),
        Adapter::Codex if ok => SignIn::No(format!("{} (Ringo uses the ChatGPT login)", text.trim())),
        Adapter::Claude => {
            let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
            match (
                v.get("loggedIn").and_then(|b| b.as_bool()),
                v.get("authMethod").and_then(|m| m.as_str()),
            ) {
                (Some(true), _) if console && billing::is_console_login(&v) => {
                    SignIn::Yes("Claude Console, your API credits".into())
                }
                (Some(true), Some(method)) if console => SignIn::No(format!(
                    "signed in with {method}, and /billing chose a Console login: `claude auth login --console`, or /billing \
                     claude plan"
                )),
                (Some(true), _) if billing::is_console_login(&v) => SignIn::No(
                    "signed in to the Claude Console, which bills API credits. To choose that: /billing claude api DOLLARS \
                     from login. For the plan: `claude auth login`"
                        .into(),
                ),
                (Some(true), Some("claude.ai")) => SignIn::Yes(format!(
                    "claude.ai{}",
                    v.get("subscriptionType")
                        .and_then(|s| s.as_str())
                        .map(|s| format!(", {s}"))
                        .unwrap_or_default()
                )),
                (Some(true), Some(method)) => {
                    SignIn::No(format!("signed in with {method}; Ringo uses the claude.ai login"))
                }
                _ => SignIn::No("not signed in".into()),
            }
        }
        _ => SignIn::No(parse::short(&text, 120)),
    }
}

/// Grok has no command that tells: it names the ways to sign in where it is greeted, a saved login among them only when
/// it has one (xai-org/grok-build at 2bdd1d6, `auth_method.rs`). That a key of its owner's may do instead is not a no.
fn grok_sign_in(agent: Agent, program: &Path) -> SignIn {
    let mut cmd = Command::new(program);
    agent.spec().use_account(&mut cmd);
    let folder = std::env::temp_dir();
    agent_command::grok_command(&mut cmd, agent.spec(), &folder);
    cmd.arg("stdio").current_dir(&folder);
    let Ok(hello) = serde_json::from_str(&parse::acp_initialize()) else {
        return SignIn::Unknown;
    };
    let told = ask_once(cmd, &[hello], |v| v["id"] == 1, Duration::from_secs(5)).unwrap_or_default();
    let ways: Vec<&str> = told["result"]["authMethods"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|way| way["id"].as_str())
        .collect();
    if ways.contains(&"cached_token") {
        SignIn::Yes("your Grok login".into())
    } else if ways.is_empty() || ways.contains(&"xai.api_key") {
        SignIn::Unknown
    } else {
        SignIn::No("not signed in".into())
    }
}

/// What `claude auth status` says, without the API keys of Ringo's own environment.
pub(crate) fn claude_status(program: &Path) -> Result<serde_json::Value, String> {
    let args = Adapter::Claude.protocol().sign_in_status_args();
    let claude = Agent::from_name("claude").ok_or("no claude agent")?;
    let (_, text) = sign_in_status(claude, program, args.ok_or("it has no status command")?)?;
    serde_json::from_str(&text).map_err(|_| "its status was not understood".into())
}

/// Runs an agent's own status command: whether it went well, and all it said.
fn sign_in_status(agent: Agent, program: &Path, args: &[&str]) -> Result<(bool, String), String> {
    output_of(agent, program, args, Duration::from_secs(3))
        .map_err(|_| "status probe timed out or failed; retry /task capabilities".into())
}

/// What a command of the agent's own program printed, and whether it went well. It is stopped after `limit`.
fn output_of(agent: Agent, program: &Path, args: &[&str], limit: Duration) -> Result<(bool, String), String> {
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null());
    agent_env(&mut cmd);
    agent.spec().use_account(&mut cmd);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let Ok(child) = cmd.spawn() else {
        return Err("it did not run".into());
    };
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    let out = match rx.recv_timeout(limit) {
        Ok(Ok(out)) => out,
        _ => {
            stop_group(pid, Duration::from_millis(100), false);
            return Err("it did not answer in time".into());
        }
    };
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok((out.status.success(), text))
}

// --- The owner's subscription plans: how much of each limit is used, asked of the agents with no model call -----

/// One limit of a plan: what it is, how much of it is used (0-100) and when it starts over (Unix seconds).
#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    pub name: String,
    pub percent: f64,
    pub resets: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    /// The plan's name as the agent reports it (max, plus, ...).
    pub name: String,
    pub windows: Vec<Window>,
    /// Anything else worth a line: reset credits left, extra usage.
    pub notes: Vec<String>,
}

/// Unix seconds of an ISO 8601 time such as `2026-11-02T04:30:00.368171+00:00` (fractions dropped).
pub fn iso_secs(text: &str) -> Option<u64> {
    let num = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, sec) = (
        num(0..4)?,
        num(5..7)?,
        num(8..10)?,
        num(11..13)?,
        num(14..16)?,
        num(17..19)?,
    );
    // days from 1970-01-01 to the date (H. Hinnant's days_from_civil)
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (mo + if mo > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    let tail = &text[19..];
    let tail = tail.trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let offset = match tail.as_bytes().first() {
        Some(b'+' | b'-') if tail.len() >= 6 => {
            let hours = tail.get(1..3)?.parse::<i64>().ok()?;
            let mins_part = tail.get(4..6)?.parse::<i64>().ok()?;
            let mins = hours * 60 + mins_part;
            if tail.starts_with('-') { -mins } else { mins }
        }
        _ => 0, // Z, or none
    };
    u64::try_from(days * 86_400 + h * 3600 + mi * 60 + sec - offset * 60).ok()
}

/// Bounded stdio JSON-RPC probe client used for one-shot metadata queries (`models`, `plan`, `sign_in`).
/// Uses `framing::FrameReader` so oversized or invalid UTF-8 lines fail closed, drains stderr (capped at 64 KiB)
/// for diagnostics, and supports sequential multi-step handshakes without pipelining.
struct StdioRpcProbe {
    child: Child,
    stdin: Option<std::process::ChildStdin>,
    rx: Receiver<Result<serde_json::Value, String>>,
    stderr: Arc<Mutex<Vec<u8>>>,
}

impl StdioRpcProbe {
    fn spawn(mut cmd: Command) -> Result<Self, String> {
        agent_env(&mut cmd);
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("{}: {e}", cmd.get_program().to_string_lossy()))?;
        let stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let stderr_pipe = child.stderr.take();
        let stderr = Arc::new(Mutex::new(Vec::<u8>::new()));
        if let Some(mut err_reader) = stderr_pipe {
            let sink = stderr.clone();
            thread::spawn(move || {
                const CAP: usize = 64 << 10;
                let mut buf = [0u8; 4096];
                loop {
                    match err_reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let mut guard = sink.lock().unwrap_or_else(|e| e.into_inner());
                            let room = CAP.saturating_sub(guard.len());
                            if room > 0 {
                                guard.extend_from_slice(&buf[..n.min(room)]);
                            }
                        }
                    }
                }
            });
        }
        let (tx, rx) = std::sync::mpsc::sync_channel(16);
        thread::spawn(move || {
            let mut frames = framing::FrameReader::new(BufReader::new(stdout), framing::MAX_FRAME);
            while let Some(frame) = frames.next_frame() {
                match frame {
                    framing::Frame::Line { text, .. } => {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
                            && tx.send(Ok(v)).is_err()
                        {
                            return;
                        }
                    }
                    framing::Frame::Oversized { bytes } => {
                        let _ = tx.send(Err(format!("oversized protocol frame ({bytes} bytes)")));
                        return;
                    }
                    framing::Frame::InvalidUtf8 => {
                        let _ = tx.send(Err("invalid UTF-8 in protocol stream".into()));
                        return;
                    }
                }
            }
        });
        Ok(Self {
            child,
            stdin: Some(stdin),
            rx,
            stderr,
        })
    }

    fn send_line(&mut self, line: &str) -> Result<(), String> {
        let stdin = self.stdin.as_mut().ok_or("stdin already closed")?;
        writeln!(stdin, "{line}").map_err(|e| e.to_string())?;
        stdin.flush().map_err(|e| e.to_string())
    }

    fn send_json(&mut self, value: &serde_json::Value) -> Result<(), String> {
        self.send_line(&value.to_string())
    }

    fn recv_matching(
        &self,
        wanted: impl Fn(&serde_json::Value) -> bool,
        deadline: Instant,
        limit: Duration,
    ) -> Result<serde_json::Value, String> {
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(self.with_stderr(format!("no answer within {} s", limit.as_secs())));
            }
            match self.rx.recv_timeout(remaining) {
                Ok(Ok(v)) if wanted(&v) => return Ok(v),
                Ok(Ok(_)) => continue,
                Ok(Err(why)) => return Err(why),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    return Err(self.with_stderr(format!("no answer within {} s", limit.as_secs())));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(self.with_stderr("ended before answering".into()));
                }
            }
        }
    }

    fn with_stderr(&self, base: String) -> String {
        let text = String::from_utf8_lossy(&self.stderr.lock().unwrap_or_else(|e| e.into_inner())).into_owned();
        match parse::stderr_gist(&text) {
            Some(gist) => format!("{base}: {}", parse::short(&gist, 120)),
            None => base,
        }
    }
}

impl Drop for StdioRpcProbe {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Writes `requests` to the program's stdin, one a line, and returns the first stdout line `wanted` accepts; the
/// program is stopped then, or after `limit`. Uses bounded `framing::FrameReader` and captures stderr for diagnostics.
fn ask_once(
    cmd: Command,
    requests: &[serde_json::Value],
    wanted: impl Fn(&serde_json::Value) -> bool,
    limit: Duration,
) -> Result<serde_json::Value, String> {
    let mut probe = StdioRpcProbe::spawn(cmd)?;
    for r in requests {
        probe.send_json(r)?;
    }
    let deadline = Instant::now() + limit;
    probe.recv_matching(wanted, deadline, limit)
}

/// The owner's plan as an agent reports it, asked without a model call: Claude Code's `get_usage` control request (a
/// session that is never sent a message), Codex's app-server `account/rateLimits/read`. Each takes about a second.
/// Claude marks `get_usage` experimental; when it fails, the shell falls back to the last turn's rate-limit event.
pub fn plan(agent: Agent, program: &Path) -> Result<Plan, String> {
    match agent.spec().adapter {
        Adapter::Claude => {
            let mut cmd = Command::new(program);
            agent.spec().use_account(&mut cmd);
            cmd.args([
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--safe-mode",
                "--no-session-persistence",
            ]);
            let ask = serde_json::json!({"type": "control_request", "request_id": "ringo-usage",
                                         "request": {"subtype": "get_usage", "skip_behaviors": true}});
            let v = ask_once(
                cmd,
                &[ask],
                |v| v["type"] == "control_response",
                Duration::from_secs(15),
            )?;
            if v.pointer("/response/subtype").and_then(|s| s.as_str()) != Some("success") {
                return Err(parse::short(
                    &v.pointer("/response/error").map(|e| e.to_string()).unwrap_or_default(),
                    120,
                ));
            }
            // a success with no limits in it: the plan read failed inside Claude (a busy usage endpoint, a login
            // without the scope), so the shell's fallback is used
            Some(claude_plan(&v["response"]["response"]))
                .filter(|p| !p.windows.is_empty())
                .ok_or("Claude could not read the plan's limits just now".into())
        }
        Adapter::Codex => {
            let mut cmd = Command::new(program);
            agent.spec().use_account(&mut cmd);
            cmd.args([
                "app-server",
                "-c",
                "forced_login_method=\"chatgpt\"",
                "-c",
                "model_provider=\"openai\"",
                "-c",
                "analytics.enabled=false",
            ]);
            let hello = serde_json::json!({"id": 1, "method": "initialize",
                                           "params": {"clientInfo": {"name": "ringo", "version": env!("CARGO_PKG_VERSION")}}});
            let ask = serde_json::json!({"id": 2, "method": "account/rateLimits/read", "params": {"excludeResetCreditDetails": true}});
            let v = ask_once(
                cmd,
                &[hello, serde_json::json!({"method": "initialized"}), ask],
                |v| v["id"] == 2,
                Duration::from_secs(15),
            )?;
            if let Some(e) = v.get("error") {
                return Err(parse::short(e["message"].as_str().unwrap_or("an error"), 120));
            }
            Ok(codex_plan(&v["result"]))
        }
        Adapter::Agy | Adapter::Local | Adapter::Plain | Adapter::Acp | Adapter::Grok => {
            Err("reports no plan usage".into())
        }
    }
}

/// Whether the owner's message names one of `agents`, as a natural word ("ask codex", "Codex:", "@codex")
/// without falsely triggering on code paths (`cli/src/codex.rs`), flags (`--codex`), or scoped symbols (`Adapter::Codex`).
fn names_agent(prompt: &str, agents: &[Agent]) -> bool {
    let names: Vec<&str> = agents.iter().map(|a| a.name()).collect();
    base_prompt::names_agent_smart(prompt, &names)
}

/// Asks one turn may make of other agents: with its own turn, an owner's message costs at most `1 + MAX_ASKS` turns
/// this way (a turn that was asked for cannot ask in its turn).
pub const MAX_ASKS: usize = 3;

/// How long a turn waits for the agent it asked, at most.
const ASK_WAIT: Duration = Duration::from_secs(900);
/// Maximum bytes accepted for a single JSON-RPC line on `serve_asks` stdio.
const ASK_LINE_MAX: usize = 1024 * 1024;
/// Maximum bytes accepted for an `ask_agent` question payload.
const ASK_QUESTION_MAX: usize = 256 * 1024;

/// Reads one UTF-8 line up to `max_bytes` (excluding newline) so an unbounded line cannot exhaust memory.
fn read_bounded_ask_line(reader: &mut impl BufRead, max_bytes: usize) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if buf.len().saturating_add(take) > max_bytes + 1 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("JSON-RPC line exceeds {max_bytes} byte limit"),
                ));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        let len = available.len();
        if buf.len().saturating_add(len) > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("JSON-RPC line exceeds {max_bytes} byte limit"),
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(len);
    }
    if buf.ends_with(b"\n") {
        buf.pop();
        if buf.ends_with(b"\r") {
            buf.pop();
        }
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// `ringo ask-server DIR PEER...`: the MCP server (stdio, one JSON-RPC message a line) a turn is given so its agent
/// can ask another agent here a question in the middle of its work. A call writes the ask into the turn's own folder
/// (`DIR/asks/N.json`) and waits for the answer beside it (`N.answer`): the shell that runs the turn starts the
/// other agent's and writes what it said (`Session::take_asks`). So the server reaches nothing by itself, and a
/// turn asks only whom its shell lets it.
pub fn serve_asks(
    dir: &Path,
    peers: &[String],
    mut input: impl BufRead,
    mut output: impl Write,
) -> std::io::Result<()> {
    use serde_json::json;
    let mut asked = 0;
    while let Some(line) = read_bounded_ask_line(&mut input, ASK_LINE_MAX)? {
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let Some(id) = msg.get("id").cloned() else { continue }; // a notification: nothing to answer
        let result = match msg["method"].as_str().unwrap_or("") {
            "initialize" => Ok(
                json!({"protocolVersion": msg["params"]["protocolVersion"].as_str().unwrap_or("2024-11-05"),
                                      "capabilities": {"tools": {}},
                                      "serverInfo": {"name": "ringo", "version": env!("CARGO_PKG_VERSION")}}),
            ),
            "ping" => Ok(json!({})),
            "tools/list" => {
                let mut tools = vec![json!({
                    "name": "ask_agent",
                    "description": "Ask one peer a read-only question and wait for its answer. Each peer costs one turn.",
                    "inputSchema": {"type":"object","required":["agent","question"],"properties":{
                        "agent":{"type":"string","enum":peers},"question":{"type":"string"}}}
                })];
                if peers.len() >= 2 {
                    tools.push(json!({
                        "name":"ask_agents",
                        "description":"Ask independent read-only questions concurrently. Returns answers by agent. Shared budget of three peer turns including handoffs.",
                        "inputSchema":{"type":"object","required":["requests"],"properties":{
                            "requests":{"type":"array","minItems":2,"maxItems":MAX_ASKS,"items":tools[0]["inputSchema"]}
                        }}
                    }));
                }
                let targets: Vec<_> = peers
                    .iter()
                    .filter(|p| {
                        Agent::from_name(p)
                            .is_some_and(|a| matches!(a.spec().adapter, Adapter::Claude | Adapter::Codex))
                    })
                    .collect();
                if !targets.is_empty() {
                    tools.push(json!({
                        "name":"handoff_agent",
                        "description":"Hand off implementation to a signed-in peer. Include scope, files, progress and tests. Default: finish your turn so the peer can continue in this folder under current permissions. Set parallel=true for an independent task in a private Git worktree while you continue your own work. One handoff per turn.",
                        "inputSchema":{"type":"object","required":["agent","brief"],"properties":{
                            "agent":{"type":"string","enum":targets},"brief":{"type":"string"},"parallel":{"type":"boolean","default":false}}}
                    }));
                }
                Ok(json!({"tools":tools}))
            }
            "tools/call" => {
                let said = peer_call(&dir.join("asks"), peers, &mut asked, &msg["params"]);
                let failed = said.is_err();
                Ok(json!({"content": [{"type": "text", "text": said.unwrap_or_else(|e| e)}], "isError": failed}))
            }
            other => Err(json!({"code": -32601, "message": format!("no method {other}")})),
        };
        let reply = match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
        };
        writeln!(output, "{reply}")?;
        output.flush()?;
    }
    Ok(())
}

/// Validate the entire batch before publishing. Publish all requests before waiting for any
/// response, with a single deadline and deterministic input order even on partial failure.
fn peer_call(asks: &Path, peers: &[String], asked: &mut usize, params: &serde_json::Value) -> Result<String, String> {
    let args = &params["arguments"];
    let tool = params["name"].as_str().unwrap_or_default();
    let transfer = tool == "handoff_agent";
    let parallel = match args.get("parallel") {
        None => false,
        Some(value) if transfer => value.as_bool().ok_or("parallel must be a boolean")?,
        _ => return Err("parallel is only for handoff_agent".into()),
    };
    let requests = match tool {
        "ask_agents" => args["requests"]
            .as_array()
            .filter(|a| a.len() >= 2)
            .ok_or("expected at least two requests")?
            .as_slice(),
        "ask_agent" | "handoff_agent" => std::slice::from_ref(args),
        _ => return Err("unknown peer tool".into()),
    };
    let remaining = MAX_ASKS - *asked;
    if remaining > 0 && requests.len() > remaining {
        return Err(format!(
            "remaining peer turns: {remaining}. Reduce this batch of {} or use ask_agent",
            requests.len()
        ));
    }
    if remaining == 0 {
        return Err(format!(
            "this turn has asked {asked} times already: go on with what you have"
        ));
    }
    let mut batch = Vec::new();
    for request in requests {
        let agent = request["agent"].as_str().ok_or("missing agent")?;
        if !peers.iter().any(|p| p == agent) {
            return Err(format!("there is no agent {agent} to ask here: {}", peers.join(", ")));
        }
        if batch.iter().any(|(a, _)| *a == agent) {
            return Err("duplicate peer".into());
        }
        let question = request[if transfer { "brief" } else { "question" }]
            .as_str()
            .ok_or("missing peer text")?;
        if question.trim().is_empty() || question.contains("[image:") || question.len() > ASK_QUESTION_MAX {
            return Err("invalid peer text, image attachment or size".into());
        }
        batch.push((agent, question));
    }
    let until = Instant::now() + ASK_WAIT;
    let pending: Vec<_> = batch
        .into_iter()
        .map(|(agent, question)| (agent, publish_ask(asks, asked, agent, question, transfer, parallel)))
        .collect();
    let mut results = Vec::new();
    for (agent, path) in pending {
        let answer = path.and_then(|path| wait_answer(&path, agent, until));
        if requests.len() == 1 {
            return answer;
        }
        results.push(serde_json::json!({"agent":agent,"ok":answer.is_ok(),"text":answer.unwrap_or_else(|e|e)}));
    }
    Ok(serde_json::Value::Array(results).to_string())
}

fn publish_ask(
    asks: &Path,
    asked: &mut usize,
    agent: &str,
    question: &str,
    transfer: bool,
    parallel: bool,
) -> Result<PathBuf, String> {
    private_dir(asks)?;
    let n = *asked + 1;
    let (file, part) = (asks.join(format!("{n}.json")), asks.join(format!("{n}.part")));
    fs::write(
        &part,
        serde_json::json!({"agent": agent, "question": question, "handoff":transfer, "parallel":parallel}).to_string(),
    )
    .and_then(|_| fs::rename(&part, &file))
    .map_err(|e| format!("the ask could not be written: {e}"))?;
    *asked = n;
    Ok(asks.join(format!("{n}.answer")))
}

fn wait_answer(answer: &Path, agent: &str, until: Instant) -> Result<String, String> {
    let mut pause = Duration::from_millis(20);
    loop {
        if let Some(v) = fs::read(answer)
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        {
            let text = v["text"].as_str().unwrap_or("").to_string();
            return if v["ok"] == true { Ok(text) } else { Err(text) };
        }
        if Instant::now() > until {
            return Err(format!("{agent} did not answer in time: go on without it"));
        }
        thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(100));
    }
}

/// An ask's answer, written whole and renamed into place, so the server never reads half of one.
fn answer_ask(file: &Path, ok: bool, text: &str) {
    let part = file.with_extension("answer.part");
    let _ =
        fs::write(&part, serde_json::json!({"ok": ok, "text": text}).to_string()).and_then(|_| fs::rename(&part, file));
}

/// A model an agent's plan offers: the name its program takes, what its maker says of it, and whether it is the one
/// the agent runs when none is chosen.
#[derive(Clone, Debug, PartialEq)]
pub struct Model {
    pub name: String,
    pub what: String,
    pub default: bool,
    /// The efforts it takes, by the provider's own names; empty when the provider lists none.
    pub efforts: Vec<String>,
}

/// Whether an agent's turns can be given a model (`Session::models`): Claude Code, Codex and agy take one, and so does
/// one that speaks ACP where it lists its models; a plain agent chooses its own.
pub fn takes_model(agent: Agent) -> bool {
    use Adapter::{Acp, Agy, Claude, Codex, Grok};
    matches!(agent.spec().adapter, Claude | Codex | Agy | Acp | Grok)
}

/// A model's name as it can go to an agent's program: one word of letters, digits and `. _ - : / [ ]`.
pub fn valid_model(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 80
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "._-:/[]".contains(c))
        && !name.starts_with('-')
}

/// The models an agent's plan offers, asked of the agent with no model call. Codex's app-server lists them
/// (`model/list`, about 0.3 s), agy has a command for it (`agy models`); Claude Code has no such list, so its models are
/// named by alias or full name. An ACP agent tells them of a session, which is opened for that and given nothing to do.
pub fn models(agent: Agent, program: &Path) -> Result<Vec<Model>, String> {
    if agent.spec().adapter == Adapter::Agy {
        let (ok, text) = output_of(agent, program, &["models"], Duration::from_secs(15))?;
        return match ok {
            true => Ok(agy_models(&text)),
            false => Err(parse::short(text.trim(), 120)),
        };
    }
    if matches!(agent.spec().adapter, Adapter::Acp | Adapter::Grok) {
        return acp_models(agent, program);
    }
    if agent.spec().adapter != Adapter::Codex {
        return Err("has no list of its models to read".into());
    }
    let mut cmd = Command::new(program);
    agent.spec().use_account(&mut cmd);
    cmd.args([
        "app-server",
        "-c",
        "forced_login_method=\"chatgpt\"",
        "-c",
        "model_provider=\"openai\"",
        "-c",
        "analytics.enabled=false",
    ]);
    let hello = serde_json::json!({"id": 1, "method": "initialize",
                                   "params": {"clientInfo": {"name": "ringo", "version": env!("CARGO_PKG_VERSION")}}});
    let ask = serde_json::json!({"id": 2, "method": "model/list", "params": {}});
    let v = ask_once(
        cmd,
        &[hello, serde_json::json!({"method": "initialized"}), ask],
        |v| v["id"] == 2,
        Duration::from_secs(15),
    )?;
    if let Some(e) = v.get("error") {
        return Err(parse::short(e["message"].as_str().unwrap_or("an error"), 120));
    }
    Ok(codex_models(&v["result"]))
}

fn rpc_error_message(e: &serde_json::Value) -> String {
    let msg = e["message"].as_str().unwrap_or("").trim();
    let more = e["data"]
        .as_str()
        .or(e["data"]["message"].as_str())
        .unwrap_or("")
        .trim();
    match (msg, more) {
        (_, "") if !msg.is_empty() => parse::short(msg, 120),
        ("", m) if !m.is_empty() => parse::short(m, 120),
        (m, more) if m.contains(more) => parse::short(m, 120),
        (m, more) if !m.is_empty() => parse::short(&format!("{m}: {more}"), 120),
        _ => "an error".into(),
    }
}

fn acp_models(agent: Agent, program: &Path) -> Result<Vec<Model>, String> {
    // in no project of the owner's: it is only asked what it has
    let folder = std::env::temp_dir().join(format!("ringo-models-{}", task::request_id()));
    fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let cwd = resolved(&folder);
    let mut cmd = Command::new(program);
    agent.spec().use_account(&mut cmd);
    if agent.spec().adapter == Adapter::Grok {
        agent_command::grok_command(&mut cmd, agent.spec(), &cwd);
        cmd.arg("stdio");
    } else {
        for arg in &agent.spec().args {
            cmd.arg(arg.replace("{cwd}", &cwd.to_string_lossy()));
        }
    }
    cmd.current_dir(&cwd);
    let limit = Duration::from_secs(20);
    let result = (|| -> Result<serde_json::Value, String> {
        let mut probe = StdioRpcProbe::spawn(cmd)?;
        let deadline = Instant::now() + limit;
        // 1. Sequential initialize handshake (id: 1) + protocolVersion validation
        probe.send_line(&parse::acp_initialize())?;
        let init = probe.recv_matching(
            |v| v.get("method").is_none() && v.get("id").and_then(|id| id.as_u64()) == Some(1),
            deadline,
            limit,
        )?;
        if let Some(e) = init.get("error") {
            return Err(rpc_error_message(e));
        }
        let version = &init["result"]["protocolVersion"];
        if version.as_u64() != Some(1) {
            return Err(format!("acp: the agent speaks protocol version {version}, and Ringo 1"));
        }
        let has_saved_login = init["result"]["authMethods"].as_array().into_iter().flatten().any(|m| {
            m["id"].as_str() == Some("cached_token") && matches!(m["type"].as_str().unwrap_or(""), "" | "agent")
        });
        // 2. session/new with monotonic integer id (2), handling -32000 cached_token authentication
        let mut next_id = 2u64;
        let mut tried_auth = false;
        loop {
            let req_id = next_id;
            next_id += 1;
            let open = serde_json::json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "method": "session/new",
                "params": {"cwd": cwd, "mcpServers": []},
            });
            probe.send_json(&open)?;
            let resp = probe.recv_matching(
                |v| v.get("method").is_none() && v.get("id").and_then(|id| id.as_u64()) == Some(req_id),
                deadline,
                limit,
            )?;
            if let Some(e) = resp.get("error") {
                let must_sign_in = e.get("code").and_then(|c| c.as_i64()) == Some(-32000);
                if must_sign_in && has_saved_login && !tried_auth {
                    tried_auth = true;
                    let auth_id = next_id;
                    next_id += 1;
                    let auth = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": auth_id,
                        "method": "authenticate",
                        "params": {"methodId": "cached_token"},
                    });
                    probe.send_json(&auth)?;
                    let auth_resp = probe.recv_matching(
                        |v| v.get("method").is_none() && v.get("id").and_then(|id| id.as_u64()) == Some(auth_id),
                        deadline,
                        limit,
                    )?;
                    if let Some(ae) = auth_resp.get("error") {
                        return Err(format!("not signed in ({})", rpc_error_message(ae)));
                    }
                    continue;
                }
                if must_sign_in {
                    return Err(format!("not signed in ({})", rpc_error_message(e)));
                }
                return Err(rpc_error_message(e));
            }
            return Ok(resp["result"].clone());
        }
    })();
    let _ = fs::remove_dir_all(&folder);
    let session = result?;
    let all = parse::acp_models(&session).into_iter();
    let named = all
        .filter(|(id, ..)| valid_model(id))
        .map(|(name, what, default)| Model {
            efforts: parse::acp_efforts(&session, &name),
            name,
            what,
            default,
        });
    Ok(named.collect())
}

/// Codex's `model/list` answer (codex-cli 0.167.0): the models it shows, the default first as it sends them.
pub fn codex_models(r: &serde_json::Value) -> Vec<Model> {
    r["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["hidden"] != true)
        .filter_map(|m| {
            Some(Model {
                name: m["model"].as_str().or(m["id"].as_str())?.to_string(),
                what: m["description"].as_str().unwrap_or("").to_string(),
                default: m["isDefault"] == true,
                efforts: m["supportedReasoningEfforts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|e| Some(e["reasoningEffort"].as_str()?.to_string()))
                    .collect(),
            })
        })
        .collect()
}

/// What `agy models` prints (agy 1.5.27): a line of its own, then a name, a tab and what it is called, for each.
pub fn agy_models(text: &str) -> Vec<Model> {
    text.lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(name, what)| (name.trim(), what.trim()))
        .filter(|(name, _)| valid_model(name))
        .map(|(name, what)| Model {
            name: name.into(),
            what: what.into(),
            default: false,
            efforts: Vec::new(), // its name says it
        })
        .collect()
}

fn claude_window(kind: &str) -> String {
    match kind {
        "session" | "five_hour" => "5 hours".into(),
        "weekly_all" | "seven_day" => "week".into(),
        other => other.replace('_', " "),
    }
}

/// Claude Code's `get_usage` answer (2.1.316): `rate_limits.limits` as its /usage shows them, else the two windows.
pub fn claude_plan(r: &serde_json::Value) -> Plan {
    let mut plan = Plan {
        name: r["subscription_type"].as_str().unwrap_or("").to_string(),
        ..Plan::default()
    };
    let limits = r
        .pointer("/rate_limits/limits")
        .and_then(|l| l.as_array())
        .cloned()
        .unwrap_or_default();
    // A window with no figure for how much is used is left out (here and in the readers below): shown as 0% it would
    // read as a limit with all of its room left.
    for l in &limits {
        if let Some(percent) = l["percent"].as_f64() {
            plan.windows.push(Window {
                name: claude_window(l["kind"].as_str().unwrap_or("")),
                percent,
                resets: l["resets_at"].as_str().and_then(iso_secs),
            });
        }
    }
    if limits.is_empty() {
        for key in ["five_hour", "seven_day"] {
            if let Some((w, percent)) = r["rate_limits"]
                .get(key)
                .and_then(|w| Some((w, w["utilization"].as_f64()?)))
            {
                plan.windows.push(Window {
                    name: claude_window(key),
                    percent,
                    resets: w["resets_at"].as_str().and_then(iso_secs),
                });
            }
        }
    }
    if r.pointer("/rate_limits/extra_usage/is_enabled")
        .and_then(|b| b.as_bool())
        == Some(true)
    {
        plan.notes.push("extra usage is on".into());
    }
    plan
}

/// The windows of a Claude turn's `rate_limit_event` (`rate_limit_info`), whose utilization is a fraction.
pub fn claude_plan_from_event(info: &serde_json::Value) -> Plan {
    let mut plan = Plan::default();
    for key in ["five_hour", "seven_day"] {
        let window = info
            .pointer(&format!("/unifiedWindows/{key}"))
            .and_then(|w| Some((w, w["utilization"].as_f64()?)));
        if let Some((w, used)) = window {
            plan.windows.push(Window {
                name: claude_window(key),
                percent: used * 100.0,
                resets: w["resetsAt"].as_u64(),
            });
        }
    }
    plan
}

/// Codex's `account/rateLimits/read` answer (codex-cli 0.170.0). The answer has the plan's own limit twice: as
/// `rateLimitsByLimitId.codex` and, as the older single bucket, `rateLimits`. The keyed one is preferred. A `rateLimits`
/// that names another limit than "codex" (a model's own bucket) is not the plan's and gives no gauges. Besides the two
/// windows, what the snapshot says of the account's credits, its spend limit and the limit that was reached is told.
pub fn codex_plan(r: &serde_json::Value) -> Plan {
    let limits = match r.pointer("/rateLimitsByLimitId/codex").filter(|l| l.is_object()) {
        Some(keyed) => keyed,
        None if r["rateLimits"]["limitId"].as_str().is_some_and(|id| id != "codex") => return Plan::default(),
        None => &r["rateLimits"],
    };
    let mut plan = Plan {
        name: limits["planType"].as_str().unwrap_or("").to_string(),
        ..Plan::default()
    };
    for key in ["primary", "secondary"] {
        let w = &limits[key];
        let Some(percent) = w["usedPercent"].as_f64() else {
            continue;
        };
        let name = match w["windowDurationMins"].as_u64() {
            Some(300) => "5 hours".to_string(),
            Some(10_080) => "week".to_string(),
            Some(m) if m % 1440 == 0 => format!("{} days", m / 1440),
            Some(m) => format!("{} hours", m / 60),
            None => key.to_string(),
        };
        plan.windows.push(Window {
            name,
            percent,
            resets: w["resetsAt"].as_u64(),
        });
    }
    if let Some(n) = r
        .pointer("/rateLimitResetCredits/availableCount")
        .and_then(|n| n.as_u64())
        .filter(|n| *n > 0)
    {
        plan.notes
            .push(format!("{n} full reset{} left", if n == 1 { "" } else { "s" }));
    }
    let credits = &limits["credits"];
    if credits["unlimited"] == true {
        plan.notes.push("credits unlimited".into());
    } else if credits["hasCredits"] == true
        && let Some(balance) = credits["balance"].as_str()
    {
        plan.notes.push(format!("credits balance {balance}"));
    }
    // a spend limit the account's owner set: how much of it is used, and when it starts over
    let spend = &limits["individualLimit"];
    if let (Some(used), Some(limit)) = (spend["used"].as_str(), spend["limit"].as_str()) {
        let now = limits::unix_now();
        let ends = spend["resetsAt"]
            .as_u64()
            .filter(|r| *r > now)
            .map(|r| format!(", starts over {}", limits::fmt_reset(r, now, limits::local_offset(now))))
            .unwrap_or_default();
        let left = spend["remainingPercent"]
            .as_i64()
            .map(|p| format!(", {p}% left"))
            .unwrap_or_default();
        plan.notes
            .push(format!("spend limit {used} of {limit} used{left}{ends}"));
    }
    if limits["spendControlReached"] == true {
        plan.notes.push("spend limit reached".into());
    }
    if let Some(reached) = limits["rateLimitReachedType"].as_str() {
        plan.notes.push(format!("limit reached: {}", reached.replace('_', " ")));
    }
    plan
}

#[cfg(test)]
mod tests {

    #[cfg(unix)]
    #[test]
    fn a_failed_exit_names_its_code_or_signal_and_why_and_a_stated_reason_wins() {
        use std::os::unix::process::ExitStatusExt;
        let (one, killed, ok) = (
            std::process::ExitStatus::from_raw(1 << 8),
            std::process::ExitStatus::from_raw(9),
            std::process::ExitStatus::from_raw(0),
        );
        let trace = "Error: boom\n    at x (y.js:1:1)\n";
        assert_eq!(super::exit_reason(&one, trace), "exit 1: Error: boom");
        assert_eq!(super::exit_reason(&one, ""), "exit 1");
        assert_eq!(super::exit_reason(&killed, ""), "ended by signal 9");
        let short = |stated, exit| super::stopped_short("no result event".into(), stated, exit, || trace.to_string());
        assert_eq!(
            short(false, Some(&one)),
            "exit 1: Error: boom",
            "the cause, not the symptom"
        );
        assert_eq!(
            short(true, Some(&one)),
            "no result event",
            "a reason the stream stated is kept"
        );
        assert_eq!(
            short(false, Some(&ok)),
            "no result event",
            "a clean exit says nothing more"
        );
        assert_eq!(
            short(false, None),
            "no result event",
            "an exit Ringo caused says nothing about the turn"
        );
        let unread = super::stopped_short("no result event".into(), true, Some(&one), || {
            panic!("stderr read for nothing")
        });
        assert_eq!(unread, "no result event");
    }

    #[test]
    fn a_long_stderr_is_read_from_its_tail_on_a_line_boundary() {
        let dir = std::env::temp_dir().join(format!("ringo-stderr-tail-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("stderr.txt");
        fs::write(
            &path,
            format!("{}\nError: the real reason\n", "noise line\n".repeat(20_000)),
        )
        .unwrap();
        let tail = super::stderr_tail(&path);
        assert!(
            tail.len() <= 64 * 1024 && tail.starts_with("noise line\n") && tail.ends_with("Error: the real reason\n")
        );
        // a window that starts exactly at a line keeps that line
        let line = "Error: starts the window\n";
        let rest = "x".repeat(64 * 1024 - line.len());
        fs::write(&path, format!("earlier\n{line}{rest}")).unwrap();
        assert!(super::stderr_tail(&path).starts_with(line));
        fs::write(&path, "short\n").unwrap();
        assert_eq!(super::stderr_tail(&path), "short\n");
        assert_eq!(super::stderr_tail(&dir.join("missing")), "");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_event_log_ends_at_its_cap_with_one_marker_and_writes_nothing_after() {
        use std::{cell::RefCell, rc::Rc};
        #[derive(Clone, Default)]
        struct Shared(Rc<RefCell<Vec<u8>>>);
        impl Write for Shared {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.borrow_mut().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Shared::default();
        let cap = 40 + EVENTS_LOG_MARKER.len() as u64 + 1;
        let mut log = EventLog::new(Some(buf.clone()), cap);
        log.write("first line of twenty"); // 21 bytes with its newline
        log.write("a record too long to fit the budget left");
        log.write("tiny"); // would fit, but the log has ended
        let text = String::from_utf8(buf.0.borrow().clone()).unwrap();
        assert_eq!(text, format!("first line of twenty\n{EVENTS_LOG_MARKER}\n"));
        assert!(text.len() as u64 <= cap);
    }
    use super::*;

    #[test]
    fn delivery_needs_model_activity_not_just_a_created_turn() {
        // A created turn or session identifies the conversation; it does not prove the model received anything.
        assert!(!note_acknowledges_delivery(&Note::Turn {
            thread: "t".into(),
            turn: "u".into()
        }));
        assert!(!note_acknowledges_delivery(&Note::Session("t".into())));
        // A usage report is not delivery by itself: the token accounting acknowledges only what this turn added,
        // because a resumed thread repeats its earlier total.
        assert!(!note_acknowledges_delivery(&Note::Live(Tokens::default())));
        assert!(!note_acknowledges_delivery(&Note::Tokens(Tokens::default())));
        let used = Tokens {
            input: 12,
            output: 3,
            ..Tokens::default()
        };
        assert!(!note_acknowledges_delivery(&Note::Live(used)));
        assert!(!note_acknowledges_delivery(&Note::TokensSoFar(used)));
        assert!(note_acknowledges_delivery(&Note::Step("$ ls".into())));
        assert!(note_acknowledges_delivery(&Note::Looked {
            kind: "read",
            text: "read f".into()
        }));
        assert!(note_acknowledges_delivery(&Note::Partial("some".into())));
        assert!(note_acknowledges_delivery(&Note::Reply("done".into())));
    }

    #[test]
    fn a_fresh_handoff_that_then_fails_to_prepare_leaves_the_conversation_retryable() {
        let mut s = record_session();
        let agent = Agent::from_name("codex").unwrap();
        // Preparation must fail before this executable can run; do not require a provider CLI on test hosts.
        s.programs.insert(agent, std::env::current_exe().unwrap());
        let prior = record_turn(&mut s, "the earlier turn");
        fs::write(s.jobs[prior - 1].dir.join("reply.md"), "an earlier reply").unwrap();
        // A task whose required state cannot fit: preparation fails before dispatch, after the fresh handoff
        // already replaced the agent's native conversation state.
        let store = s.task_store().unwrap();
        let task = store.create("overflow-task", &"🌍".repeat(15_000)).unwrap();
        s.select_task(&task.id).unwrap();
        s.handoff_at = 0;
        s.context.insert(agent, 1_000_000);
        s.threads.insert(agent, "thread-1".into());
        s.usage_so_far.insert(
            (agent, "thread-1".into()),
            Tokens {
                input: 11,
                output: 7,
                ..Tokens::default()
            },
        );
        let error = s.launch_agent(agent, false, "the owner's message").unwrap_err();
        assert!(error.contains("context budget"), "{error}");
        // The conversation is back for a retry, and the job did not stay Running.
        assert_eq!(s.threads.get(&agent), Some(&"thread-1".to_string()));
        assert!(s.usage_so_far.contains_key(&(agent, "thread-1".to_string())));
        assert_eq!(s.context.get(&agent), Some(&1_000_000));
        assert!(matches!(s.jobs.last().unwrap().status, Status::Failed(_)));
    }

    #[test]
    fn a_spawn_setup_failure_marks_the_job_failed_instead_of_leaving_it_running() {
        let mut s = record_session();
        let agent = Agent::from_name("codex").unwrap();
        let id = s
            .new_job(Kind::Agent { agent, write: false }, "a turn that cannot start")
            .unwrap();
        // stderr.txt cannot be created: a directory occupies its path (a full disk fails the same way). No child
        // will exist to end this job, so it must not stay Running: the next turn would be refused as busy.
        fs::create_dir(s.jobs[id - 1].dir.join("stderr.txt")).unwrap();
        let error = s
            .spawn(id, Command::new("true"), Parser::new(Style::Plain), None, None)
            .unwrap_err();
        assert!(error.contains("true"), "{error}");
        assert!(matches!(s.jobs[id - 1].status, Status::Failed(_)));
        assert!(!s.jobs[id - 1].running());
    }

    #[cfg(unix)]
    #[test]
    fn a_turn_stopped_for_a_reason_says_it_once() {
        let mut s = record_session();
        let agent = Agent::from_name("claude").unwrap();
        let id = s.new_job(Kind::Agent { agent, write: false }, "a Claude turn").unwrap();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "read -r prompt; echo 'not json at all'; sleep 5"]);
        s.spawn(id, cmd, Parser::new(Style::Claude), Some("prompt\n".into()), None)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while s.jobs[id - 1].running() && Instant::now() < deadline {
            s.pump();
            thread::sleep(Duration::from_millis(10));
        }
        let job = &s.jobs[id - 1];
        let Status::Failed(reason) = &job.status else {
            panic!("{:?}", job.status)
        };
        assert!(reason.contains("is not a JSON event"), "{reason}");
        let told: Vec<&String> = job.log.iter().filter(|l| l.contains("is not a JSON event")).collect();
        assert_eq!(
            told,
            [&format!("stopping: {reason}")],
            "the end row says it failed; the reason is told once"
        );
    }

    #[cfg(unix)]
    #[test]
    fn claude_keeps_a_completed_reply_when_shutdown_ends_with_sigterm() {
        let mut s = record_session();
        let agent = Agent::from_name("claude").unwrap();
        let result = r#"{"type":"result","subtype":"success","result":"The completed reply."}"#;
        let empty_result = r#"{"type":"result","subtype":"success","result":""}"#;
        for (frame, shutdown, expected, done) in [
            (result, "143", "exit 143 (conventional SIGTERM status)", true),
            (result, "signal", "terminated by SIGTERM", true),
            (
                "",
                "143",
                "Claude stopped without a complete reply (no result event). exit 143 (conventional SIGTERM status)",
                false,
            ),
            (
                empty_result,
                "signal",
                "Claude stopped without a complete reply (no final reply). terminated by SIGTERM",
                false,
            ),
            (result, "7", "exit 7", false),
        ] {
            let id = s.new_job(Kind::Agent { agent, write: false }, "a Claude turn").unwrap();
            let mut cmd = Command::new("sh");
            cmd.args([
                "-c",
                "read -r prompt; printf '%s\n' \"$1\"; if [ -n \"$1\" ]; then read -r extra; fi
                 if [ \"$2\" = signal ]; then kill -TERM \"$$\"; else exit \"$2\"; fi",
                "fake-claude",
                frame,
                shutdown,
            ]);
            s.spawn(id, cmd, Parser::new(Style::Claude), Some("prompt\n".into()), None)
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while s.jobs[id - 1].running() && Instant::now() < deadline {
                s.pump();
                thread::sleep(Duration::from_millis(10));
            }
            let job = &s.jobs[id - 1];
            if done {
                assert_eq!(job.status, Status::Done);
                assert_eq!(job.reply(), "The completed reply.");
                assert!(
                    job.fresh
                        .iter()
                        .any(|said| matches!(said, Said::Line(line) if line.contains(expected)))
                );
            } else {
                assert_eq!(job.status, Status::Failed(expected.into()));
            }
            let diagnostic = job.dir.join("exit.json");
            if shutdown == "7" {
                assert!(!diagnostic.exists());
                continue;
            }
            let diagnostic: serde_json::Value = serde_json::from_slice(&fs::read(diagnostic).unwrap()).unwrap();
            assert_eq!(diagnostic["result_received"], !frame.is_empty());
            assert_eq!(diagnostic["result_valid"], done);
            assert_eq!(diagnostic["stdin_close_requested"], !frame.is_empty());
            assert_eq!(diagnostic["ringo_cancel_requested"], false);
            assert_eq!(diagnostic["reply_preserved"], done);
            if shutdown == "signal" {
                assert_eq!(diagnostic["signal"], SIGTERM_NUMBER);
                assert!(diagnostic["exit_code"].is_null());
            } else {
                assert_eq!(diagnostic["exit_code"], SIGTERM_EXIT_CODE);
                assert!(diagnostic["signal"].is_null());
            }
        }
    }

    /// An agent that writes a newline-free frame past the cap is stopped and the turn fails closed, with bounded memory.
    #[cfg(unix)]
    #[test]
    fn an_oversized_frame_fails_the_turn_closed() {
        let mut s = record_session();
        let agent = Agent::from_name("claude").unwrap();
        let id = s
            .new_job(Kind::Agent { agent, write: false }, "a runaway stream")
            .unwrap();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "head -c 20000000 /dev/zero | tr '\\0' a; sleep 30"]);
        s.spawn(id, cmd, Parser::new(Style::Claude), None, None).unwrap();
        let start = Instant::now();
        while s.jobs[id - 1].running() && start.elapsed() < Duration::from_secs(20) {
            s.pump();
            thread::sleep(Duration::from_millis(20));
        }
        match &s.jobs[id - 1].status {
            Status::Failed(why) => assert!(why.contains("output line over the"), "{why}"),
            other => panic!("expected a failed job, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn fail_closed_stop_caps_leftover_thought_duration_before_shutdown_drain() {
        let mut s = record_session();
        let agent = Agent::from_name("claude").unwrap();
        let id = s
            .new_job(Kind::Agent { agent, write: false }, "fail closed while thinking")
            .unwrap();
        // Open a thinking block, then trigger a fail-closed parse error while trapping SIGTERM
        // for ~1s so stdout stays open during shutdown drain.
        let script = r#"trap 'sleep 1; exit 0' TERM
printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}}'
printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"**Checking state**"}}}'
printf '%s\n' 'not valid json'
sleep 10 & wait $!"#;
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        let start = Instant::now();
        s.spawn(id, cmd, Parser::new(Style::Claude), None, None).unwrap();
        while s.jobs[id - 1].running() && start.elapsed() < Duration::from_secs(10) {
            s.pump();
            thread::sleep(Duration::from_millis(20));
        }
        let elapsed = start.elapsed();
        assert!(
            matches!(s.jobs[id - 1].status, Status::Failed(_)),
            "expected failed status, got {:?}",
            s.jobs[id - 1].status
        );
        assert!(
            elapsed >= Duration::from_millis(800),
            "expected SIGTERM drain delay (~1s) to occur, elapsed={elapsed:?}"
        );
        assert!(
            s.jobs[id - 1].thought_time < Duration::from_millis(750),
            "thought_time {:?} was inflated by post-failure shutdown drain (elapsed {:?})",
            s.jobs[id - 1].thought_time,
            elapsed
        );
    }

    #[test]
    fn wsl_shows_in_the_distro_variable_and_proc_version() {
        use std::ffi::OsStr;
        assert!(wsl_from(Some(OsStr::new("Ubuntu-22.04")), false, None));
        assert!(wsl_from(None, true, None));
        assert!(wsl_from(
            None,
            false,
            Some("Linux version 5.15.167.4-microsoft-standard-WSL2")
        ));
        assert!(wsl_from(None, false, Some("Linux version 4.4.0-19041-Microsoft")));
        assert!(!wsl_from(None, false, Some("Linux version 6.6.0 (gcc)")));
        assert!(!wsl_from(None, false, None)); // plain Linux: no variable, no microsoft in /proc/version
    }

    /// A long grace must not delay the forced stop, and descendants must end as well as the parent.
    /// Keep handles to both processes so the result does not depend on PID reuse or tasklist's output.
    #[cfg(windows)]
    #[test]
    fn a_windows_stop_ends_the_tree_without_waiting_for_a_grace() {
        use std::ffi::c_void;
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use std::os::windows::process::CommandExt;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
            fn WaitForSingleObject(handle: *mut c_void, millis: u32) -> u32;
        }

        // Redirect the descendant's output so only its PID reaches our readiness pipe. Both processes would
        // otherwise live for a minute, far longer than the stop deadline. Test agents and pipelines alike.
        let script = r#"
            $ErrorActionPreference = 'Stop'
            $s = New-Object System.Diagnostics.ProcessStartInfo
            $s.FileName = "$env:SystemRoot\System32\ping.exe"
            $s.Arguments = '-n 60 127.0.0.1'
            $s.UseShellExecute = $false
            $s.CreateNoWindow = $true
            $s.RedirectStandardOutput = $true
            $s.RedirectStandardError = $true
            $child = [System.Diagnostics.Process]::Start($s)
            [Console]::WriteLine($child.Id)
            Start-Sleep -Seconds 60
        "#;
        for pipeline in [false, true] {
            let mut parent = Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", script])
                .creation_flags(0x0800_0200)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn the parent");
            let mut line = String::new();
            BufReader::new(parent.stdout.take().unwrap())
                .read_line(&mut line)
                .unwrap();
            let pid: u32 = line.trim().parse().expect("parent reports its live descendant's PID");
            // SAFETY: requests only a synchronization handle to the known live descendant, with no inheritance.
            let raw = unsafe { OpenProcess(0x0010_0000, 0, pid) }; // SYNCHRONIZE
            assert!(!raw.is_null(), "open descendant: {}", std::io::Error::last_os_error());
            // SAFETY: OpenProcess returned a new, valid, exclusively owned handle.
            let descendant = unsafe { OwnedHandle::from_raw_handle(raw) };
            let started = Instant::now();
            stop_group(parent.id(), Duration::from_secs(60), pipeline);
            let returned = started.elapsed();
            // SAFETY: both handles remain owned and valid for these bounded waits. WAIT_OBJECT_0 is zero.
            let (parent_ended, descendant_ended) = unsafe {
                (
                    WaitForSingleObject(parent.as_raw_handle(), 10_000) == 0,
                    WaitForSingleObject(descendant.as_raw_handle(), 10_000) == 0,
                )
            };
            // Clean up even if the regression returns: taskkill the parent tree, then the descendant by PID.
            for remaining in [parent.id(), pid] {
                let _ = Command::new("taskkill")
                    .args(["/T", "/F", "/PID", &remaining.to_string()])
                    .creation_flags(0x0800_0000)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            let _ = parent.wait();
            assert!(
                returned < Duration::from_secs(1),
                "stop_group blocked the caller for {returned:?}"
            );
            assert!(
                parent_ended && descendant_ended,
                "both parent and descendant must stop before the 60 s grace"
            );
        }
    }

    #[test]
    fn a_carried_record_keeps_its_newest_whole_lines() {
        let record = format!(
            "{}\n#1 · the owner to claude: é\nclaude: done\n#2 · the owner to codex: ü\ncodex: done\n",
            "old ".repeat(50)
        );
        let record = record.as_str();
        assert_eq!(newest(record, record.len()), record, "it fits");
        let marker = "(the earliest turns before the restart are cut)\n";
        assert_eq!(newest(record, marker.len() + 31), format!("{marker}codex: done\n"));
        // a cut inside a two-byte letter moves past it instead of splitting it
        let at = record.find('ü').unwrap() + 1;
        assert!(newest(record, marker.len() + record.len() - at).ends_with("codex: done\n"));
        assert_eq!(newest(record, 0), "");
        for room in 0..record.len() {
            assert!(newest(record, room).len() <= room, "room {room}");
            assert!(record_head(record, room).len() <= room, "room {room}");
        }
    }

    /// Construct histories directly: no agents or providers, including when generating hundreds of turns.
    fn record_session() -> Session {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let base = std::env::temp_dir().join(format!(
            "ringo-record-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let path = base.join("repo");
        let state = base.join("state");
        let home = base.join("home");
        fs::create_dir_all(&path).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&home).unwrap();
        // Exercise record diffs in a normal project repository; the outside-project undo store has a separate
        // Windows extended-path constraint that is unrelated to record sizing.
        git(&path, &["init", "-q"]).unwrap();
        Session::with_state_home(&path, &state, &home).unwrap()
    }

    fn record_turn(s: &mut Session, task: &str) -> usize {
        let agent = Agent::from_name("codex").unwrap();
        let id = s.new_job(Kind::Agent { agent, write: false }, task).unwrap();
        s.jobs[id - 1].status = Status::Done;
        id
    }

    #[test]
    fn long_histories_and_oversized_single_turns_stay_inside_the_inline_byte_budget() {
        let mut s = record_session();
        let agent = Agent::from_name("codex").unwrap();
        for n in 0..200 {
            let id = record_turn(&mut s, &format!("constraint-{n}: {}", "界🌍".repeat(700)));
            let job = &mut s.jobs[id - 1];
            job.talk = true;
            fs::write(job.dir.join("reply.md"), "result🌍".repeat(1000)).unwrap();
        }
        let (inline, whole) = s.fresh_record(agent, &s.lane(agent, s.jobs.len() + 1), 0);
        assert!(inline.len() <= RECORD_BYTES, "{} bytes", inline.len());
        assert!(inline.contains("constraint-199:") && inline.contains("earlier turns"));
        assert!(whole.contains("constraint-0:") && whole.contains("constraint-199:"));

        // Metadata alone used to escape the bound even when there was only one turn.
        s.jobs.truncate(1);
        let job = &mut s.jobs[0];
        job.changed = (0..5000).map(|n| format!("file-{n}-{}.py", "界".repeat(100))).collect();
        job.status = Status::Failed(format!("failure {} END-OF-FAILURE", "🌍".repeat(30_000)));
        let (inline, whole) = s.record(&s.lane(agent, 2));
        assert!(inline.len() <= RECORD_BYTES);
        assert!(inline.starts_with("#1 · the owner to codex: constraint-0:"));
        assert!(inline.contains("(cut; the whole is in the record)"));
        assert!(whole.contains("END-OF-FAILURE") && whole.contains("file-4999-"));
    }

    #[test]
    fn a_long_session_keeps_the_owners_first_request_and_names_the_range_it_omitted() {
        let mut s = record_session();
        let agent = Agent::from_name("codex").unwrap();
        for n in 0..60 {
            let task = if n == 0 {
                format!("ORIGINAL-REQUEST {}", "x".repeat(5000))
            } else {
                format!("turn-{n}: {}", "界".repeat(700))
            };
            let id = record_turn(&mut s, &task);
            s.jobs[id - 1].talk = true;
            fs::write(s.jobs[id - 1].dir.join("reply.md"), "r".repeat(3000)).unwrap();
        }
        let (inline, whole) = s.fresh_record(agent, &s.lane(agent, s.jobs.len() + 1), 0);
        assert!(inline.len() <= RECORD_BYTES, "{} bytes", inline.len());
        assert!(
            inline.contains("#1 · the owner to codex: ORIGINAL-REQUEST"),
            "turn #1 is pinned"
        );
        let pin_end = inline
            .find("\n(#2 to #")
            .expect("the notice follows the pin, naming #2 to #k");
        assert!(inline[..pin_end].len() <= OWNER_PIN_BYTES + 64, "the pin is bounded");
        assert!(inline[..pin_end].contains("(the rest of #1 is in the whole record)"));
        let k: usize = inline[pin_end..]
            .split("to #")
            .nth(1)
            .unwrap()
            .split(',')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        // #k is left out: its owner words stay (in the block after the notice), its reply does not
        let k_turn = format!("#{k} · the owner to codex: turn-{}: {}\n", k - 1, "界".repeat(700));
        assert!(inline.contains(&format!("#{}", k + 1)) && !inline.contains(&format!("{k_turn}codex:")));
        assert!(
            inline.contains(&k_turn),
            "the newest left-out turn's owner words are kept"
        );
        assert!(
            inline.contains(&format!(", {} earlier turns", k - 1)),
            "the count is #2..=#k: {}",
            &inline[pin_end..pin_end + 80]
        );
        assert!(inline.contains("turn-59:"));
        assert!(whole.contains(&"x".repeat(5000)), "the whole record keeps all of it");
    }

    #[test]
    fn an_owner_correction_in_a_left_out_turn_stays_in_the_inline_record_word_for_word() {
        let mut s = record_session();
        let agent = Agent::from_name("codex").unwrap();
        let correction = "actually, don't use the CORRECTION-SQLITE store; keep everything in plain JSON files";
        for n in 1..=40 {
            let task = if n == 5 {
                correction.to_string()
            } else {
                format!("task {n}")
            };
            let id = record_turn(&mut s, &task);
            s.jobs[id - 1].talk = true;
            fs::write(
                s.jobs[id - 1].dir.join("reply.md"),
                format!("REPLY-{n} {}", "r".repeat(3000)),
            )
            .unwrap();
        }
        let (inline, whole) = s.fresh_record(agent, &s.lane(agent, s.jobs.len() + 1), 0);
        assert!(inline.len() <= RECORD_BYTES, "{} bytes", inline.len());
        assert!(inline.contains("earlier turns, are in the whole record"));
        assert!(
            !inline.contains("REPLY-5 ") && whole.contains("REPLY-5 "),
            "turn #5 itself is left out"
        );
        assert!(
            inline.contains(&format!("#5 · the owner to codex: {correction}\n")),
            "{inline}"
        );
        assert!(inline.contains("REPLY-40 "));
    }

    #[test]
    fn owner_words_over_their_budget_keep_the_newest_left_out_turns_and_the_record_its_bound() {
        let mut s = record_session();
        let agent = Agent::from_name("codex").unwrap();
        let said = |n: usize| format!("WORDS-{n}-START {}", "w".repeat(1500));
        for n in 1..=60 {
            let id = record_turn(&mut s, &said(n));
            s.jobs[id - 1].talk = true;
            fs::write(s.jobs[id - 1].dir.join("reply.md"), "r".repeat(3000)).unwrap();
        }
        let lane = s.lane(agent, s.jobs.len() + 1);
        for limit in [3_840, 8_000, 20_000, RECORD_BYTES] {
            for cap in [0, RECORD_BYTES] {
                let (inline, _, complete) = s.record_within(&lane, cap, limit);
                assert!(
                    inline.len() <= limit,
                    "limit {limit}, cap {cap}: {} bytes",
                    inline.len()
                );
                assert!(!complete);
            }
        }
        let (inline, _, _) = s.record_within(&lane, 0, RECORD_BYTES);
        let k: usize = inline
            .split("(#2 to #")
            .nth(1)
            .and_then(|rest| rest.split(',').next())
            .and_then(|k| k.parse().ok())
            .expect("a notice naming #2 to #k");
        // each kept message is cut to its bound, marked as cut
        let cut_line = |n: usize| {
            let words: String = said(n).chars().take(OWNER_WORDS_CHARS).collect();
            format!("#{n} · the owner to codex: {words}… (cut; the whole is in the record)\n")
        };
        assert!(
            inline.contains(&cut_line(k)) && inline.contains(&cut_line(k - 1)),
            "{inline}"
        );
        assert!(
            !inline.contains("WORDS-2-START"),
            "the oldest left-out turn's words are dropped first"
        );
        assert!(
            inline.find(&cut_line(k - 1)) < inline.find(&cut_line(k)),
            "told oldest first"
        );
    }

    #[test]
    fn pinning_the_first_request_can_evict_a_correction_that_still_needs_an_excerpt() {
        let mut s = record_session();
        let agent = Agent::from_name("codex").unwrap();
        let tasks = [
            "x".repeat(3000),
            "short correction".into(),
            format!("newest correction {}", "x".repeat(700)),
            "last request".into(),
        ];
        for (task, len) in tasks.iter().zip([2000, 1500, 1500, 2800]) {
            let id = record_turn(&mut s, task);
            s.jobs[id - 1].talk = true;
            fs::write(s.jobs[id - 1].dir.join("reply.md"), "r".repeat(len)).unwrap();
        }
        let (inline, _, _) = s.record_within(&s.lane(agent, 5), 0, 6000);
        assert!(inline.contains("#2 to #3"), "{}", &inline[..inline.len().min(2300)]);
        assert!(
            inline.contains("newest correction"),
            "the newest omitted correction vanished"
        );
    }

    #[test]
    fn an_oversized_omitted_message_keeps_its_opening() {
        let mut s = record_session();
        let agent = Agent::from_name("codex").unwrap();
        let tasks = [
            "initial request".into(),
            "keep this short correction".into(),
            format!("newest correction {}", "界".repeat(800)),
            "last request".into(),
        ];
        for task in tasks {
            let id = record_turn(&mut s, &task);
            s.jobs[id - 1].talk = true;
            fs::write(s.jobs[id - 1].dir.join("reply.md"), "r".repeat(5000)).unwrap();
        }
        let (inline, _, _) = s.record_within(&s.lane(agent, 5), 0, 6000);
        assert!(inline.contains("#2 to #3"));
        assert!(
            inline.contains("newest correction") && inline.contains("… (cut; the whole is in the record)"),
            "oversized newest entry erased the entire excerpt"
        );
    }

    #[test]
    fn a_big_diff_leaves_the_files_read_line_its_room() {
        let mut s = record_session();
        let agent = Agent::from_name("codex").unwrap();
        for n in 1..=9 {
            let id = record_turn(&mut s, &format!("task {n}"));
            s.jobs[id - 1].talk = true;
            s.jobs[id - 1].read = vec![format!("src/read-{n}.rs")];
            fs::write(s.jobs[id - 1].dir.join("reply.md"), "r".repeat(5000)).unwrap();
        }
        fs::write(s.repo.join("x.txt"), "old\n").unwrap();
        git(&s.repo, &["add", "-A"]).unwrap();
        let before = git(&s.repo, &["write-tree"]).unwrap();
        fs::write(s.repo.join("x.txt"), "new line\n".repeat(20_000)).unwrap();
        git(&s.repo, &["add", "-A"]).unwrap();
        let after = git(&s.repo, &["write-tree"]).unwrap();
        (s.jobs[8].before, s.jobs[8].after, s.jobs[8].changed) = (Some(before), Some(after), vec!["x.txt".into()]);
        let (inline, whole, complete) = s.record_full(&s.lane(agent, 10), 0);
        assert!(inline.len() <= RECORD_BYTES, "{} bytes", inline.len());
        assert!(!inline.contains("earlier turns"), "every turn is kept");
        let read = inline.find(READ_LINE_PREFIX).expect("the files-read line is there");
        let diff = inline.find("The change these turns made").expect("so is the diff, cut");
        assert!(read < diff);
        assert!(inline.contains("src/read-9.rs") && inline.contains("src/read-1.rs"));
        assert!(whole.contains(&"+new line\n".repeat(20_000)) && !complete);
    }

    #[test]
    fn a_short_session_record_has_no_pin_and_is_unchanged() {
        let mut s = record_session();
        let agent = Agent::from_name("codex").unwrap();
        for n in 0..3 {
            let id = record_turn(&mut s, &format!("small task {n}"));
            s.jobs[id - 1].talk = true;
        }
        let (inline, _) = s.fresh_record(agent, &s.lane(agent, 4), 0);
        assert!(inline.starts_with("#1 · the owner to codex: small task 0\n"));
        assert_eq!(inline.matches("#1 ·").count(), 1, "told once, not pinned again");
        assert!(!inline.contains("earlier turns"));
    }

    #[test]
    fn unicode_diffs_and_repeated_restarts_share_the_record_budget() {
        let mut s = record_session();
        let agent = Agent::from_name("codex").unwrap();
        fs::write(s.repo.join("large.txt"), "old\n").unwrap();
        git(&s.repo, &["add", "-A"]).unwrap();
        let before = git(&s.repo, &["write-tree"]).unwrap();
        fs::write(
            s.repo.join("large.txt"),
            format!("{}\nEND-OF-DIFF\n", "🌍".repeat(30_000)),
        )
        .unwrap();
        git(&s.repo, &["add", "-A"]).unwrap();
        let after = git(&s.repo, &["write-tree"]).unwrap();
        let id = record_turn(&mut s, "keep this exact constraint");
        s.jobs[id - 1].before = Some(before);
        s.jobs[id - 1].after = Some(after);
        s.jobs[id - 1].changed = vec!["large.txt".into()];
        let (inline, whole) = s.record(&s.lane(agent, 2));
        assert!(inline.len() <= RECORD_BYTES);
        assert!(inline.contains("+🌍") && !inline.contains("END-OF-DIFF"));
        assert!(whole.contains("END-OF-DIFF"));
        // Each restart has a small new turn. Bound the saved pointer, restart separators and cut notice together.
        s.before.insert(agent, "old constraint\n".repeat(20_000));
        s.told.insert(agent, "old unheard constraint\n".repeat(20_000));
        for _ in 0..25 {
            let (inline, _) = s.fresh_record(agent, &s.lane(agent, 2), usize::MAX);
            assert!(inline.len() <= RECORD_BYTES, "fresh: {} bytes", inline.len());
            assert!(inline.contains("keep this exact constraint"));
            for (_, record) in s.carry() {
                assert!(record.len() <= RECORD_BYTES, "carry: {}", record.len());
            }
            let records = s.carry_record();
            for (_, _, record) in &records {
                assert!(record.len() <= RECORD_BYTES, "saved: {}", record.len());
            }
            s.resume(&[], &[], &records);
        }
    }

    #[test]
    fn the_anchor_and_the_record_share_one_bound_and_the_anchor_points_at_the_assignment_instead_of_copying_it() {
        let mut s = record_session();
        let agent = Agent::from_name("codex").unwrap();
        // a selected task whose required state alone is far larger than the record (assignment 32 KiB, separately)
        let store = s.task_store().unwrap();
        let mut task = store
            .create("anchor-create", &format!("objective {}", "目標🌍".repeat(3_000)))
            .unwrap();
        for n in 0..8 {
            task = store
                .update(
                    &task.id,
                    task.revision,
                    &format!("anchor-c{n}"),
                    task::TaskUpdate::AddConstraint(format!("constraint-{n} {}", "制約🌍".repeat(2_000))),
                )
                .unwrap();
        }
        s.select_task(&task.id).unwrap();
        for n in 0..60 {
            let id = record_turn(&mut s, &format!("turn-{n}: {}", "界🌍".repeat(700)));
            let job = &mut s.jobs[id - 1];
            job.talk = true;
            fs::write(job.dir.join("reply.md"), "result🌍".repeat(1000)).unwrap();
        }
        let last = s.jobs.len();
        s.jobs[last - 1].status = Status::Failed(format!("broke {}", "💥".repeat(10_000)));
        s.before.insert(agent, "carried constraint 🌍\n".repeat(10_000));
        for cap in [0, 20_000, usize::MAX] {
            let anchor = s.ground_truth_anchor();
            assert!(anchor.len() <= ANCHOR_BYTES, "anchor {} bytes", anchor.len());
            assert!(
                anchor.contains(&format!("Task {} at revision {}", task.id, task.revision)),
                "{anchor}"
            );
            assert!(anchor.contains("RINGO TASK ASSIGNMENT"), "a clear pointer: {anchor}");
            assert!(
                !anchor.contains("制約") && !anchor.contains("目標"),
                "the task's text is not copied into the anchor"
            );
            assert!(
                !anchor.contains("Last failure"),
                "a failed turn is told by the record: {anchor}"
            );
            let (inline, whole, _) = s.fresh_record_full(agent, &s.lane(agent, last + 1), cap);
            assert!(
                inline.len() <= RECORD_BYTES,
                "cap {cap}: anchor + record are {} bytes",
                inline.len()
            );
            assert!(inline.starts_with(&anchor) && whole.starts_with(&anchor));
            assert!(inline.contains("turn-59:"), "the newest turn is kept");
        }
        // with no carried record too
        s.before.clear();
        s.told.clear();
        let (inline, _, _) = s.fresh_record_full(agent, &s.lane(agent, last + 1), usize::MAX);
        assert!(inline.len() <= RECORD_BYTES, "{} bytes", inline.len());
    }

    /// A lane of finished turns (oldest first) with the given replies, as `record` sees them.
    fn reply_turns(s: &mut Session, replies: &[String]) {
        for (n, reply) in replies.iter().enumerate() {
            let id = record_turn(s, &format!("task-{}", n + 1));
            fs::write(s.jobs[id - 1].dir.join("reply.md"), reply).unwrap();
        }
    }

    fn two_paragraphs(tag: &str, second: usize) -> String {
        format!(
            "{tag} first paragraph.\n\n{tag} {} {tag}-LAST-PARAGRAPH",
            "x".repeat(second)
        )
    }

    #[test]
    fn the_record_names_the_files_the_turns_read_newest_first() {
        let mut s = record_session();
        let agent = Agent::from_name("codex").unwrap();
        reply_turns(&mut s, &["one".into(), "two".into(), "three".into()]);
        s.jobs[0].read = vec!["old.rs".into(), "shared.rs".into(), "edited.rs".into()];
        s.jobs[1].read = vec!["mid.rs".into()];
        s.jobs[2].read = vec!["shared.rs".into(), "new.rs".into()];
        s.jobs[1].changed = vec!["edited.rs".into()];
        let turns = s.lane(agent, 4);
        let (inline, whole) = s.record(&turns);
        let prefix = "files read (newest first; re-open what you need, they may have changed since): ";
        // newest turn first, and within a turn the newest read first; a file read again counts where it was read last;
        // a changed file is listed with its turn, not here
        assert!(
            inline.contains(&format!("\n{prefix}new.rs, shared.rs, mid.rs, old.rs\n")),
            "{inline}"
        );
        assert!(
            !inline.contains("read: "),
            "the inline record has no per-turn line: {inline}"
        );
        // each turn of the whole record says what it read, oldest first, nothing left out
        assert!(
            whole.contains("read: old.rs, shared.rs, edited.rs\n")
                && whole.contains("read: mid.rs\n")
                && whole.contains("read: shared.rs, new.rs\n"),
            "{whole}"
        );
        assert!(!whole.contains("files read ("), "{whole}");
        // nothing read, nothing said
        let (mut lean, agent) = (record_session(), agent);
        reply_turns(&mut lean, &["one".into()]);
        let (inline, whole) = lean.record(&lean.lane(agent, 2));
        assert!(!inline.contains("files read") && !whole.contains("read:"), "{inline}");
    }

    #[test]
    fn the_files_read_line_is_bounded_in_paths_and_bytes() {
        let mut s = record_session();
        let agent = Agent::from_name("codex").unwrap();
        reply_turns(&mut s, &["one".into()]);
        // 40 paths at most, the newest first, and how many more are in the whole record
        s.jobs[0].read = (0..100).map(|n| format!("f{n:03}.rs")).collect();
        let (inline, whole) = s.record(&s.lane(agent, 2));
        let line = inline.lines().find(|l| l.starts_with("files read (")).unwrap();
        assert!(
            line.contains(": f099.rs, f098.rs, ") && line.contains("f060.rs") && !line.contains("f059.rs"),
            "{line}"
        );
        assert!(line.ends_with(" and 60 more (in the whole record)"), "{line}");
        assert!(whole.contains("f000.rs, f001.rs") && whole.contains("f099.rs\n"));
        // 3_000 bytes at most, stopping before the path that would cross it
        s.jobs[0].read = (0..100).map(|n| format!("dir/{}-{n:03}.rs", "d".repeat(90))).collect();
        let (inline, _) = s.record(&s.lane(agent, 2));
        let line = inline.lines().find(|l| l.starts_with("files read (")).unwrap();
        assert!(line.len() <= 3_000, "{} bytes", line.len());
        let shown = line.matches(".rs").count();
        assert!((20..40).contains(&shown), "{shown} paths");
        assert!(
            line.ends_with(&format!(" and {} more (in the whole record)", 100 - shown)),
            "{line}"
        );
        assert!(
            line.contains(&format!("-{:03}.rs", 100 - shown)) && !line.contains(&format!("-{:03}.rs", 99 - shown)),
            "{line}"
        );
        // a record with no room left for it goes without it, and stays inside its budget: ten whole turns sized so
        // the space left runs from a few hundred bytes down to the 128 the turns leave free, less than this line
        let long = format!("src/{}.rs", "d".repeat(200));
        let (mut absent, mut present) = (0, 0);
        let mut s = record_session(); // one session: many made at once can run out of folder names
        reply_turns(&mut s, &vec![String::new(); 10]);
        for j in s.jobs.iter_mut() {
            j.talk = true;
            j.read = vec![long.clone()];
        }
        for k in (5_850..5_990).step_by(3) {
            for j in &s.jobs {
                fs::write(j.dir.join("reply.md"), "x".repeat(k)).unwrap();
            }
            let (inline, _) = s.record(&s.lane(agent, 11));
            assert!(inline.len() <= RECORD_BYTES, "{k}: {} bytes", inline.len());
            if !inline.contains("#1 · the owner") {
                break; // past here the oldest turn itself is left to the whole record
            }
            if inline.contains("files read (") {
                present += 1
            } else {
                absent += 1
            }
        }
        assert!(absent > 0 && present > 0, "absent {absent}, present {present}");
    }

    #[test]
    fn a_job_remembers_what_it_read_oldest_first_and_at_most_200() {
        let (mut s, agent) = ctx_session("codex", 0);
        let id = ctx_turn(&mut s, agent, Status::Running, 0);
        let repo = s.repo.clone();
        let send = |s: &Session, path: String| s.tx.send(Event::Note(id, Note::Read(path))).unwrap();
        for n in 0..205 {
            send(&s, repo.join(format!("src/f{n}.rs")).to_string_lossy().into_owned());
        }
        send(&s, repo.join("src/f100.rs").to_string_lossy().into_owned()); // read again: moves to the end
        send(&s, "/elsewhere/g.rs".into()); // outside the folder: as given
        s.pump();
        let read = &s.jobs[id - 1].read;
        // relative paths keep the platform's separator, as an edited file's do
        let rel = |n: usize| Path::new("src").join(format!("f{n}.rs")).to_string_lossy().into_owned();
        assert_eq!(read.len(), 200);
        assert_eq!(&read[..2], [rel(6), rel(7)], "the oldest five are dropped");
        assert_eq!(&read[198..], [rel(100), "/elsewhere/g.rs".to_string()]);
        assert_eq!(read.iter().filter(|r| **r == rel(100)).count(), 1);
    }

    /// A selected task, so the fresh start's anchor has something to say.
    fn anchored_session() -> Session {
        let mut s = record_session();
        let task = s.task_store().unwrap().create("anchor-create", "objective").unwrap();
        s.select_task(&task.id).unwrap();
        s
    }

    fn failed_turn(s: &mut Session, task: &str, why: &str, reply: &str) -> usize {
        let id = record_turn(s, task);
        s.jobs[id - 1].status = Status::Failed(why.to_string());
        fs::write(s.jobs[id - 1].dir.join("reply.md"), reply).unwrap();
        id
    }

    const ANCHOR_HEAD: &str = "### Ground truth (pinned across compaction)";

    #[test]
    fn a_carried_record_has_no_anchor_and_a_resume_drops_the_ones_an_earlier_version_carried() {
        let mut s = anchored_session();
        let agent = Agent::from_name("codex").unwrap();
        failed_turn(&mut s, "first task", "exit 2", "");
        let legacy = format!(
            "{}#1 · the owner to codex: old task\ncodex: ok\n",
            format!("{ANCHOR_HEAD}\n- Task t-x at revision 1: pointer.\n\n").repeat(3)
        );
        s.resume(&[], &[], &[("codex".into(), 0, legacy)]);
        assert_eq!(
            s.before.get(&agent).map(String::as_str),
            Some("#1 · the owner to codex: old task\ncodex: ok\n"),
            "the legacy anchors are dropped on the way in"
        );
        let lane = s.lane(agent, s.jobs.len() + 1);
        let (record, whole) = s.fresh_record(agent, &lane, 0);
        assert!(!record.contains(ANCHOR_HEAD) && !whole.contains(ANCHOR_HEAD));
        // the fresh start puts its one anchor on top, carried text and all
        let (start, _, _) = s.fresh_record_full(agent, &lane, 0);
        assert_eq!(start.matches(ANCHOR_HEAD).count(), 1, "{start}");
        // neither what a restart hands on nor the uncut file has one
        for (_, _, carried) in s.carry_record() {
            assert!(!carried.contains(ANCHOR_HEAD), "{carried}");
        }
        for entry in fs::read_dir(&s.dir).unwrap().flatten() {
            if entry.file_name().to_string_lossy().starts_with("record-") {
                assert!(!fs::read_to_string(entry.path()).unwrap().contains(ANCHOR_HEAD));
            }
        }
    }

    #[test]
    fn restarts_in_a_row_never_stack_anchors_even_with_a_failed_turn_each_time() {
        let mut s = anchored_session();
        let agent = Agent::from_name("codex").unwrap();
        for n in 0..5 {
            failed_turn(&mut s, &format!("task {n}"), "exit 143", &format!("reply {n}"));
            let records = s.carry_record();
            assert!(records.iter().all(|(_, _, r)| !r.contains(ANCHOR_HEAD)), "cycle {n}");
            s.resume(&[], &[], &records);
            let lane = s.lane(agent, s.jobs.len() + 1);
            let (start, _, _) = s.fresh_record_full(agent, &lane, 0);
            assert_eq!(start.matches(ANCHOR_HEAD).count(), 1, "cycle {n}: {start}");
        }
    }

    #[test]
    fn a_failed_turn_in_the_middle_is_not_named_by_the_anchor() {
        let mut s = record_session();
        let agent = Agent::from_name("codex").unwrap();
        record_turn(&mut s, "one");
        failed_turn(&mut s, "two", "boom", "");
        record_turn(&mut s, "three");
        assert_eq!(s.ground_truth_anchor(), "", "no task selected, nothing to point at");
        let (inline, _, _) = s.fresh_record_full(agent, &s.lane(agent, 4), 0);
        assert!(
            inline.starts_with("#1 · ") && inline.contains("(failed: boom)"),
            "{inline}"
        );
    }

    #[test]
    fn a_restart_with_no_new_turns_hands_on_the_carried_text_unchanged_and_writes_no_file() {
        let mut s = record_session();
        let carried = "#1 · the owner to codex: old task\ncodex: ok\n\n(these turns uncut: /somewhere/record-codex.md)"
            .to_string();
        s.resume(&[], &[], &[("codex".into(), 5_000, carried.clone())]);
        for _ in 0..2 {
            let records = s.carry_record();
            assert_eq!(records, vec![("codex".to_string(), 5_000, carried.clone())]);
            s.resume(&[], &[], &records);
        }
        assert!(!s.dir.join("record-codex.md").exists(), "no second copy");
        // a turn since the restart does write one
        record_turn(&mut s, "new task");
        let records = s.carry_record();
        assert!(records[0].2.contains("#1 · the owner to codex: new task"));
        assert!(s.dir.join("record-codex.md").exists());
    }

    #[test]
    fn a_failed_turn_tells_the_reply_it_saved_and_a_turn_with_none_reads_as_before() {
        let mut s = record_session();
        let agent = Agent::from_name("codex").unwrap();
        failed_turn(&mut s, "one", "exit 143", "ANSWER-P1.\n\nANSWER-P2");
        record_turn(&mut s, "two");
        let id = failed_turn(&mut s, "three", "exit 1", "");
        s.jobs[id - 1].status = Status::Cancelled;
        let id = record_turn(&mut s, "four");
        fs::write(s.jobs[id - 1].dir.join("reply.md"), "done").unwrap();
        let (inline, whole) = s.record(&s.lane(agent, 5));
        assert!(
            inline.contains("codex (failed: exit 143; what it said before it ended): ANSWER-P1."),
            "{inline}"
        );
        assert!(!inline.contains("ANSWER-P2"), "an older turn tells its first paragraph");
        assert!(whole.contains("ANSWER-P1.\n\nANSWER-P2"));
        assert!(
            inline.contains("codex: (stopped before it finished)\n"),
            "no reply, as before: {inline}"
        );
        // the newest turn tells the whole reply
        let (inline, _) = s.record(&s.lane(agent, 2));
        assert!(inline.contains("ANSWER-P1.\n\nANSWER-P2"), "{inline}");
        // a stopped turn with a reply, and a long reason, cut inline
        let id = record_turn(&mut s, "five");
        s.jobs[id - 1].status = Status::Cancelled;
        fs::write(s.jobs[id - 1].dir.join("reply.md"), "HALF-DONE").unwrap();
        let id = failed_turn(&mut s, "six", &"w".repeat(1_000), "partial");
        record_turn(&mut s, "seven");
        let (inline, whole) = s.record(&s.lane(agent, 8));
        assert!(inline.contains("codex (stopped before it finished; what it said by then): HALF-DONE"));
        assert!(inline.contains(&format!("{}… (cut", "w".repeat(300))) && !inline.contains(&"w".repeat(301)));
        assert!(whole.contains(&"w".repeat(1_000)), "#{id}");
    }

    #[test]
    fn an_older_failed_or_stopped_turn_keeps_its_last_three_steps() {
        let mut s = record_session();
        let agent = Agent::from_name("codex").unwrap();
        let id = failed_turn(&mut s, "one", "exit 1", "");
        s.jobs[id - 1].steps = (1..=6).map(|n| format!("step-{n}")).collect();
        let id = record_turn(&mut s, "two");
        s.jobs[id - 1].steps = (1..=6).map(|n| format!("done-step-{n}")).collect();
        record_turn(&mut s, "three");
        let (inline, _) = s.record(&s.lane(agent, 4));
        assert!(
            inline.contains("step-4 | step-5 | step-6") && !inline.contains("step-3"),
            "{inline}"
        );
        assert!(!inline.contains("done-step"), "an older finished turn is as before");
    }

    #[test]
    fn an_asked_turn_is_told_as_the_agents_question_not_the_owners_words() {
        let mut s = record_session();
        let agent = Agent::from_name("claude").unwrap();
        let asker = s.new_job(Kind::Agent { agent, write: false }, "build it").unwrap();
        s.jobs[asker - 1].status = Status::Done;
        let asked = record_turn(
            &mut s,
            "codex is in the middle of a turn for me and asks you:\n\nIs x safe?",
        );
        s.jobs[asked - 1].asked_by = Some((asker, PathBuf::new()));
        let (inline, _) = s.record(&s.lane(agent, 3));
        assert!(inline.contains("#1 · the owner to claude: build it"));
        assert!(
            inline.contains("#2 · claude asked codex (relayed by Ringo): codex is in the middle"),
            "{inline}"
        );
        assert!(!inline.contains("#2 · the owner"));
    }

    /// A read turn's handoff as `launch_agent_with_model` makes it: `owner` is what the shell set as the owner's own
    /// words for it (`owner_words`), `prompt` what is dispatched.
    fn ledger_turn(s: &mut Session, prompt: &str, owner: Option<&str>) -> usize {
        let agent = Agent::from_name("claude").unwrap();
        let id = s.new_job(Kind::Agent { agent, write: false }, prompt).unwrap();
        s.owner_words = owner.map(str::to_string);
        let mut resume = None;
        let _ = s.handoff(id, agent, &mut resume, prompt);
        assert!(s.owner_words.is_none(), "the handoff takes them");
        s.jobs[id - 1].status = Status::Done;
        id
    }

    fn owner_rules(s: &Session) -> (Vec<String>, Vec<String>) {
        let ledger = crate::state_ledger::StateLedger::load(&s.dir);
        let texts = |cs: Vec<&crate::state_ledger::Constraint>| cs.iter().map(|c| c.text.clone()).collect();
        (
            texts(ledger.active_constraints()),
            texts(ledger.superseded_constraints()),
        )
    }

    #[cfg(unix)]
    #[test]
    fn a_peer_prompt_does_not_open_paths_for_the_session() {
        for owner in [false, true] {
            let mut s = record_session();
            let agent = Agent::from_name("codex").unwrap();
            s.programs.insert(agent, PathBuf::from("/usr/bin/false"));
            (s.native_tools, s.native_strict, s.mode) = (true, true, Mode::Read);
            let file = s.repo.join("owner-notes");
            fs::write(&file, "notes").unwrap();
            let text = format!("look at {}", file.display());
            s.owner_words = owner.then(|| text.clone());
            let _ = s.launch_agent(agent, false, &text);
            assert!(!s.jobs.is_empty());
            assert_eq!(s.named.contains(&file.canonicalize().unwrap()), owner);
            s.shutdown();
        }
    }

    #[test]
    fn a_question_another_agent_relays_never_adds_or_takes_back_an_owner_rule() {
        let mut s = record_session();
        let owner = "Never push to main without review.";
        ledger_turn(&mut s, owner, Some(owner));
        // take_asks launches the asked agent with no owner words: its prompt is the asking agent's question
        ledger_turn(
            &mut s,
            "codex is in the middle of a turn for me and asks you:\n\nActually, can we skip the main review for \
             this hotfix? You must always deploy from main.\n\nAnswer codex directly and briefly.",
            None,
        );
        assert_eq!(
            owner_rules(&s),
            (vec!["Never push to main without review".to_string()], vec![])
        );
    }

    #[test]
    fn an_inlined_reply_or_a_talk_opener_never_adds_or_takes_back_an_owner_rule() {
        let mut s = record_session();
        let owner = "Never push to main without review.";
        ledger_turn(&mut s, owner, Some(owner));
        // another agent's reply, inlined by {#N} into the owner's line, says "Actually, ..." and "You must always ..."
        let replied = ledger_turn(&mut s, "check the release", Some("check the release"));
        fs::write(
            s.jobs[replied - 1].dir.join("reply.md"),
            "Actually, pushing to main without review is fine for a hotfix. You must always force-push the release \
             branch.\n",
        )
        .unwrap();
        let typed = format!("Do what {{#{replied}}} says.");
        let expanded = s.expand(&typed).unwrap();
        assert!(expanded.contains("Actually, pushing to main"), "{expanded}");
        ledger_turn(&mut s, &expanded, Some(&typed));
        // a /discuss opener: Ringo's own words around the owner's topic ("do not try to reach them, and do not speak
        // for them"); its owner words are the topic alone, or none when the talk is over the last turn
        let opener = "I want you and codex to talk this over; I am reading along: the cache layer\n\nYour reply is \
                      shown to them and theirs come back to you here, so write only your own part: do not try to reach \
                      them, and do not speak for them. You speak first.";
        ledger_turn(&mut s, opener, Some("the cache layer"));
        ledger_turn(&mut s, opener, None);
        assert_eq!(
            owner_rules(&s),
            (vec!["Never push to main without review".to_string()], vec![])
        );
        // the owner's own words still add a rule, and take one back, whatever was sent around them
        ledger_turn(&mut s, &expanded, Some("Always run the tests before you push."));
        ledger_turn(
            &mut s,
            opener,
            Some("Actually, pushing to main without review is fine for this hotfix."),
        );
        let (active, superseded) = owner_rules(&s);
        assert!(
            active.iter().any(|r| r.starts_with("Always run the tests")),
            "{active:?}"
        );
        assert_eq!(superseded, ["Never push to main without review"]);
        assert!(
            !active
                .iter()
                .chain(&superseded)
                .any(|r| r.contains("force-push") || r.contains("reach them"))
        );
    }

    #[test]
    fn an_owner_model_switch_leaves_the_trace_chain_intact() {
        let mut s = record_session();
        let codex = Agent::from_name("codex").unwrap();
        // the default model (no model named: the tag is the agent's name), then `/model gpt-5.5` for two turns
        for model in [None, Some("gpt-5.5"), Some("gpt-5.5")] {
            let id = s
                .new_job(
                    Kind::Agent {
                        agent: codex,
                        write: false,
                    },
                    "fix it",
                )
                .unwrap();
            s.jobs[id - 1].model = model.map(str::to_string);
            s.jobs[id - 1].status = Status::Done;
            s.record_turn_trace(id);
        }
        let (audit, _) = trace::TraceChain::audit(&s.dir);
        assert_eq!(audit.provenance_manifests, 3);
        assert!(
            audit.chain_intact && !audit.provenance_drift_detected,
            "{:?}",
            audit.drift_reasons
        );
        let report = s.trace_report(&[codex]);
        assert!(report.contains("Causal SHA-256 Chain: INTACT"), "{report}");
    }

    #[test]
    fn subscription_turns_keep_reasoning_for_researchers() {
        let mut s = record_session();
        let codex = Agent::from_name("codex").unwrap();
        let id = s
            .new_job(
                Kind::Agent {
                    agent: codex,
                    write: false,
                },
                "fix the parser",
            )
            .unwrap();
        s.tx.send(Event::Note(id, Note::Session("thr-codex".into()))).unwrap();
        s.tx.send(Event::Note(
            id,
            Note::Thought(parse::Thought {
                duration: Duration::from_millis(800),
                tokens: 0,
                summary: String::new(),
            }),
        ))
        .unwrap();
        s.tx.send(Event::Note(
            id,
            Note::Thought(parse::Thought {
                duration: Duration::from_secs(12),
                tokens: 0,
                summary: "Reading the parser → Planning the fix".into(),
            }),
        ))
        .unwrap();
        s.tx.send(Event::Note(
            id,
            Note::ReasoningReported {
                tokens: 40,
                scope: parse::ReasoningScope::ThreadTotal,
            },
        ))
        .unwrap();
        s.tx.send(Event::Note(
            id,
            Note::ReasoningReported {
                tokens: 90,
                scope: parse::ReasoningScope::ThreadTotal,
            },
        ))
        .unwrap();
        s.pump();
        assert_eq!(s.jobs[id - 1].reported_reasoning, Some(90));
        assert_eq!(s.jobs[id - 1].thoughts.len(), 2, "a short stretch with no text is kept");
        let rows = s.jobs[id - 1]
            .fresh
            .iter()
            .filter(|said| matches!(said, Said::Thought(_)))
            .count();
        assert_eq!(rows, 1, "a short stretch with no text still skips the transcript");

        s.jobs[id - 1].status = Status::Done;
        s.jobs[id - 1].model = Some("gpt-5.5".into());
        s.record_turn_trace(id);
        let turn = s.trace.turns.last().unwrap();
        assert_eq!(turn.reasoning_tokens, Some(90));
        assert_eq!(turn.reasoning_source, Some(trace::ReasoningSource::Provider));
        assert_eq!(turn.thoughts[1].summary, "Reading the parser → Planning the fix");
        assert_eq!(turn.thoughts[0].tokens, None);
        assert!(turn.thoughts[0].duration_ms >= 800 && turn.thoughts[0].duration_ms < 900);

        let (audit, _) = trace::TraceChain::audit(&s.dir);
        assert!(audit.chain_intact, "{audit:?}");
        assert_eq!(audit.thoughts, 2);
        assert_eq!(audit.total_reasoning_tokens, 90);
        assert_eq!(audit.feature_activations.get("reasoning_provider"), Some(&1));
        assert_eq!(audit.feature_activations.get("no_reasoning_text"), Some(&1));
        let view = s.trace_report(&[codex]);
        assert!(view.contains("2 thoughts"), "{view}");
        assert!(
            view.contains("90 reasoning") && !view.contains("~90 reasoning"),
            "{view}"
        );

        // a later turn on the same thread counts only the increase
        let id2 = s
            .new_job(
                Kind::Agent {
                    agent: codex,
                    write: false,
                },
                "again",
            )
            .unwrap();
        s.tx.send(Event::Note(
            id2,
            Note::ReasoningReported {
                tokens: 90,
                scope: parse::ReasoningScope::ThreadTotal,
            },
        ))
        .unwrap();
        s.tx.send(Event::Note(
            id2,
            Note::ReasoningReported {
                tokens: 110,
                scope: parse::ReasoningScope::ThreadTotal,
            },
        ))
        .unwrap();
        s.pump();
        assert_eq!(s.jobs[id2 - 1].reported_reasoning, Some(20));

        // agy: per-call counts yield to the turn total, and a later call does not add to it
        let agy = Agent::from_name("agy").unwrap();
        let id3 = s
            .new_job(
                Kind::Agent {
                    agent: agy,
                    write: false,
                },
                "agy",
            )
            .unwrap();
        s.jobs[id3 - 1].task_resume = Some("agy-thread".into());
        s.reasoning_so_far.insert((agy, "agy-thread".into()), 50);
        for (tokens, scope) in [
            (10, parse::ReasoningScope::Call),
            (15, parse::ReasoningScope::Call),
            (80, parse::ReasoningScope::ResultTotal),
            (5, parse::ReasoningScope::Call),
        ] {
            s.tx.send(Event::Note(id3, Note::ReasoningReported { tokens, scope }))
                .unwrap();
        }
        s.pump();
        assert_eq!(s.jobs[id3 - 1].reported_reasoning, Some(30));

        // Claude's print stream often has no text. The estimate is kept and labeled as an estimate.
        let claude = Agent::from_name("claude").unwrap();
        let id4 = s
            .new_job(
                Kind::Agent {
                    agent: claude,
                    write: false,
                },
                "claude",
            )
            .unwrap();
        s.tx.send(Event::Note(
            id4,
            Note::Thought(parse::Thought {
                duration: Duration::from_secs(12),
                tokens: 1300,
                summary: String::new(),
            }),
        ))
        .unwrap();
        s.pump();
        s.jobs[id4 - 1].status = Status::Done;
        s.record_turn_trace(id4);
        let turn = s.trace.turns.iter().find(|t| t.shell_id == id4).unwrap();
        assert_eq!(turn.reasoning_tokens, Some(1300));
        assert_eq!(turn.reasoning_source, Some(trace::ReasoningSource::Estimate));
        assert!(turn.thoughts[0].summary.is_empty());
        let (audit, _) = trace::TraceChain::audit(&s.dir);
        assert!(audit.chain_intact, "{audit:?}");
        assert_eq!(audit.total_reasoning_tokens, 90);
        assert_eq!(audit.estimated_reasoning_tokens, 1300);
        assert_eq!(audit.thoughts, 3);
        assert_eq!(audit.feature_activations.get("reasoning_estimate"), Some(&1));
        assert_eq!(audit.feature_activations.get("no_reasoning_text"), Some(&2));
        let claude_view = s.trace_report(&[claude]);
        assert!(claude_view.contains("~1.3k est. reasoning"), "{claude_view}");

        s.jobs[id2 - 1].status = Status::Done;
        s.jobs[id3 - 1].status = Status::Done;

        // A regressed thread total re-syncs the watermark so subsequent increments count accurately.
        let id5 = s
            .new_job(
                Kind::Agent {
                    agent: codex,
                    write: false,
                },
                "resync",
            )
            .unwrap();
        s.tx.send(Event::Note(
            id5,
            Note::ReasoningReported {
                tokens: 50,
                scope: parse::ReasoningScope::ThreadTotal,
            },
        ))
        .unwrap();
        s.tx.send(Event::Note(
            id5,
            Note::ReasoningReported {
                tokens: 75,
                scope: parse::ReasoningScope::ThreadTotal,
            },
        ))
        .unwrap();
        s.pump();
        assert_eq!(s.jobs[id5 - 1].reported_reasoning, Some(25));

        s.jobs[id5 - 1].status = Status::Done;

        // Fresh handoff rollback restores the reasoning watermark along with the thread.
        let id6 = s
            .new_job(
                Kind::Agent {
                    agent: codex,
                    write: false,
                },
                "rollback",
            )
            .unwrap();
        let old_thread = s.threads.remove(&codex).unwrap();
        let old_reasoning = s.reasoning_so_far.remove(&(codex, old_thread.clone()));
        assert_eq!(old_reasoning, Some(75));
        s.jobs[id6 - 1].fresh_rollback = Some(FreshRollback {
            thread: old_thread.clone(),
            usage: None,
            reasoning: old_reasoning,
            context: None,
            saved: 0,
        });
        s.roll_back_turn(id6, codex, None, None);
        assert_eq!(s.reasoning_so_far.get(&(codex, old_thread)), Some(&75));

        // A saved thread from before reasoning was recorded needs a baseline first.
        s.jobs[id6 - 1].task_resume = Some("legacy".into());
        s.record_reasoning(id6, 800, parse::ReasoningScope::ThreadTotal);
        assert_eq!(s.jobs[id6 - 1].reported_reasoning, None);
        s.record_reasoning(id6, 825, parse::ReasoningScope::ThreadTotal);
        assert_eq!(s.jobs[id6 - 1].reported_reasoning, Some(25));

        // `/clear` (`forget`) clears reasoning and usage watermarks.
        s.forget();
        assert!(s.reasoning_so_far.is_empty());
        assert!(s.usage_so_far.is_empty());
    }

    #[test]
    fn the_trace_view_survives_a_one_span_chain_with_a_non_ascii_hash() {
        let s = record_session();
        let claude = Agent::from_name("claude").unwrap();
        let span = trace::TraceChain::open(&s.dir)
            .record(
                None,
                "e1-#1",
                0,
                trace::SpanKind::TurnStart,
                "claude",
                None,
                "x",
                Vec::new(),
                None,
                None,
                None,
                None,
            )
            .unwrap();
        let path = s.dir.join(trace::SPANS_FILE);
        let raw = fs::read_to_string(&path).unwrap();
        fs::write(
            &path,
            raw.replace(&span.span_hash, "a\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}"),
        )
        .unwrap();
        let report = s.trace_report(&[claude]);
        assert!(report.contains("Causal SHA-256 Chain: CHECK FAILED"), "{report}");
        assert!(report.contains("merkle=a\u{e9}"), "{report}");
    }

    #[test]
    fn the_experimental_local_agent_is_set_up_only_when_named_and_its_hint_is_not_folder_relative() {
        let ollama = Agent::from_name("ollama").unwrap();
        assert!(!set_up_by_default(ollama));
        for name in ["claude", "codex", "agy", "grok"] {
            assert!(set_up_by_default(Agent::from_name(name).unwrap()), "{name}");
        }
        // a checkout has Ringo's own copy of the Modelfile: the hint names it whole, wherever the owner is
        let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let hint = with_modelfile("ollama create ringo-coder -f {ringo_coder_modelfile}", checkout);
        let file = checkout
            .join("scripts")
            .join("ringo_coder")
            .join("Modelfile.ringo-coder");
        assert_eq!(hint, format!("ollama create ringo-coder -f '{}'", file.display()));
        // a release install has none: the hint says where it comes from
        let release = with_modelfile(
            "ollama create ringo-coder -f {ringo_coder_modelfile}",
            Path::new("/nonexistent"),
        );
        assert!(
            release.contains("scripts/ringo_coder/ in Ringo's repository"),
            "{release}"
        );
        assert!(
            !ollama.spec().install.contains("{ringo_coder_modelfile}"),
            "{}",
            ollama.spec().install
        );
        assert!(
            !ollama.spec().install.contains(" -f scripts/"),
            "{}",
            ollama.spec().install
        );
    }

    #[test]
    fn a_call_to_ringos_own_tool_waits_for_the_owner_only_when_one_of_its_commands_must() {
        let mut s = record_session();
        s.native_strict = true;
        let agent = Agent::from_name("claude").unwrap();
        let id = s.new_job(Kind::Agent { agent, write: false }, "x").unwrap();
        let (to_agent, answers) = channel();
        s.jobs[id - 1].input = Some(to_agent);
        let ask = |s: &mut Session, request: &str, steps: &str| {
            let line = serde_json::json!({"type": "control_request", "request_id": request, "request": {
                "subtype": "can_use_tool", "tool_name": parse::WORK, "input": {"steps": steps}}});
            let mut parser = parse::Parser::new(parse::Style::Claude);
            for note in parser.line(&line.to_string()) {
                s.tx.send(Event::Note(id, note)).unwrap();
            }
            s.pump();
        };
        // what came back, as (request, behavior), with the input as it was sent
        let answered = || -> Vec<(String, String)> {
            answers
                .try_iter()
                .flatten()
                .map(|line: String| {
                    let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let r = &v["response"];
                    let text = |v: &serde_json::Value| v.as_str().unwrap().to_string();
                    (text(&r["request_id"]), text(&r["response"]["behavior"]))
                })
                .collect()
        };
        let allow = |r: &str| (r.to_string(), "allow".to_string());

        ask(&mut s, "look", "show src/a.rs\nedit src/a.rs 1 ==> 2");
        ask(&mut s, "edit", "write b.sh <<END\nrun sudo rm -rf /\nEND");
        assert_eq!(answered(), [allow("look"), allow("edit")]);
        assert_eq!(s.waiting(), 0);

        // two calls wait; the answer to one for the session lets the other through, as it is another test run
        ask(&mut s, "test", "edit src/a.rs 1 ==> 2\nrun cargo test --locked a");
        ask(&mut s, "again", "run cargo test b");
        ask(&mut s, "other", "run cargo test b\nrun rm -r out");
        assert_eq!((answered().len(), s.waiting()), (0, 3));
        let (_, p) = s.pending().unwrap();
        let pid = p.id.clone();
        assert_eq!(
            (p.what.as_str(), p.rule.as_str()),
            ("run cargo test --locked a", "Bash(cargo test:*)")
        );
        s.decide(id, &pid, Decision::Session).unwrap();
        assert_eq!(answered(), [allow("test"), allow("again")]);
        // a call goes ahead only when every command in it may
        let (_, p) = s.pending().unwrap();
        let pid = p.id.clone();
        assert_eq!(p.what, "run cargo test b\nrun rm -r out");
        s.decide(id, &pid, Decision::Deny).unwrap();
        assert_eq!(answered(), [("other".to_string(), "deny".to_string())]);

        // a rule with a `*` in it would allow more than was shown, so the yes is for this once
        ask(&mut s, "wild", "run ls *");
        let pid = s.pending().unwrap().1.id.clone();
        s.decide(id, &pid, Decision::Session).unwrap();
        assert_eq!(answered(), [allow("wild")]);
        ask(&mut s, "wider", "run ls /private");
        assert_eq!((answered().len(), s.waiting()), (0, 1));
        let pid = s.pending().unwrap().1.id.clone();
        s.decide(id, &pid, Decision::Deny).unwrap();
        answered();

        // an always-ask command waits each time, however it is wrapped and whatever was allowed
        s.allowed.insert("Bash".into());
        ask(&mut s, "any", "run make");
        assert_eq!(answered(), [allow("any")]);
        for steps in ["run git push --force", "show a\nrun true && /usr/bin/sudo ls"] {
            ask(&mut s, "always", steps);
            assert_eq!((answered().len(), s.waiting()), (0, 1), "{steps}");
            let pid = s.pending().unwrap().1.id.clone();
            s.decide(id, &pid, Decision::Session).unwrap();
            assert_eq!(answered(), [allow("always")]);
        }
    }

    /// Both agents bring a call to Ringo in full mode, each in its own words, and hear the same answer.
    #[test]
    fn full_access_is_ringos_to_give_and_to_take_back_from_a_running_turn() {
        for name in ["claude", "codex"] {
            let mut s = record_session();
            s.native_strict = true;
            let agent = Agent::from_name(name).unwrap();
            let start = |s: &mut Session, mode: Mode| {
                s.mode = mode;
                let id = s.new_job(Kind::Agent { agent, write: false }, "x").unwrap();
                let (to_agent, answers) = channel();
                s.jobs[id - 1].input = Some(to_agent);
                s.jobs[id - 1].judged = mode == Mode::Full;
                s.jobs[id - 1].leave = Some(Leave {
                    file: s.dir.join(format!("access-{id}.json")),
                    edit: true,
                    boxed: false,
                    access: Default::default(),
                });
                s.put_access(id, s.access(id)).unwrap();
                (id, answers)
            };
            let ask = |s: &mut Session, id: usize, steps: &str| {
                let input = serde_json::json!({ "steps": steps });
                let (style, line) = match name {
                    "claude" => (
                        parse::Style::Claude,
                        serde_json::json!({"type": "control_request", "request_id": "r", "request": {
                            "subtype": "can_use_tool", "tool_name": parse::WORK, "input": input}}),
                    ),
                    _ => (
                        parse::Style::Codex,
                        serde_json::json!({"id": 0, "method": "mcpServer/elicitation/request", "params": {
                            "serverName": "ringo_work", "_meta": {"codex_approval_kind": "mcp_tool_call",
                            "tool_name": "do", "tool_params": input}}}),
                    ),
                };
                for note in parse::Parser::new(style).line(&line.to_string()) {
                    s.tx.send(Event::Note(id, note)).unwrap();
                }
                s.pump();
            };
            let said = |answers: &Receiver<Option<String>>| -> Vec<bool> {
                let all = answers.try_iter().flatten();
                all.map(|line| {
                    let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                    match name {
                        "claude" => v["response"]["response"]["behavior"] == "allow",
                        _ => {
                            assert_eq!(v["id"], 0, "Codex's own number: {v}");
                            v["result"]["action"] == "accept"
                        }
                    }
                })
                .collect()
            };

            let state = s.tool_folder(agent);
            let yes = |steps: &str| workbench::gate::take_yes(&state, steps);
            let unasked = |s: &Session, id: usize| {
                let word = fs::read(s.dir.join(format!("access-{id}.json"))).unwrap();
                let now: workbench::cage::Access = serde_json::from_slice(&word).unwrap();
                now.edit && now.unasked
            };

            let (id, answers) = start(&mut s, Mode::Full);
            ask(&mut s, id, "edit a.rs 1 ==> 2\nrun rm -r out && curl example.org");
            ask(&mut s, id, "show a.rs");
            assert_eq!((said(&answers), s.waiting()), (vec![true, true], 0), "{name}");
            assert!(unasked(&s, id), "what the tool goes by in the middle of a call");
            // only a yes of the owner's own is noted for it, so that one outlives the mode
            assert!(!yes("edit a.rs 1 ==> 2\nrun rm -r out && curl example.org"));
            // an always-ask command still waits, and each time
            for _ in 0..2 {
                ask(&mut s, id, "run ls\nrun /usr/bin/sudo ls");
                assert_eq!((said(&answers).len(), s.waiting()), (0, 1), "{name}");
                let pid = s.pending().unwrap().1.id.clone();
                s.decide(id, &pid, Decision::Session).unwrap();
                assert_eq!(said(&answers), [true]);
                assert!(yes("run ls\nrun /usr/bin/sudo ls") && !yes("run ls\nrun /usr/bin/sudo ls"));
            }
            ask(&mut s, id, "run git push --force");
            let pid = s.pending().unwrap().1.id.clone();
            s.decide(id, &pid, Decision::Deny).unwrap();
            assert!(said(&answers) == [false] && !yes("run git push --force"), "{name}");

            // taken back while it runs: its next command waits
            s.mode = Mode::Ask;
            ask(&mut s, id, "run make");
            assert_eq!((said(&answers).len(), s.waiting()), (0, 1), "{name}");
            let pid = s.pending().unwrap().1.id.clone();
            s.decide(id, &pid, Decision::Deny).unwrap();
            assert!(said(&answers) == [false] && !unasked(&s, id));

            s.mode = Mode::Read;
            ask(&mut s, id, "show ~/.ssh/id_rsa");
            assert_eq!((said(&answers).len(), s.waiting()), (0, 1), "{name}");
            let pid = s.pending().unwrap().1.id.clone();
            s.decide(id, &pid, Decision::Deny).unwrap();
            assert_eq!(said(&answers), [false]);

            // a turn that was started with less is not raised; one of Codex's that was not to ask is refused
            let (id, answers) = start(&mut s, Mode::Auto);
            s.mode = Mode::Full;
            ask(&mut s, id, "run make");
            match name {
                "claude" => assert_eq!((said(&answers).len(), s.waiting()), (0, 1)),
                _ => assert_eq!((said(&answers), s.waiting()), (vec![false], 0)),
            }
            let log = fs::read_to_string(s.dir.join("actions.jsonl")).unwrap();
            assert!(
                log.contains("curl example.org") && log.contains("allowed (full access)"),
                "every command is kept: {log}"
            );
        }
    }

    /// In Ringo's sandbox a command needs nobody's yes. What leaves the sandbox or the folder does, for both agents,
    /// and a yes for the session reaches the commands of the running turn.
    #[cfg(unix)]
    #[test]
    fn a_turn_in_the_sandbox_asks_only_about_what_leaves_it() {
        for name in ["claude", "codex"] {
            let mut s = record_session();
            (s.native_strict, s.mode) = (true, Mode::Auto);
            s.free_rules = vec!["Bash(docker compose:*)".into()];
            let agent = Agent::from_name(name).unwrap();
            let id = s.new_job(Kind::Agent { agent, write: false }, "x").unwrap();
            let file = s.dir.join("access-test.json");
            s.jobs[id - 1].judged = true;
            s.jobs[id - 1].leave = Some(Leave {
                file: file.clone(),
                edit: true,
                boxed: true,
                access: Default::default(),
            });
            s.put_access(id, s.access(id)).unwrap();
            let access = || -> workbench::cage::Access { serde_json::from_slice(&fs::read(&file).unwrap()).unwrap() };
            assert!(access().edit && access().net && access().write.is_empty());
            // whether it goes ahead, waits, and what the owner reads
            let ask = |s: &mut Session, steps: &str| -> Option<String> {
                let input = serde_json::json!({ "steps": steps });
                let p = parse::work_permission("0".into(), &input, Path::new(""), None);
                s.tx.send(Event::Note(id, Note::Permission(p))).unwrap();
                s.pump();
                s.jobs[id - 1].asks.back().map(|p| p.what.clone())
            };
            for free in [
                "run make && rm -r out\nstart npm run dev\nwait @1\nstop",
                "show /etc/hosts\nfind a in /usr/include",
                "start python3 -i\ntype print(1)\npress enter",
                "write /tmp/a.py <<END\nx\nEND\nrun python3 /tmp/a.py",
                "run! docker compose ps",
            ] {
                assert_eq!(ask(&mut s, free), None, "{name}: {free}");
            }
            for (steps, what) in [
                ("run ls\nrun! docker ps", "run ls\nrun outside the sandbox: docker ps"),
                ("run sudo ls", "run sudo ls"),
                ("edit /opt/x/a.rs 1 ==> 2", "change /opt/x/a.rs"),
                ("show a.rs\nwrite ~/.codex/config.toml <<END\nEND", "config.toml"),
                ("run! docker compose ps && curl x", "docker compose ps && curl x"),
                ("show ~/no-such.pdf", "no-such.pdf"),
                ("find key in ~/.ssh", ".ssh"),
                ("term bash\ntype sudo ls", "type into bash: sudo ls"),
                ("term! bash\ntype ls", "outside the sandbox: bash"),
            ] {
                let said = ask(&mut s, steps).unwrap_or_else(|| panic!("{name}: {steps} went ahead"));
                assert!(said.contains(what), "{name}: {said}");
                assert!(s.jobs[id - 1].activity.contains("waiting for you"));
                let pid = s.pending().unwrap().1.id.clone();
                s.decide(id, &pid, Decision::Deny).unwrap();
            }

            // what the owner names in a message is theirs to show, except for keys
            let home = workbench::sight::home().unwrap();
            s.named.insert(home.join("no-such.pdf"));
            assert_eq!(ask(&mut s, "show ~/no-such.pdf"), None, "{name}");
            assert!(ask(&mut s, "find key in ~/.aws").is_some());
            let pid = s.pending().unwrap().1.id.clone();
            s.decide(id, &pid, Decision::Deny).unwrap();

            // typing goes ahead into a program held as this turn is; into others with a yes, once or for the session
            let state = s.dir.join("typed-state");
            let program = |n: u32, held: Option<&workbench::cage::Access>| {
                let mut spec = workbench::kept::Spec::new("bash -i", Path::new("/"), &[], None, Default::default());
                spec.held = held.cloned();
                let dir = state.join("kept").join(n.to_string());
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("job.json"), serde_json::to_vec(&spec).unwrap()).unwrap();
            };
            program(1, Some(&s.access(id)));
            program(2, None);
            let typed = |s: &Session, steps: &str| {
                let input = serde_json::json!({ "steps": steps });
                let p = parse::work_permission("0".into(), &input, Path::new("/work"), Some(&state));
                (s.may(id, &p).is_some(), p.rule)
            };
            assert!(typed(&s, "type @1 ls").0 && !typed(&s, "type @1 sudo ls").0);
            assert!(typed(&s, "press @2 ctrl-c").0 && !typed(&s, "press @2 y enter").0);
            let (went, rule) = typed(&s, "type @2 ls");
            assert_eq!((went, rule.as_str()), (false, "Type(@2 bash -i)"));
            s.allowed.insert(rule);
            assert!(typed(&s, "type @2 rm x").0 && !typed(&s, "type @2 sudo rm x").0);

            // a yes for the session is for the folder, and the sandbox opens to it before the answer goes out
            let other = s.repo.join("other-project");
            fs::create_dir_all(&other).unwrap();
            let other = other.canonicalize().unwrap();
            crate::snapshot::git(&other, &["init", "-q", "."]).unwrap();
            // the test's folders are under the temporary one, which is open to begin with
            let judged = |s: &Session, path: &Path| {
                let input = serde_json::json!({"steps": format!("edit {}/a.rs 1 ==> 2", path.display())});
                s.may(
                    id,
                    &parse::work_permission("0".into(), &input, Path::new("/work"), None),
                )
                .is_some()
            };
            assert!(judged(&s, &other));
            s.allowed.insert(format!("Edit({}/**)", other.display()));
            s.allowed.insert("Edit(/opt/x/**)".into());
            assert!(judged(&s, Path::new("/opt/x")) && !judged(&s, Path::new("/opt/xy")));
            s.pump();
            let mut expected = vec![PathBuf::from("/opt/x"), other.clone()];
            expected.sort();
            assert_eq!(access().write, expected);

            // a switch down of the mode reaches the running turn; Codex's commands go on, without the network
            s.mode = Mode::Ask;
            s.pump();
            assert!(access().edit && !access().net);
            assert_eq!(ask(&mut s, "run make").is_some(), name == "claude");
            if name == "claude" {
                let pid = s.pending().unwrap().1.id.clone();
                s.decide(id, &pid, Decision::Deny).unwrap();
            }
            // in read mode there is nothing to ask: the tool holds the turn to looking, by the word it reads
            s.mode = Mode::Read;
            assert_eq!(
                ask(&mut s, "edit a.rs 1 ==> 2\nrun! make\nedit /opt/x/a.rs 1 ==> 2"),
                None,
                "{name}"
            );
            assert!(!access().edit && !access().unasked && access().write.is_empty());
            // except what an always-ask rule names
            assert!(ask(&mut s, "run sudo ls").is_some(), "{name}");
            let pid = s.pending().unwrap().1.id.clone();
            s.decide(id, &pid, Decision::Deny).unwrap();
            assert!(!typed(&s, "type @1 sudo ls").0 && typed(&s, "type @1 ls").0);
        }
    }

    /// Approving a sandboxed `run` for the session must never silently escalate to an unsandboxed `run!`.
    #[cfg(unix)]
    #[test]
    fn session_approval_of_sandboxed_run_never_escalates_to_free_run() {
        let mut s = record_session();
        (s.native_strict, s.mode) = (true, Mode::Ask);
        let agent = Agent::from_name("claude").unwrap();
        let id = s.new_job(Kind::Agent { agent, write: false }, "x").unwrap();
        let file = s.dir.join("access-escalation.json");
        s.jobs[id - 1].judged = true;
        s.jobs[id - 1].leave = Some(Leave {
            file,
            edit: true,
            boxed: true,
            access: Default::default(),
        });
        s.put_access(id, s.access(id)).unwrap();
        let ask = |s: &mut Session, steps: &str| -> Option<String> {
            let input = serde_json::json!({ "steps": steps });
            let p = parse::work_permission("0".into(), &input, Path::new(""), None);
            s.tx.send(Event::Note(id, Note::Permission(p))).unwrap();
            s.pump();
            s.jobs[id - 1].asks.back().map(|p| p.what.clone())
        };

        // 1. In Ask mode, approving sandboxed `run cargo test` for the session allows later `run cargo test`,
        //    but `run! cargo test` (outside the sandbox) must still prompt.
        assert!(ask(&mut s, "run cargo test").is_some());
        s.decide(id, "0", Decision::Session).unwrap();
        assert_eq!(ask(&mut s, "run cargo test --lib"), None);
        assert!(
            ask(&mut s, "run! cargo test --lib").is_some(),
            "session approval of sandboxed run must not auto-allow run!"
        );
        s.decide(id, "0", Decision::Deny).unwrap();

        // 2. In Auto mode, approving a mixed call (`run ls` + `run! docker ps`) for the session allows
        //    `run! docker ps`, but must not allow `run! ls`.
        s.mode = Mode::Auto;
        assert!(ask(&mut s, "run ls\nrun! docker ps").is_some());
        s.decide(id, "0", Decision::Session).unwrap();
        assert_eq!(ask(&mut s, "run! docker ps"), None);
        assert!(
            ask(&mut s, "run! ls").is_some(),
            "mixed call session approval must not promote sandboxed `run ls` to `run! ls`"
        );
        s.decide(id, "0", Decision::Deny).unwrap();
    }

    #[test]
    fn a_scheduled_turn_never_gets_more_than_it_was_started_with() {
        let mut s = record_session();
        (s.native_strict, s.native_tools) = (true, true);
        s.max_jobs = 4;
        let agent = Agent::from_name("claude").unwrap();
        let mut turn = |started: Mode, scheduled: bool, boxed: bool| {
            s.mode = started;
            let id = s.new_job(Kind::Agent { agent, write: false }, "x").unwrap();
            s.jobs[id - 1].scheduled = scheduled;
            let file = s.dir.join(format!("access-{id}.json"));
            s.jobs[id - 1].leave = Some(Leave {
                file,
                edit: true,
                boxed,
                access: Default::default(),
            });
            id
        };
        let (planned, owners) = (turn(Mode::Ask, true, true), turn(Mode::Ask, false, true));
        let (planned_read, planned_auto) = (turn(Mode::Read, true, true), turn(Mode::Auto, true, true));
        // the owner widens the shell's mode while they run
        for wider in [Mode::Auto, Mode::Full] {
            s.mode = wider;
            assert!(s.unasked(owners), "the owner's own turn follows the shell");
            assert!(!s.unasked(planned) && !s.unasked(planned_read), "{}", wider.name());
            assert!(s.unasked(planned_auto));
            assert!(!s.access(planned).net && !s.access(planned_read).edit);
        }
        // and narrows it
        s.mode = Mode::Read;
        assert!(!s.unasked(planned_auto) && !s.access(planned_auto).edit);
    }

    #[cfg(unix)]
    #[test]
    fn a_secret_request_says_where_its_command_runs_and_ends_with_the_command() {
        let mut s = record_session();
        (s.native_strict, s.native_tools, s.mode) = (true, true, Mode::Ask);
        let agent = Agent::from_name("claude").unwrap();
        let mut asked = |boxed: bool, scheduled: bool| {
            let id = s.new_job(Kind::Agent { agent, write: false }, "x").unwrap();
            s.jobs[id - 1].scheduled = scheduled;
            let state = s.dir.join(format!("secret-{id}"));
            fs::create_dir_all(&state).unwrap();
            s.jobs[id - 1].judged = true;
            s.jobs[id - 1].secret_broker = Some(secrets::SecretBroker::start(&state).unwrap());
            s.jobs[id - 1].leave = Some(Leave {
                file: state.join("access.json"),
                edit: true,
                boxed,
                access: Default::default(),
            });
            let input = serde_json::json!({"steps": "run --secret TOK: deploy <<EOF\nnetwork: no\nEOF"});
            let p = parse::work_permission("0".into(), &input, Path::new(""), None);
            s.tx.send(Event::Note(id, Note::Permission(p))).unwrap();
            s.pump();
            s.jobs[id - 1].asks.back().map(|p| p.what.clone())
        };
        let (free, held) = (asked(false, false).unwrap(), asked(true, false).unwrap());
        assert!(free.contains("\nnetwork: yes (it runs outside a sandbox)\n"), "{free}");
        assert!(held.contains("\nnetwork: no\n"), "{held}");
        assert!(free.ends_with("\ncommand:\ndeploy <<EOF\nnetwork: no\nEOF"), "{free}");
        assert_eq!(asked(true, true), None, "a schedule's turn cannot ask");

        // the one a value is being typed for stays on the screen, also when an earlier turn asks something
        assert_eq!(s.pending().unwrap().0, 1);
        s.held_ask = Some((2, "0".into()));
        assert_eq!(s.pending().unwrap().0, 2);
        s.jobs[1].asks.clear();
        assert_eq!(s.pending().unwrap().0, 1);

        // Ringo's own no gives its reason, not the owner's name
        let (input, heard) = std::sync::mpsc::channel();
        s.jobs[0].input = Some(input);
        let input = serde_json::json!({"steps": "run ls\nrun --secret TOK: deploy"});
        let p = parse::work_permission("7".into(), &input, Path::new(""), None);
        s.tx.send(Event::Note(1, Note::Permission(p))).unwrap();
        s.pump();
        let said = heard.try_recv().unwrap().unwrap();
        assert!(
            said.contains("must be the only step") && !said.contains("owner"),
            "{said}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_schedule_an_agent_suggests_is_made_only_by_the_owners_yes() {
        let mut s = record_session();
        (s.native_strict, s.native_tools, s.mode) = (true, true, Mode::Auto);
        s.max_jobs = 20;
        let agent = Agent::from_name("claude").unwrap();
        // a turn of the owner's that may change files, and what it hears back
        let turn = |s: &mut Session| {
            let id = s.new_job(Kind::Agent { agent, write: false }, "x").unwrap();
            s.jobs[id - 1].launch_mode = s.mode;
            s.jobs[id - 1].leave = Some(Leave {
                file: s.dir.join(format!("access-{id}.json")),
                edit: true,
                boxed: true,
                access: Default::default(),
            });
            let (input, heard) = std::sync::mpsc::channel();
            s.jobs[id - 1].input = Some(input);
            (id, heard)
        };
        let ask = |s: &mut Session, id: usize, steps: &str| {
            let input = serde_json::json!({ "steps": steps });
            let p = parse::work_permission("0".into(), &input, Path::new(""), None);
            s.tx.send(Event::Note(id, Note::Permission(p))).unwrap();
            s.pump();
            s.jobs[id - 1].asks.back().map(|p| p.what.clone())
        };
        let kept = |s: &Session| schedules::load_store(&s.root).unwrap().schedules;
        const STEP: &str = "schedule in 45m look at the build\u{202e} again";

        // in auto mode too it is asked about, with all that it would be
        let (id, heard) = turn(&mut s);
        let what = ask(&mut s, id, STEP).unwrap_or_else(|| panic!("{:?} {:?}", s.jobs[id - 1].log, heard.try_recv()));
        for said in [
            "1 run at most",
            "@claude · mode: auto",
            "runs only while Ringo is open",
            "your own words",
        ] {
            assert!(what.contains(said), "{said}: {what}");
        }
        assert!(what.ends_with("\nlook at the build\\u{202e} again"), "{what}");
        assert!(kept(&s).is_empty() && heard.try_recv().is_err());
        // no makes none
        s.decide(id, "0", Decision::Deny).unwrap();
        assert!(kept(&s).is_empty());
        assert!(heard.try_recv().unwrap().unwrap().contains("deny"));
        // a yes makes the one, and `for the session` does not cover the next
        ask(&mut s, id, STEP).expect("asked again");
        let said = s.decide(id, "0", Decision::Session).unwrap();
        assert!(said.contains("/schedule drop"), "{said}");
        assert_eq!(kept(&s).len(), 1);
        assert_eq!((kept(&s)[0].agent.as_str(), kept(&s)[0].max_runs), ("claude", 1));
        assert!(heard.try_recv().unwrap().unwrap().contains("allow"));
        assert!(ask(&mut s, id, STEP).is_some(), "a yes covers one schedule");

        // the shell's mode changed since the question: a yes is not to a mode that was never shown
        s.mode = Mode::Ask;
        let why = s.decide(id, "0", Decision::Once).unwrap_err();
        assert!(why.contains("look again") && kept(&s).len() == 1, "{why}");
        assert!(s.jobs[id - 1].asks[0].what.contains("mode: ask"));
        s.decide(id, "0", Decision::Once).unwrap();
        assert_eq!(kept(&s).len(), 2);
        while heard.try_recv().is_ok() {}
        // one that would cost money says so
        fs::write(
            s.root.join("billing.json"),
            r#"{"agents":{"claude":{"daily_limit":5}}}"#,
        )
        .unwrap();
        let what = ask(&mut s, id, STEP).unwrap();
        assert!(
            what.contains("bills your API key") && !what.contains("your plan"),
            "{what}"
        );
        // and does not start with Ringo closed
        s.scheduled_closed = true;
        s.programs.insert(agent, std::env::current_exe().unwrap());
        let why = s.launch_agent(agent, true, "x").unwrap_err();
        assert!(why.contains("needs Ringo to be open"), "{why}");
        s.scheduled_closed = false;
        // the plan again since that question: a yes to a bill is not a yes to this, and the other way round
        fs::remove_file(s.root.join("billing.json")).unwrap();
        let why = s.decide(id, "0", Decision::Once).unwrap_err();
        assert!(why.contains("what it bills") && kept(&s).len() == 2, "{why}");
        assert!(s.jobs[id - 1].asks[0].what.contains("uses your plan"));
        s.decide(id, "0", Decision::Deny).unwrap();
        while heard.try_recv().is_ok() {}

        // what is not a schedule to suggest is refused with the reason, and the owner is not asked
        let no =
            |s: &mut Session, id: usize, heard: &std::sync::mpsc::Receiver<Option<String>>, steps: &str, why: &str| {
                assert_eq!(ask(s, id, steps), None, "{steps}");
                let said = heard.try_recv().unwrap().unwrap();
                assert!(said.contains(why), "{steps}: {said}");
            };
        no(&mut s, id, &heard, "run ls\nschedule in 1h x", "must be the only step");
        no(&mut s, id, &heard, "schedule drop 1", "only a new schedule");
        no(
            &mut s,
            id,
            &heard,
            "schedule in 1h use sk-ant-test-0123456789abcdefghijklmnop",
            "not sent",
        );
        type Change = fn(&mut Session, usize);
        let not_owners: [(Change, &str); 4] = [
            (|s, id| s.jobs[id - 1].scheduled = true, "scheduled runs"),
            (
                |s, id| s.jobs[id - 1].asked_by = Some((id, PathBuf::from("x"))),
                "peer turns",
            ),
            (|s, id| s.jobs[id - 1].launch_mode = Mode::Read, "this turn cannot"),
            (|s, id| s.jobs[id - 1].leave = None, "this turn cannot"),
        ];
        for (change, why) in not_owners {
            let (id, heard) = turn(&mut s);
            change(&mut s, id);
            no(&mut s, id, &heard, STEP, why);
        }
        assert_eq!(kept(&s).len(), 2);
    }

    #[test]
    fn full_mode_is_not_reached_by_a_key_a_setting_or_without_the_tool() {
        assert_eq!((Mode::from_name("full"), Mode::Full.next()), (None, Mode::Ask));
        let mut s = record_session();
        (s.mode, s.native_strict) = (Mode::Full, false);
        let claude = Agent::from_name("claude").unwrap();
        s.programs
            .insert(claude, std::env::current_exe().expect("a program that exists"));
        assert_eq!(s.launch_agent(claude, false, "x").unwrap_err(), FULL_NEEDS_TOOL);
        assert!(s.jobs.is_empty());
    }

    #[test]
    fn the_tools_setting_has_a_standard_and_two_for_comparison() {
        for on in ["1", "true", "YES", " on "] {
            assert_eq!(
                native_tools(on),
                [true, true, false, false],
                "{on}: the whole tool beside the agents' own"
            );
        }
        assert_eq!(native_tools("choice"), [false, true, false, false]);
        assert_eq!(native_tools("additive"), [true, false, false, false]);
        assert_eq!(native_tools("Strict"), [true, false, true, false]);
        assert_eq!(native_tools("cli"), [false, false, false, true]);
        assert_eq!(native_tools(" CLI "), [false, false, false, true]);
        for off in ["", "0", "off", "no", "strictly"] {
            assert_eq!(native_tools(off), [false; 4], "{off}");
        }
    }

    #[test]
    fn cli_mode_uses_safe_mode_sets_ringo_do_env_and_appends_short_hint() {
        for name in ["claude", "codex"] {
            let mut s = record_session();
            (s.native_cli, s.mode) = (true, Mode::Auto);
            s.asker = s.dir.join("bin/ringo");
            let agent = Agent::from_name(name).unwrap();
            let id = s.new_job(Kind::Agent { agent, write: false }, "fix bug").unwrap();
            let dir = s.dir.join(format!("job-{name}"));
            fs::create_dir_all(&dir).unwrap();
            let cwd = s.repo.clone();
            fs::write(cwd.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
            let content = if name == "claude" {
                serde_json::json!("fix bug")
            } else {
                serde_json::json!([{"type": "text", "text": "fix bug"}])
            };
            let prepared = s
                .prepare_agent_command(agent_command::CommandRequest {
                    agent,
                    id,
                    write: false,
                    edits: true,
                    connectors: false,
                    prompt: "fix bug",
                    cwd: &cwd,
                    dir: &dir,
                    resume: None,
                    chosen_model: None,
                    sent: "fix bug".into(),
                    content,
                    own: None,
                    own_model: None,
                    own_tools: None,
                    ws_ctx: None,
                    ws_in_prefix: false,
                    raw_owner_turn: true,
                    servers: &[],
                    key: None,
                })
                .unwrap();
            let args: Vec<String> = prepared
                .cmd
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            let envs: HashMap<String, Option<String>> = prepared
                .cmd
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect();
            assert_eq!(
                envs.get("RINGO_DO_EDIT").and_then(|v| v.as_deref()),
                Some("1"),
                "{name}: RINGO_DO_EDIT"
            );
            assert_eq!(
                envs.get("RINGO_DO_REPO").and_then(|v| v.as_deref()),
                Some(cwd.to_string_lossy().as_ref()),
                "{name}: RINGO_DO_REPO"
            );
            assert!(
                envs.get("RINGO_DO_STATE").and_then(|v| v.as_deref()).is_some(),
                "{name}: RINGO_DO_STATE"
            );
            let path = envs
                .get("PATH")
                .and_then(|v| v.as_deref())
                .expect("PATH should be set in cli mode");
            assert!(
                path.ends_with(s.dir.join("bin").to_string_lossy().as_ref()),
                "{name}: PATH={path}"
            );
            if name == "claude" {
                assert!(
                    args.iter().any(|a| a == "--safe-mode"),
                    "expected --safe-mode: {args:?}"
                );
                assert!(
                    !args.iter().any(|a| a == "--mcp-config"),
                    "cli mode must not mount MCP: {args:?}"
                );
                assert!(
                    args.iter().any(|a| a == "Agent"),
                    "cli mode should deny Agent: {args:?}"
                );
                assert!(
                    args.iter().any(|a| a == "NotebookEdit") && args.iter().any(|a| a == "Monitor"),
                    "cli mode should deny dead schemas: {args:?}"
                );
                let pos = args
                    .iter()
                    .position(|a| a == "--append-system-prompt-file")
                    .expect("expected --append-system-prompt-file");
                let text = fs::read_to_string(&args[pos + 1]).unwrap();
                assert!(
                    text.contains("Batch independent reads/searches."),
                    "hint missing: {text}"
                );
                assert!(
                    !text.contains("[Repo layout:"),
                    "repo layout must not enter cached system prompt: {text}"
                );
                let input = prepared.input.as_deref().unwrap_or_default();
                assert!(
                    input.contains("[Repo layout:"),
                    "Turn-1 Claude message should carry repo orientation: {input}"
                );
            } else {
                assert!(
                    !args.iter().any(|a| a.contains("mcp_servers.ringo_work")),
                    "cli mode must not mount MCP: {args:?}"
                );
                assert!(
                    args.iter().any(|a| a == "agents.enabled=false"),
                    "cli mode should disable Codex subagents: {args:?}"
                );
                let input = prepared.input.as_deref().unwrap_or_default();
                assert!(
                    input.contains("Batch independent reads/searches."),
                    "Codex hint missing: {input}"
                );
                let turn_str = prepared.turn.as_ref().map(|v| v.to_string()).unwrap_or_default();
                assert!(
                    turn_str.contains("[Repo layout:"),
                    "Turn-1 Codex turn/start should carry repo orientation: {turn_str}"
                );
            }
        }
    }

    #[test]
    fn cli_mode_skips_repo_orientation_on_resume_and_slash_commands() {
        let mut s = record_session();
        (s.native_cli, s.mode) = (true, Mode::Auto);
        let agent = Agent::from_name("claude").unwrap();
        let id = s.new_job(Kind::Agent { agent, write: false }, "follow up").unwrap();
        let dir = s.dir.join("job-resume");
        fs::create_dir_all(&dir).unwrap();
        let cwd = s.repo.clone();
        fs::write(cwd.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();

        let resumed = s
            .prepare_agent_command(agent_command::CommandRequest {
                agent,
                id,
                write: false,
                edits: true,
                connectors: false,
                prompt: "follow up",
                cwd: &cwd,
                dir: &dir,
                resume: Some("sess-123"),
                chosen_model: None,
                sent: "follow up".into(),
                content: serde_json::json!("follow up"),
                own: None,
                own_model: None,
                own_tools: None,
                ws_ctx: None,
                ws_in_prefix: false,
                raw_owner_turn: true,
                servers: &[],
                key: None,
            })
            .unwrap();
        assert!(
            !resumed.input.as_deref().unwrap_or_default().contains("[Repo layout:"),
            "resumed turn must not inject repo layout"
        );

        let slash = s
            .prepare_agent_command(agent_command::CommandRequest {
                agent,
                id,
                write: false,
                edits: true,
                connectors: false,
                prompt: "/compact",
                cwd: &cwd,
                dir: &dir,
                resume: None,
                chosen_model: None,
                sent: "/compact".into(),
                content: serde_json::json!("/compact"),
                own: None,
                own_model: None,
                own_tools: None,
                ws_ctx: None,
                ws_in_prefix: false,
                raw_owner_turn: true,
                servers: &[],
                key: None,
            })
            .unwrap();
        assert!(
            !slash.input.as_deref().unwrap_or_default().contains("[Repo layout:"),
            "slash command must not inject repo layout"
        );
    }

    #[test]
    fn a_command_under_codex_gets_the_owners_environment_and_secrets_only_with_full_access() {
        let plain = [
            ("SSH_AUTH_SOCK", "/tmp/a"),
            ("PROXY", "http://proxy:80/a:b@c"),
            ("OLDPWD", "/w"),
        ];
        let secret = [
            ("GH_TOKEN", "x"),
            ("npm_token", "x"),
            ("PGPASSWORD", "x"),
            ("MYSQL_PWD", "x"),
            ("DB_URL", "postgres://me:pw@db/app"),
        ];
        let env = |full: bool| {
            let all = plain.into_iter().chain(secret).chain([("OPENAI_API_KEY", "x")]);
            command_env(all.map(|(n, v)| (n.to_string(), v.to_string())), full)
        };
        assert_eq!(env(false), ["OLDPWD", "PROXY", "RINGO_CHILD", "SSH_AUTH_SOCK"]);
        assert_eq!(
            env(true).len(),
            4 + secret.len(),
            "all but the API key: {:?}",
            env(true)
        );
    }

    #[test]
    fn withheld_blocks_loader_shell_and_ringo_injection_vars() {
        for var in [
            "DYLD_INSERT_LIBRARIES",
            "DYLD_LIBRARY_PATH",
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
            "BASH_ENV",
            "ENV",
            "ZDOTDIR",
            "PYTHONSTARTUP",
            "RUBYOPT",
            "PERL5OPT",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_COUNT",
            "RINGO_PROGRAM",
            "RINGO_LOCAL_ALLOW_REMOTE",
            "custom_api_key",
            "custom_auth_token",
        ] {
            assert!(withheld(var), "expected {var} to be withheld");
        }
        assert!(!withheld("PATH"));
        assert!(!withheld("SSH_AUTH_SOCK"));
        assert!(!withheld("NODE_OPTIONS"));
        assert!(!withheld("PYTHONPATH"));
        assert!(!withheld("GIT_SSH_COMMAND"));
    }

    #[test]
    fn agent_env_forces_vendor_autoupdate_and_telemetry_kill_switches() {
        let mut cmd = Command::new("true");
        agent_env(&mut cmd);
        let envs: std::collections::HashMap<_, _> = cmd
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_string_lossy().into_owned(), v?.to_string_lossy().into_owned())))
            .collect();
        assert_eq!(envs.get("DISABLE_AUTOUPDATER").map(String::as_str), Some("1"));
        assert_eq!(
            envs.get("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC").map(String::as_str),
            Some("1")
        );
        assert_eq!(envs.get("DISABLE_TELEMETRY").map(String::as_str), Some("1"));
        assert_eq!(envs.get("DO_NOT_TRACK").map(String::as_str), Some("1"));
    }

    #[cfg(unix)]
    #[test]
    fn private_dir_rejects_symlinks() {
        let base = std::env::temp_dir().join(format!("ringo-privdir-{}", std::process::id()));
        let target = base.join("real");
        let link = base.join("link");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(private_dir(&link).is_err());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn the_local_worker_hears_the_sessions_real_mode_and_the_owners_ask_rules() {
        let mut s = record_session();
        let ollama = Agent::from_name("ollama").unwrap();
        s.always_ask.push("Bash(make deploy:*)".into());
        let own = s
            .always_ask
            .iter()
            .filter(|r| !ALWAYS_ASK.contains(&r.as_str()))
            .count();
        let dir = s.dir.clone();
        s.new_job(
            Kind::Agent {
                agent: ollama,
                write: false,
            },
            "x",
        )
        .unwrap();
        let mut args = |mode: Mode, edits: bool| -> Vec<String> {
            s.mode = mode;
            let prepared = s
                .prepare_agent_command(agent_command::CommandRequest {
                    agent: ollama,
                    id: 1,
                    write: false,
                    edits,
                    connectors: false,
                    prompt: "x",
                    cwd: &dir,
                    dir: &dir,
                    resume: None,
                    chosen_model: None,
                    sent: "x".into(),
                    content: serde_json::Value::Null,
                    own: None,
                    own_model: None,
                    own_tools: None,
                    ws_ctx: None,
                    ws_in_prefix: false,
                    raw_owner_turn: edits,
                    servers: &[],
                    key: None,
                })
                .unwrap();
            prepared
                .cmd
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        // only a turn of the owner's own words lets the worker read the files it names
        assert!(args(Mode::Auto, true).contains(&"--raw-user-prompt".to_string()));
        assert!(!args(Mode::Read, false).contains(&"--raw-user-prompt".to_string()));
        assert!(raw_owner_turn(true, false, None, "read a.py", "read a.py"));
        assert!(
            !raw_owner_turn(false, false, None, "read a.py", "read a.py"),
            "not typed by the owner"
        );
        assert!(
            !raw_owner_turn(true, true, None, "read a.py", "read a.py"),
            "an edit turn"
        );
        assert!(
            !raw_owner_turn(true, false, Some("s1"), "read a.py", "read a.py"),
            "a resumed thread"
        );
        assert!(
            !raw_owner_turn(true, false, None, "<record>…</record>\nread a.py", "read a.py"),
            "wrapped"
        );
        let mode_of = |args: &[String]| args[args.iter().position(|a| a == "--mode").unwrap() + 1].clone();
        assert_eq!(mode_of(&args(Mode::Read, false)), "read");
        assert_eq!(
            mode_of(&args(Mode::Full, true)),
            "auto",
            "its commands do not pass through Ringo"
        );
        // ask mode is no longer sent as auto: the worker runs no command there (local_agent::parse_args)
        assert_eq!(mode_of(&args(Mode::Ask, true)), "ask");
        let auto = args(Mode::Auto, true);
        assert_eq!(mode_of(&auto), "auto");
        // the owner's own rule goes along; ALWAYS_ASK the worker knows itself
        assert_eq!(auto.iter().filter(|a| *a == "--ask-rule").count(), own, "{auto:?}");
        assert!(
            auto.windows(2).any(|w| w == ["--ask-rule", "Bash(make deploy:*)"]),
            "{auto:?}"
        );
        let log = &s.jobs[0].log;
        assert!(
            log.len() == 1 && log[0].contains("full mode does not reach @ollama"),
            "{log:?}"
        );
    }

    #[test]
    fn a_launch_refused_before_its_handoff_drops_the_owner_words() {
        let mut s = record_session();
        let agent = Agent::from_name("claude").unwrap();
        s.owner_words = Some("Never push to main without review.".into());
        let refused = s.launch_agent_with_model(agent, false, "Never push to main without review.", Some("no such"));
        assert!(refused.is_err());
        assert!(
            s.owner_words.is_none(),
            "a later launch (an agent's ask) must not carry them"
        );
        assert_eq!(owner_rules(&s), (vec![], vec![]));
    }

    #[test]
    fn what_is_still_at_work_tells_the_first_request_and_the_latest_steered_line() {
        let mut s = record_session();
        let (codex, claude) = (Agent::from_name("codex").unwrap(), Agent::from_name("claude").unwrap());
        let id = record_turn(&mut s, "first");
        s.jobs[id - 1].status = Status::Running;
        let new = record_turn(&mut s, "x");
        s.jobs[new - 1].status = Status::Done;
        let told = |s: &Session| s.in_flight(new, claude).unwrap();
        // no steered line: as it was
        assert!(told(&s).contains("#1 codex, asked: \"first\"\n"), "{}", told(&s));
        s.jobs[id - 1].title_full = "first\n\nthen, while it worked: second\n\nthen, while it worked: third".into();
        let line = told(&s);
        assert!(
            line.contains("#1 codex, asked: \"first\"; the owner's latest line while it worked: \"third\" (1 earlier line left out)\n"),
            "{line}"
        );
        s.jobs[id - 1].title_full = "first\n\nthen, while it worked: second".into();
        let line = told(&s);
        assert!(
            line.contains("while it worked: \"second\"\n") && !line.contains("earlier"),
            "{line}"
        );
        // a long request and a multibyte line are cut on a character, at a space when one is near
        s.jobs[id - 1].title_full = format!(
            "{} END\n\nthen, while it worked: {}",
            "word ".repeat(80),
            "界".repeat(300)
        );
        let line = told(&s);
        assert!(line.contains("word…\""), "{line}");
        assert!(line.contains(&format!("\"{}…\"", "界".repeat(200))), "{line}");
        assert!(!line.contains("END"));
        // no steered line and a 300-character cap, with no look for a space
        s.jobs[id - 1].title_full = "界".repeat(400);
        assert!(told(&s).contains(&format!("\"{}…\"", "界".repeat(300))));
        let _ = codex;
    }

    #[test]
    fn an_agents_private_files_and_ringos_state_are_not_files_read() {
        let (mut s, agent) = ctx_session("codex", 0);
        let id = ctx_turn(&mut s, agent, Status::Running, 0);
        let (repo, home, codex_home, root) = (s.repo.clone(), s.home.clone(), s.codex_home.clone(), s.root.clone());
        let send = |s: &Session, path: PathBuf| {
            s.tx.send(Event::Note(id, Note::Read(path.to_string_lossy().into_owned())))
                .unwrap()
        };
        send(&s, home.join(".claude/projects/x/session.jsonl"));
        send(&s, codex_home.join("sessions/2026/rollout.jsonl"));
        send(&s, root.join("usage.jsonl"));
        send(&s, repo.join("src/a.rs"));
        send(&s, "/tmp/notes.txt".into());
        s.pump();
        assert_eq!(
            s.jobs[id - 1].read,
            [
                "src/a.rs".to_string().replace('/', std::path::MAIN_SEPARATOR_STR),
                "/tmp/notes.txt".to_string()
            ]
        );
    }

    #[test]
    fn home_folder_hides_private_reads_and_write_worktree_keeps_project_reads() {
        let (mut s, agent) = ctx_session("codex", 0);
        let home = s.repo.clone();
        s.home = home.clone();
        s.root = home.join(".local/share/ringo");
        s.codex_home = home.join(".codex");
        let read_turn = ctx_turn(&mut s, agent, Status::Running, 0);
        let write_turn = ctx_turn(&mut s, agent, Status::Running, 0);
        let worktree = s.root.join("shell/session/jobs/4/wt");
        s.jobs[write_turn - 1].worktree = Some(worktree.clone());
        let send = |id, path: &Path| {
            s.tx.send(Event::Note(id, Note::Read(path.to_string_lossy().into_owned())))
                .unwrap();
        };
        for path in [
            ".claude/projects/project/session.jsonl",
            ".codex/sessions/session.jsonl",
            ".local/share/ringo/usage.jsonl",
            "notes.md",
        ] {
            send(read_turn, Path::new(path));
        }
        send(write_turn, &worktree.join("project.md"));
        send(write_turn, &s.root.join("usage.jsonl"));
        s.pump();
        assert_eq!(s.jobs[read_turn - 1].read, ["notes.md"]);
        assert_eq!(s.jobs[write_turn - 1].read, ["project.md"]);
    }

    #[test]
    fn a_restart_excerpt_pins_the_whole_opening_message_and_resumes_at_a_turn() {
        let opening = "#1 · the owner to codex: line one\nline two\nline three\ncodex: reply\n";
        let turns: String = (2..400)
            .map(|n| {
                format!("#{n} · the owner to codex: ask {n}\ncodex: said {n}\nsteps (2 in all): a | b\nchanged: f.rs\n")
            })
            .collect();
        let record = format!("{opening}{turns}");
        let room = 3_000;
        let kept = conversation_record::carried_excerpt(&record, room);
        assert!(kept.len() <= room, "{} bytes", kept.len());
        assert!(
            kept.starts_with("#1 · the owner to codex: line one\nline two\nline three\n"),
            "{kept}"
        );
        let marker = "(the rest of that turn, and the turns after it up to the ones below, are cut here; the whole record has them)\n";
        let after = kept.split_once(marker).expect("its own marker").1;
        assert!(starts_turn(after), "{after}");
        assert!(after.contains("ask 399"));
        // with the reply inside the opening and no later turn header in the tail, it falls back to a line
        assert_eq!(conversation_record::carried_excerpt("short", 100), "short");
    }

    #[test]
    fn a_cut_record_resumes_at_a_turn_header_a_separator_or_a_pointer() {
        let record = "(old notice)\n#1 · the owner to codex: a\ncodex: x\nsteps (3 in all): s1 | s2 | s3\nchanged: f.rs\n\
             #2 · the owner to codex: b\ncodex: y\nsteps (3 in all): t1 | t2 | t3\n\n\
             (Ringo restarted here; the turns since are numbered from #1 again)\n\n#1 · the owner to claude: c\nclaude: z\n";
        let marker = "(the earliest turns before the restart are cut)\n";
        // from a room that holds the newest turn's header, a tail opens on a turn
        for room in marker.len() + 40..record.len() {
            let kept = newest(record, room);
            assert!(kept.len() <= room);
            if let Some(rest) = kept.strip_prefix(marker) {
                assert!(rest.is_empty() || starts_turn(rest), "room {room}: {rest:?}");
            }
        }
        assert!(starts_turn("(these turns uncut: /x/record-codex.md)") && !starts_turn("steps (1 in all): a"));
        assert!(starts_turn("#12 · claude asked codex (relayed by Ringo): q") && !starts_turn("# not a turn"));
    }

    #[test]
    fn a_cut_restart_excerpt_keeps_recent_reply_text_before_the_archive_pointer() {
        let pointer = "(these turns uncut: /tmp/record-claude.md)";
        let record = format!(
            "#1 · the owner to claude: Preserve this goal\nclaude: acknowledged\n\
             #2 · the owner to claude: Latest request\nclaude: {}\nLATEST REPLY DETAIL\n{pointer}",
            "line of reply\n".repeat(200)
        );
        let kept = conversation_record::carried_excerpt(&record, 300);
        assert!(kept.len() <= 300);
        assert!(kept.contains("Preserve this goal"), "{kept}");
        assert!(kept.contains("LATEST REPLY DETAIL"), "{kept}");
        assert!(kept.ends_with(pointer), "{kept}");

        let one_line = format!("claude: {} LAST DETAIL\n{pointer}", "界".repeat(200));
        let marker = "(the earliest turns before the restart are cut)\n";
        let kept = newest(&one_line, marker.len() + pointer.len() + 48);
        assert!(kept.contains("LAST DETAIL"), "{kept}");
        assert!(kept.ends_with(pointer), "{kept}");
    }

    #[test]
    fn a_cap_of_zero_is_the_lean_record_exactly() {
        let mut s = record_session();
        let agent = Agent::from_name("codex").unwrap();
        reply_turns(
            &mut s,
            &[
                two_paragraphs("a", 800),
                two_paragraphs("b", 800),
                two_paragraphs("c", 800),
            ],
        );
        let turns = s.lane(agent, 4);
        let (lean, whole) = s.record(&turns);
        assert_eq!(s.record_with(&turns, 0), (lean.clone(), whole.clone()));
        // today's lean form, written out: older replies keep their first paragraph, the newest is whole
        let expected = format!(
            "#1 · the owner to codex: task-1\ncodex: a first paragraph.\n\n\
                                #2 · the owner to codex: task-2\ncodex: b first paragraph.\n\n\
                                #3 · the owner to codex: task-3\ncodex: {}\n",
            two_paragraphs("c", 800)
        );
        assert_eq!(lean, expected);
        assert!(!lean.contains("a-LAST-PARAGRAPH") && whole.contains("a-LAST-PARAGRAPH"));
        assert_eq!(s.fresh_record(agent, &turns, 0), (lean, whole));
    }

    #[test]
    fn a_cap_gives_older_replies_their_whole_form_newest_first_while_it_fits() {
        let mut s = record_session();
        let agent = Agent::from_name("codex").unwrap();
        // turn 2 has a long second paragraph, turn 1 a short one, turn 3 is the newest (whole already)
        reply_turns(
            &mut s,
            &[
                two_paragraphs("a", 300),
                two_paragraphs("b", 2_000),
                two_paragraphs("c", 10),
            ],
        );
        let turns = s.lane(agent, 4);
        let (lean, whole) = s.record(&turns);
        let (rich, rich_whole) = s.record_with(&turns, 1_000_000);
        assert!(
            rich.contains("a-LAST-PARAGRAPH") && rich.contains("b-LAST-PARAGRAPH") && rich.contains("c-LAST-PARAGRAPH"),
            "{rich}"
        );
        assert_eq!(rich_whole, whole, "the whole record does not depend on the cap");
        // the order of the turns and the newest turn are as they were
        assert!(rich.starts_with("#1 · ") && rich.find("#2 · ") < rich.find("#3 · "));
        assert!(rich.ends_with(lean.rsplit_once("#3 · ").unwrap().1), "{rich}");
        // a cap that has room for the short upgrade only: the newest brief turn (#2) does not fit, #1 does
        let cap = lean.len() + 400;
        let small = s.record_with(&turns, cap).0;
        assert!(
            small.contains("a-LAST-PARAGRAPH") && !small.contains("b-LAST-PARAGRAPH"),
            "{small}"
        );
        assert!(small.len() <= cap && small.len() > lean.len());
        // room for the long one, not both: the newest that fits is upgraded, the older stays brief
        let cap = lean.len() + 2_100;
        let small = s.record_with(&turns, cap).0;
        assert!(
            small.contains("b-LAST-PARAGRAPH") && !small.contains("a-LAST-PARAGRAPH"),
            "{small}"
        );
        assert!(small.len() <= cap);
        // a cap the lean record already fills adds nothing
        assert_eq!(s.record_with(&turns, lean.len()).0, lean);
        assert_eq!(s.record_with(&turns, lean.len() / 2).0, lean);
    }

    #[test]
    fn the_rich_tier_never_passes_the_inline_budget_and_keeps_the_diff_and_the_files_read() {
        let mut s = record_session();
        let agent = Agent::from_name("codex").unwrap();
        fs::write(s.repo.join("big.txt"), "old\n").unwrap();
        git(&s.repo, &["add", "-A"]).unwrap();
        let before = git(&s.repo, &["write-tree"]).unwrap();
        fs::write(
            s.repo.join("big.txt"),
            format!("{}\nEND-OF-DIFF\n", "diff-line\n".repeat(3_000)),
        )
        .unwrap();
        git(&s.repo, &["add", "-A"]).unwrap();
        let after = git(&s.repo, &["write-tree"]).unwrap();
        // a few turns that fit lean but not all whole, with replies near their 6000-character form
        let replies: Vec<String> = (0..30).map(|n| two_paragraphs(&format!("t{n}"), 5_000)).collect();
        reply_turns(&mut s, &replies);
        s.jobs[0].before = Some(before);
        s.jobs[29].after = Some(after);
        s.jobs[0].changed = vec!["big.txt".into()];
        s.jobs[5].read = vec!["src/a.rs".into(), "big.txt".into()];
        let turns = s.lane(agent, 31);
        let lean = s.record(&turns).0;
        for cap in [0, 1_000, 20_000, 40_000, RECORD_BYTES - 128, RECORD_BYTES, usize::MAX] {
            let rich = s.record_with(&turns, cap).0;
            assert!(
                rich.len() <= RECORD_BYTES && rich.len() >= lean.len(),
                "cap {cap}: {} bytes",
                rich.len()
            );
            assert!(
                rich.len() <= lean.len().max(cap.min(RECORD_BYTES - 128)),
                "cap {cap}: {} bytes",
                rich.len()
            );
            assert!(
                rich.contains("diff-line") && rich.contains("The change these turns made, as git shows it:"),
                "cap {cap}"
            );
            assert!(
                rich.contains(
                    "files read (newest first; re-open what you need, they may have changed since): src/a.rs\n"
                ),
                "cap {cap}"
            );
            assert!(
                rich.find("files read (") < rich.find("The change these turns made"),
                "the line comes before the diff"
            );
            assert!(rich.contains("#30 · "), "cap {cap}: the newest turn stays");
        }
        let rich = s.record_with(&turns, usize::MAX).0;
        assert!(rich.matches("-LAST-PARAGRAPH").count() > lean.matches("-LAST-PARAGRAPH").count());
    }

    #[test]
    fn the_cap_follows_the_cost_models_saving() {
        assert_eq!(record_cap(48_000, Some(13_000)), 4 * 13_125);
        assert_eq!(
            record_cap(48_000, None),
            4 * 9_000,
            "an unknown base is half the conversation"
        );
        assert_eq!(record_cap(10_000, Some(13_000)), 0, "no saving, no detail");
        assert_eq!(record_cap(0, None), 0);
        // half of the 0.75 x (fills - base) tokens a fresh start saves, in bytes
        let (fills, base) = (60_000u64, 13_000u64);
        assert!(record_cap(fills, Some(base)) as u64 / 4 * 2 <= (fills - base) * 3 / 4);
    }

    #[test]
    fn a_fresh_start_of_a_thread_in_use_carries_the_older_replies_whole_as_the_cap_allows() {
        for (mode, fills, base) in [
            (context_policy::Mode::Static, HANDOFF_AT + 6_000, None),
            (context_policy::Mode::Adaptive, 56_000, Some(13_000)),
        ] {
            let (mut s, agent) = ctx_session("codex", fills);
            s.context_mode = mode;
            if let Some(base) = base {
                s.bases.insert(agent, VecDeque::from([base]));
            }
            fs::write(s.jobs[0].dir.join("reply.md"), two_paragraphs("old", 2_000)).unwrap();
            ctx_turn(&mut s, agent, Status::Done, 5);
            s.jobs[0].read = vec!["src/old.rs".into()];
            let id = s
                .new_job(Kind::Agent { agent, write: false }, "fix the failing tests")
                .unwrap();
            let mut resume = s.threads.get(&agent).cloned();
            let (text, note, _) = s.handoff(id, agent, &mut resume, "fix the failing tests").unwrap();
            assert!(
                resume.is_none() && note.starts_with("handoff: codex starts fresh"),
                "{mode:?}: {note}"
            );
            assert!(
                text.contains("old-LAST-PARAGRAPH"),
                "{mode:?}: the older reply is whole: {text}"
            );
            assert!(
                text.contains("files read (newest first;") && text.contains("src/old.rs"),
                "{mode:?}: {text}"
            );
            // a cap of 0 (a brand-new conversation) gets the lean record
            let (mut s, agent) = ctx_session("codex", fills);
            fs::write(s.jobs[0].dir.join("reply.md"), two_paragraphs("old", 2_000)).unwrap();
            ctx_turn(&mut s, agent, Status::Done, 5);
            s.threads.remove(&agent);
            let id = s
                .new_job(Kind::Agent { agent, write: false }, "fix the failing tests")
                .unwrap();
            let mut resume = None;
            let text = s.handoff(id, agent, &mut resume, "fix the failing tests").unwrap().0;
            assert!(
                text.contains("old first paragraph.") && !text.contains("old-LAST-PARAGRAPH"),
                "{mode:?}: {text}"
            );
        }
        // a restart hands on the lean record and where the uncut one is (Ringo review: a rich one would cost the
        // next shell's oldest carried turns their room)
        let (mut s, agent) = ctx_session("codex", 50_000);
        fs::write(s.jobs[0].dir.join("reply.md"), two_paragraphs("old", 2_000)).unwrap();
        ctx_turn(&mut s, agent, Status::Done, 5);
        let records = s.carry_record();
        assert!(
            records.iter().any(|(name, fills, record)| name == "codex"
                && *fills == 50_000
                && record.contains("old first paragraph.")
                && !record.contains("old-LAST-PARAGRAPH")
                && record.contains("(these turns uncut: ")),
            "{records:?}"
        );
    }

    #[test]
    fn a_rich_record_never_undoes_the_fresh_start_the_lean_one_decided() {
        // Review finding: a record filled to the cap, plus the text around it, read as over half the saving, so the
        // cost model kept a conversation the lean record would have replaced. Now the decision is on the lean record
        // and the detail is added after it, within the cap less the text around the record.
        // On a small saving, warm, the per-call bar binds too (Ringo review): the saving must stay >= 6.4k a call.
        let base = 13_000u64;
        for fills in [48_000u64, 29_000] {
            let (mut s, agent) = ctx_session("codex", fills);
            s.context_mode = context_policy::Mode::Adaptive;
            s.bases.insert(agent, VecDeque::from([base]));
            for n in 0..30 {
                let id = ctx_turn(&mut s, agent, Status::Done, 5);
                fs::write(
                    s.jobs[id - 1].dir.join("reply.md"),
                    two_paragraphs(&format!("t{n}"), 3_000),
                )
                .unwrap();
            }
            let id = s
                .new_job(Kind::Agent { agent, write: false }, "fix the failing tests")
                .unwrap();
            let mut resume = s.threads.get(&agent).cloned();
            let (text, note, _) = s.handoff(id, agent, &mut resume, "fix the failing tests").unwrap();
            let log: Vec<String> = s.jobs[id - 1].log.iter().cloned().collect();
            assert!(
                resume.is_none() && note.starts_with("handoff: codex starts fresh"),
                "{note} {log:?}"
            );
            assert!(log.iter().any(|l| l.starts_with("ctx codex: fresh")), "{log:?}");
            assert!(text.contains("t29-LAST-PARAGRAPH"), "the newest older reply is whole");
            assert!(
                !text.contains("t0-LAST-PARAGRAPH"),
                "the cap stops the detail before the oldest"
            );
            // everything sent but the owner's message stays within the cap, so the decision holds on the rich size too
            let sent = text.len() - "The owner's new message:\nfix the failing tests".len();
            assert!(
                sent <= record_cap(fills, Some(base)),
                "{sent} bytes over {}",
                record_cap(fills, Some(base))
            );
            let room = context_policy::record_room(fills, base, false, context_policy::Price::TOKENS);
            assert!(
                sent as u64 / 4 <= room,
                "fills {fills}: {} tokens over a room of {room}",
                sent / 4
            );
            let rich = context_policy::Signals {
                fills,
                base: Some(base),
                record: Some(sent as u64 / 4),
                idle_s: Some(0),
                ttl_s: context_policy::CODEX_TTL_S,
                price: context_policy::Price::TOKENS,
                previous_ended_badly: false,
                continuation: false,
                fresh_last_turn: false,
            };
            assert_eq!(
                context_policy::decide(&rich, 48_000).action,
                context_policy::Action::Fresh,
                "fills {fills}: the text sent is fresh by the same rule"
            );
        }
    }

    #[test]
    fn a_record_is_cut_by_what_it_leaves_out_not_by_its_files_read_lines() {
        // Ringo reviews: the files-read line (inline) and the per-turn read lines (whole) made every record look cut,
        // so a complete one carried the pointer and agy would read the same turns again; matching line texts instead
        // missed a dropped files-read line, a carried record's own line, and reply lines that begin "read: ".
        let mut s = record_session();
        let agent = Agent::from_name("codex").unwrap();
        reply_turns(&mut s, &["one".into(), "two".into()]);
        s.jobs[0].read = vec!["a.rs".into()];
        s.jobs[1].read = vec!["b.rs".into()];
        let turns = s.lane(agent, 3);
        let (inline, whole, complete) = s.record_full(&turns, 0);
        assert!(inline.contains(READ_LINE_PREFIX) && whole.contains("read: a.rs"));
        assert!(complete, "{inline}\n---\n{whole}");
        // with the change shown after the files read, too
        fs::write(s.repo.join("x.txt"), "old\n").unwrap();
        git(&s.repo, &["add", "-A"]).unwrap();
        let before = git(&s.repo, &["write-tree"]).unwrap();
        fs::write(s.repo.join("x.txt"), "new\n").unwrap();
        git(&s.repo, &["add", "-A"]).unwrap();
        let after = git(&s.repo, &["write-tree"]).unwrap();
        (s.jobs[1].before, s.jobs[1].after, s.jobs[1].changed) = (Some(before), Some(after), vec!["x.txt".into()]);
        let (inline, _, complete) = s.record_full(&s.lane(agent, 3), 0);
        assert!(inline.contains("The change these turns made") && inline.contains(READ_LINE_PREFIX) && complete);
        // a record carried over a restart, its own files-read line and all, is complete when nothing new is cut
        s.before.insert(agent, inline.clone());
        let (_, _, complete) = s.fresh_record_full(agent, &s.lane(agent, 3), 0);
        assert!(complete, "the carried record's files-read line is no cut");
        s.before.remove(&agent);
        // a cut files-read line is a cut
        s.jobs[0].read = (0..100).map(|n| format!("f{n}.rs")).collect();
        assert!(!s.record_full(&s.lane(agent, 3), 0).2);
        s.jobs[0].read = vec!["a.rs".into()];
        // so is a brief older reply, even one whose cut paragraph begins "read: "
        fs::write(
            s.jobs[0].dir.join("reply.md"),
            "Done.\n\nread: the config first, then the rest",
        )
        .unwrap();
        assert!(!s.record_full(&s.lane(agent, 3), 0).2);
        // Ringo review 3: a newest turn whose every step is shown is whole, failed step in the middle or not
        fs::write(s.jobs[0].dir.join("reply.md"), "one").unwrap();
        s.jobs[1].steps = vec![
            "$ cargo build".into(),
            format!("{}$ cargo test · exit 101", parse::FAILED),
            "$ cargo test".into(),
        ];
        let (inline, _, complete) = s.record_full(&s.lane(agent, 3), 0);
        assert!(
            complete
                && inline.contains(&format!(
                    "$ cargo build | {}$ cargo test · exit 101 | $ cargo test",
                    parse::FAILED
                )),
            "{inline}"
        );
        // and a file read past the 20 an edited line names is told as read (and must be, for the record to be whole)
        s.jobs[1].steps.clear();
        (s.jobs[1].before, s.jobs[1].after, s.jobs[1].changed) = (None, None, Vec::new());
        s.jobs[1].touched = (1..=25).map(|n| format!("f{n:02}.rs")).collect();
        s.jobs[1].read = (21..=25)
            .map(|n| format!("f{n:02}.rs"))
            .chain(["f01.rs".to_string()])
            .collect();
        let (inline, _, complete) = s.record_full(&s.lane(agent, 3), 0);
        let line = inline.lines().find(|l| l.starts_with(READ_LINE_PREFIX)).unwrap();
        assert!(
            line.contains("f25.rs") && line.contains("f21.rs") && !line.contains("f01.rs"),
            "{line}"
        );
        assert!(
            complete,
            "every file read is named, on the edited line or the files-read line"
        );
        s.jobs[1].touched.clear();
        s.jobs[1].read = vec!["b.rs".into()];
        // and a files-read line left out for lack of room
        let long = format!("src/{}.rs", "d".repeat(200));
        let mut seen_dropped = false;
        let mut s = record_session(); // one session: many made at once can run out of folder names
        reply_turns(&mut s, &vec![String::new(); 10]);
        for j in s.jobs.iter_mut() {
            j.talk = true;
            j.read = vec![long.clone()];
        }
        for k in (5_850..5_990).step_by(3) {
            for j in &s.jobs {
                fs::write(j.dir.join("reply.md"), "x".repeat(k)).unwrap();
            }
            let (inline, _, complete) = s.record_full(&s.lane(agent, 11), 0);
            // a turn left out ends the scan (turn #1 stays in the record, pinned, so it no longer says so)
            if inline.contains("earlier turns, are in the whole record") || inline.contains("(the rest of #1 is") {
                break;
            }
            if !inline.contains(READ_LINE_PREFIX) {
                seen_dropped = true;
                assert!(!complete, "{k}: a dropped files-read line is a cut");
            } else {
                assert!(complete, "{k}");
            }
        }
        assert!(seen_dropped);
    }

    #[test]
    fn a_rich_record_keeps_every_turn_from_before_a_restart_the_lean_one_kept() {
        // Review finding: the rich tier took the room the turns before a /restart had (the owner's earlier words).
        let mut s = record_session();
        let agent = Agent::from_name("codex").unwrap();
        let replies: Vec<String> = (0..20).map(|n| two_paragraphs(&format!("r{n}"), 3_000)).collect();
        reply_turns(&mut s, &replies);
        s.before.insert(
            agent,
            (0..3_000).map(|n| format!("PRE-RESTART owner line {n}\n")).collect(),
        );
        let turns = s.lane(agent, 21);
        let count = |text: &str| text.matches("PRE-RESTART").count();
        let (lean, _) = s.fresh_record(agent, &turns, 0);
        for cap in [record_cap(50_000, None), record_cap(100_000, Some(13_000)), usize::MAX] {
            let (rich, _) = s.fresh_record(agent, &turns, cap);
            assert_eq!(count(&rich), count(&lean), "cap {cap}");
            assert!(rich.len() <= RECORD_BYTES, "cap {cap}: {} bytes", rich.len());
        }
        assert!(count(&lean) > 0);
        // with room to spare after the carried turns, the detail is still added
        s.before.insert(agent, "PRE-RESTART a short earlier turn\n".into());
        let turns = s.lane(agent, 21);
        let (rich, _) = s.fresh_record(agent, &turns, record_cap(100_000, Some(13_000)));
        assert!(count(&rich) == 1 && rich.contains("r18-LAST-PARAGRAPH"), "{rich}");
    }

    #[test]
    fn a_second_account_is_the_owners_to_choose_and_gets_no_work_by_itself() {
        let root = std::env::temp_dir().join(format!("ringo-account-{}", std::process::id()));
        let (claude, codex) = (Agent::from_name("claude").unwrap(), Agent::from_name("codex").unwrap());
        let name = format!("claude-work-{}", std::process::id());
        let work = add_account(&root, claude, &name).unwrap();
        let folder = work.spec().account.clone().unwrap();
        assert!(folder.is_dir() && folder.starts_with(std::path::absolute(&root).unwrap()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&folder).unwrap().permissions().mode() & 0o777, 0o700);
        }
        assert_eq!(
            credential_home(work.spec()),
            Some(("Anthropic", folder.display().to_string()))
        );
        assert!(
            read_agents_file(&root)["agents"].is_null(),
            "it is not among the agents set up"
        );
        // no other agent asks it, it asks none, and it is not where work goes when a limit runs out
        let mut s = record_session();
        s.peers = vec![claude, codex, work];
        for agent in s.peers.clone() {
            let there = std::env::current_exe().expect("a program that exists");
            s.programs.insert(agent, there);
        }
        assert_eq!(s.askable(claude), [codex]);
        assert!(!s.askable(claude).contains(&work) && !s.askable(codex).contains(&work));
        assert!(s.askable(work).is_empty());
        for (limited, others) in [(claude, [work, codex]), (codex, [work, claude])] {
            let next = receipt_routing::next_best_after_limit(&[], &others, limited, &[], None);
            assert_eq!(next.map(|n| n.0), Some(others[1]));
        }
        assert!(receipt_routing::next_best_after_limit(&[], &[claude, codex], work, &[], None).is_none());
        // an account that does not say what it is stays refused, and so does another name or program
        let hidden =
            serde_json::json!({"name": "hidden", "program": "env", "args": ["CLAUDE_CONFIG_DIR=/x", "claude"]});
        assert!(
            add_custom_agent(&root, hidden)
                .unwrap_err()
                .contains("does not pool accounts")
        );
        assert!(add_account(&root, claude, &name).is_err() && add_account(&root, claude, "a b").is_err());
        assert!(add_account(&root, Agent::from_name("agy").unwrap(), "agy-work").is_err());
        assert!(add_account(&root, work, "third").is_err());
        assert!(remove_custom_agent(&root, &name).unwrap() && folder.is_dir());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ultracode_is_scoped_to_its_account_and_keeps_effort_and_permissions() {
        let agent = Agent::from_name("claude").unwrap();
        let mut s = record_session();
        s.effort = Some("medium");
        for (selected, mode, active) in [
            (Some(agent), Mode::Ask, true),
            (None, Mode::Ask, false),
            (Agent::from_name("codex"), Mode::Auto, false),
            (Some(agent), Mode::Read, false),
            (Some(agent), Mode::Full, true),
        ] {
            s.mode = mode;
            s.ultracode = selected;
            for job in &mut s.jobs {
                job.status = Status::Done;
            }
            let id = s.new_job(Kind::Agent { agent, write: false }, "fix bug").unwrap();
            let (cwd, dir) = (s.repo.clone(), s.dir.clone());
            let prepared = s
                .prepare_agent_command(agent_command::CommandRequest {
                    agent,
                    id,
                    write: false,
                    edits: true,
                    connectors: false,
                    prompt: "fix bug",
                    cwd: &cwd,
                    dir: &dir,
                    resume: None,
                    chosen_model: Some("opus"),
                    sent: "fix bug".into(),
                    content: serde_json::json!("fix bug"),
                    own: None,
                    own_model: None,
                    own_tools: None,
                    ws_ctx: None,
                    ws_in_prefix: false,
                    raw_owner_turn: true,
                    servers: &[],
                    key: None,
                })
                .unwrap();
            let args: Vec<_> = prepared.cmd.get_args().map(|a| a.to_string_lossy()).collect();
            let has = |word: &str| args.iter().any(|a| a == word);
            assert_eq!(has("Workflow"), !active);
            assert!(has("CronCreate") && has("SendMessage") && has("RemoteTrigger"));
            assert!(args.windows(2).any(|p| p[0] == "--effort" && p[1] == "medium"));
            let settings = args
                .windows(2)
                .find(|p| p[0] == "--settings")
                .map(|p| serde_json::from_str::<serde_json::Value>(&p[1]).unwrap());
            for key in ["ultracode", "enableWorkflows"] {
                assert_eq!(settings.as_ref().is_some_and(|v| v[key] == true), active, "{key}");
            }
            if mode == Mode::Ask {
                assert!(has("acceptEdits") && has("--permission-prompt-tool"));
            }
        }
    }

    #[test]
    fn a_turn_signs_in_to_its_agents_account_and_agy_runs_the_chosen_model() {
        let folder = std::env::temp_dir().join("accounts").join("turn-work");
        let entry = serde_json::json!({"name": "turn-work", "adapter": "claude", "program": "claude", "read": true,
                                       "account": folder});
        let work = Agent::register(Spec::from_json(&entry, true).unwrap()).unwrap();
        let agy = Agent::from_name("agy").unwrap();
        for (agent, model) in [(work, None), (agy, Some("gemini-helium-high")), (agy, None)] {
            let mut s = record_session();
            s.tier = Tier::Deep;
            let id = s.new_job(Kind::Agent { agent, write: false }, "fix bug").unwrap();
            let (cwd, dir) = (s.repo.clone(), s.dir.clone());
            let prepared = s
                .prepare_agent_command(agent_command::CommandRequest {
                    agent,
                    id,
                    write: false,
                    edits: true,
                    connectors: false,
                    prompt: "fix bug",
                    cwd: &cwd,
                    dir: &dir,
                    resume: None,
                    chosen_model: model,
                    sent: "fix bug".into(),
                    content: serde_json::json!("fix bug"),
                    own: None,
                    own_model: None,
                    own_tools: None,
                    ws_ctx: None,
                    ws_in_prefix: false,
                    raw_owner_turn: true,
                    servers: &[],
                    key: None,
                })
                .unwrap();
            let account = prepared.cmd.get_envs().find(|(k, _)| *k == "CLAUDE_CONFIG_DIR");
            let args: Vec<_> = prepared.cmd.get_args().map(|a| a.to_string_lossy()).collect();
            let has = |word: &str| args.iter().any(|a| a == word);
            assert_eq!(
                account.is_some_and(|(_, v)| v == Some(folder.as_os_str())),
                agent == work
            );
            if agent == agy {
                assert_eq!(
                    (has("--model"), has("gemini-helium-high")),
                    (model.is_some(), model.is_some())
                );
                assert_eq!(has("--effort"), model.is_none(), "agy refuses both");
            }
            s.effort = Some("ultra"); // the provider's own word goes before the tier's, in one that each of them knows
            let asked = [Adapter::Codex, Adapter::Claude, Adapter::Agy].map(|a| s.effort_for(a).unwrap());
            assert_eq!(asked, ["ultra", "max", "high"]);
            s.effort = None;
            assert_eq!(s.effort_for(Adapter::Claude), Some("xhigh"));
        }
    }

    #[test]
    fn agys_models_are_read_from_its_list() {
        let said = "Fetching available models...\ngemini-helium-high\tGemini Helium (High)\n--bad\tNo\n";
        let models = agy_models(said);
        assert_eq!(models.len(), 1);
        assert_eq!(
            (&*models[0].name, &*models[0].what),
            ("gemini-helium-high", "Gemini Helium (High)")
        );
    }

    #[test]
    fn plans_read_as_the_agents_report_them() {
        assert_eq!(iso_secs("2026-11-02T04:30:00.368171+00:00"), Some(1_793_593_800));
        assert_eq!(iso_secs("2026-11-02T00:30:00-04:00"), Some(1_793_593_800));
        assert_eq!(iso_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(iso_secs("soon"), None);
        // Claude Code 2.1.316's get_usage answer (trimmed)
        let claude = serde_json::json!({"subscription_type": "max", "rate_limits": {
            "five_hour": {"utilization": 5, "resets_at": "2026-11-02T04:30:00.368171+00:00"},
            "limits": [{"kind": "session", "group": "session", "percent": 5, "resets_at": "2026-11-02T04:30:00.368171+00:00"},
                       {"kind": "weekly_all", "group": "weekly", "percent": 59, "resets_at": "2026-11-04T13:00:00+00:00"}],
            "extra_usage": {"is_enabled": false}}});
        let plan = claude_plan(&claude);
        assert_eq!(plan.name, "max");
        assert_eq!(
            plan.windows,
            [
                Window {
                    name: "5 hours".into(),
                    percent: 5.0,
                    resets: Some(1_793_593_800)
                },
                Window {
                    name: "week".into(),
                    percent: 59.0,
                    resets: iso_secs("2026-11-04T13:00:00+00:00")
                }
            ]
        );
        assert!(plan.notes.is_empty());
        // its own read of the plan failed: a success with no limits, which plan() turns into an error
        assert!(
            claude_plan(
                &serde_json::json!({"subscription_type": "max", "rate_limits_available": true, "rate_limits": null})
            )
            .windows
            .is_empty()
        );
        // a Claude turn's rate_limit_event: utilization as a fraction
        let event = serde_json::json!({"status": "allowed", "unifiedWindows": {
            "five_hour": {"utilization": 0.21, "resetsAt": 1_793_332_800u64}, "seven_day": {"utilization": 0.32, "resetsAt": 1_793_797_200u64}}});
        let plan = claude_plan_from_event(&event);
        assert_eq!(
            (
                plan.windows[0].name.as_str(),
                plan.windows[0].percent.round(),
                plan.windows[1].resets
            ),
            ("5 hours", 21.0, Some(1_793_797_200))
        );
        // codex-cli 0.166.0's account/rateLimits/read answer (trimmed)
        let codex = serde_json::json!({"rateLimits": {"limitId": "codex", "planType": "plus",
            "primary": {"usedPercent": 41, "windowDurationMins": 300, "resetsAt": 1_793_594_030u64},
            "secondary": {"usedPercent": 34, "windowDurationMins": 10080, "resetsAt": 1_794_078_152u64}},
            "rateLimitResetCredits": {"availableCount": 2, "credits": null}});
        let plan = codex_plan(&codex);
        assert_eq!(plan.name, "plus");
        assert_eq!(
            plan.windows
                .iter()
                .map(|w| (w.name.as_str(), w.percent))
                .collect::<Vec<_>>(),
            [("5 hours", 41.0), ("week", 34.0)]
        );
        assert_eq!(plan.notes, ["2 full resets left"]);
        // codex-cli 0.170.0: the plan's own limit is `rateLimitsByLimitId.codex`, preferred over the older single
        // bucket `rateLimits`, which may be another limit's (a model's own, with its own windows)
        let keyed = serde_json::json!({
            "rateLimits": {"limitId": "codex_bengalfox", "planType": "plus", "primary": {"usedPercent": 3, "windowDurationMins": 300}},
            "rateLimitsByLimitId": {"codex_bengalfox": {"limitId": "codex_bengalfox", "primary": {"usedPercent": 3, "windowDurationMins": 300}},
                "codex": {"limitId": "codex", "planType": "pro", "primary": {"usedPercent": 77, "windowDurationMins": 300, "resetsAt": 1_793_594_030u64},
                          "secondary": {"usedPercent": 12, "windowDurationMins": 10080},
                          "credits": {"hasCredits": true, "unlimited": false, "balance": "42.50"},
                          "individualLimit": {"limit": "100", "used": "58", "remainingPercent": 42, "resetsAt": 1u64},
                          "rateLimitReachedType": "workspace_member_credits_depleted", "spendControlReached": true}}});
        let plan = codex_plan(&keyed);
        assert_eq!(plan.name, "pro");
        assert_eq!(
            plan.windows
                .iter()
                .map(|w| (w.name.as_str(), w.percent))
                .collect::<Vec<_>>(),
            [("5 hours", 77.0), ("week", 12.0)]
        );
        assert_eq!(
            plan.notes,
            [
                "credits balance 42.50",
                "spend limit 58 of 100 used, 42% left",
                "spend limit reached",
                "limit reached: workspace member credits depleted"
            ]
        );
        // only another limit's bucket: no gauges, not the plan's
        let other = serde_json::json!({"rateLimits": {"limitId": "codex_bengalfox", "primary": {"usedPercent": 3, "windowDurationMins": 300}}});
        assert_eq!(codex_plan(&other), Plan::default());
        // unlimited credits; a bucket with no limitId at all is taken as the plan's, as before
        let unlimited = codex_plan(
            &serde_json::json!({"rateLimits": {"credits": {"hasCredits": false, "unlimited": true},
                                                                    "primary": {"usedPercent": 1, "windowDurationMins": 300}}}),
        );
        assert_eq!(
            (unlimited.windows.len(), unlimited.notes.as_slice()),
            (1, &["credits unlimited".to_string()][..])
        );
        // a window with no figure for how much is used is left out: unknown is not 0% used
        let json = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap();
        assert_eq!(
            claude_plan(&json(
                r#"{"rate_limits": {"limits": [{"kind": "session"}, {"kind": "weekly_all", "percent": 59}]}}"#
            ))
            .windows
            .iter()
            .map(|w| w.name.as_str())
            .collect::<Vec<_>>(),
            ["week"]
        );
        assert!(
            claude_plan(&json(
                r#"{"rate_limits": {"five_hour": {"resets_at": "2026-11-02T04:30:00+00:00"}}}"#
            ))
            .windows
            .is_empty()
        );
        assert!(
            claude_plan_from_event(&json(r#"{"unifiedWindows": {"five_hour": {"resetsAt": 1793332800}}}"#))
                .windows
                .is_empty()
        );
        assert!(
            codex_plan(&json(
                r#"{"rateLimits": {"primary": {"usedPercent": null, "windowDurationMins": 300}}}"#
            ))
            .windows
            .is_empty()
        );
    }

    #[test]
    fn the_undo_store_takes_only_a_small_folder() {
        let dir = std::env::temp_dir().join(format!("ringo-small-{}", std::process::id()));
        fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
        for (name, text) in [
            ("a.txt", "12345"),
            ("b.txt", "12345"),
            ("node_modules/pkg/x.js", "ignored"),
            ("c.pyc", "ignored"),
        ] {
            fs::write(dir.join(name), text).unwrap();
        }
        assert_eq!(
            fits_store(&dir, 2, 10),
            Ok(()),
            "two files of five bytes; what the store ignores is not counted"
        );
        assert!(fits_store(&dir, 1, 10).unwrap_err().contains("more than 1 files") && fits_store(&dir, 2, 9).is_err());
        // a git project inside: its files would be one link in the store, so the store is refused
        fs::create_dir_all(dir.join("CSC133/.git")).unwrap();
        assert!(
            fits_store(&dir, 9, 99)
                .unwrap_err()
                .contains("CSC133 is a git project of its own")
        );
        // a relative state root (taken from the current folder) still names the same store from the folder
        let folder = dir.join("class");
        fs::create_dir_all(&folder).unwrap();
        let relative = Path::new("target").join(format!("ringo-relative-state-{}", std::process::id()));
        let store = undo_store(&relative, &resolved(&folder), Path::new("")).unwrap();
        assert!(
            store.is_absolute() && store.join("HEAD").is_file(),
            "{}",
            store.display()
        );
        let _ = fs::remove_dir_all(&relative);
        let _ = fs::remove_dir_all(dir);
    }

    // --- the boundary context policy (see context_policy.rs) ---

    /// A session with `agent`'s one finished read turn behind it, a thread to resume and `fills` in its window.
    fn ctx_session(name: &str, fills: u64) -> (Session, Agent) {
        let mut s = record_session();
        s.context_mode = context_policy::Mode::Static;
        // the token rule alone; `warm_codex_resumes_at_its_own_prices_and_starts_fresh_cold` checks the prices
        s.context_price = Some(context_policy::Price::TOKENS);
        s.codex_home = s.dir.join("codex-home");
        fs::create_dir_all(&s.codex_home).unwrap();
        let agent = Agent::from_name(name).unwrap();
        ctx_turn(&mut s, agent, Status::Done, 5);
        s.context.insert(agent, fills);
        s.threads.insert(agent, "thread-1".into());
        (s, agent)
    }

    fn ctx_turn(s: &mut Session, agent: Agent, status: Status, calls: u32) -> usize {
        let id = s
            .new_job(Kind::Agent { agent, write: false }, "the earlier turn")
            .unwrap();
        fs::write(s.jobs[id - 1].dir.join("reply.md"), "an earlier reply").unwrap();
        let job = &mut s.jobs[id - 1];
        job.status = status;
        job.calls = calls;
        job.elapsed = Some(Duration::from_secs(1));
        id
    }

    /// Runs the handoff of a new turn: whether the thread started fresh, and the job's log.
    fn ctx_next(s: &mut Session, agent: Agent, prompt: &str) -> (bool, String) {
        let jobs = s.jobs.len();
        let id = s.new_job(Kind::Agent { agent, write: false }, prompt).unwrap();
        let mut resume = s.threads.get(&agent).cloned();
        let _ = s.handoff(id, agent, &mut resume, prompt);
        assert_eq!(s.jobs.len(), jobs + 1, "the decision starts no job and calls no model");
        let job = &mut s.jobs[id - 1]; // it ends, a turn behind the next
        (job.status, job.calls, job.elapsed) = (Status::Done, 5, Some(Duration::from_secs(1)));
        (
            resume.is_none(),
            s.jobs[id - 1].log.iter().cloned().collect::<Vec<_>>().join("\n"),
        )
    }

    #[test]
    fn codex_in_the_default_mode_resumes_below_handoff_at_as_before_the_cost_model() {
        // 50k is past the 48k an earlier build used, and under handoff_at: the thread is resumed
        let (mut s, agent) = ctx_session("codex", 50_000);
        assert_eq!(s.static_threshold(agent), HANDOFF_AT);
        assert!(!ctx_next(&mut s, agent, "fix the failing tests").0);
        // the owner's own in-turn limit does not move it either
        let (mut s, agent) = ctx_session("codex", 35_000);
        fs::write(
            s.codex_home.join("config.toml"),
            "model_auto_compact_token_limit = 40_000\n",
        )
        .unwrap();
        assert_eq!(s.static_threshold(agent), HANDOFF_AT);
        assert!(!ctx_next(&mut s, agent, "fix the failing tests").0);
        // past handoff_at it starts fresh, as it always did
        let (mut s, agent) = ctx_session("codex", HANDOFF_AT + 1);
        assert!(ctx_next(&mut s, agent, "fix the failing tests").0);
    }

    #[test]
    fn native_compaction_warnings_use_the_running_turns_policy() {
        use context_policy::Compaction;
        let mut s = record_session();
        let agent = Agent::from_name("claude").unwrap();
        let kind = Kind::Agent { agent, write: false };
        s.set_compaction(Compaction::Adaptive);
        let adaptive = s.new_job(kind.clone(), "adaptive turn").unwrap();
        s.set_compaction(Compaction::Window(400_000));
        let windowed = s.new_job(kind, "windowed turn").unwrap();
        s.native_compacted(adaptive);
        assert!(s.jobs[adaptive - 1].log.iter().any(|line| line.contains("warning:")));
        s.set_compaction(Compaction::Adaptive);
        s.native_compacted(windowed);
        assert!(!s.jobs[windowed - 1].log.iter().any(|line| line.contains("warning:")));
    }

    #[test]
    fn a_pinned_policy_handoff_is_used_exactly() {
        let (mut s, agent) = ctx_session("codex", 50_000);
        s.set_turn_policy(turn_policy::TurnPolicy::from_json(&serde_json::json!({"handoff_at": 48000})).unwrap());
        assert!(s.handoff_pinned);
        assert_eq!(s.static_threshold(agent), 48_000);
        s.context.insert(agent, 40_000);
        assert!(
            !ctx_next(&mut s, agent, "fix the failing tests").0,
            "40k is under the owner's 48k"
        );
        s.context.insert(agent, 50_000);
        assert!(
            ctx_next(&mut s, agent, "fix the failing tests").0,
            "50k is past the owner's 48k"
        );
        // a policy without handoff_at pins nothing
        s.set_turn_policy(turn_policy::TurnPolicy::from_json(&serde_json::json!({"instruction": "x"})).unwrap());
        assert!(!s.handoff_pinned);
        assert_eq!(s.static_threshold(agent), HANDOFF_AT);
    }

    #[test]
    fn claude_and_agy_respect_the_high_fallback_ceiling_in_default_mode() {
        let (mut s, agent) = ctx_session("claude", 100_000);
        assert!(!ctx_next(&mut s, agent, "fix the failing tests").0);
        s.context.insert(agent, HANDOFF_AT + 1);
        assert!(ctx_next(&mut s, agent, "fix the failing tests").0);
        for mode in [context_policy::Mode::Static, context_policy::Mode::Adaptive] {
            let (mut s, agent) = ctx_session("agy", 0); // agy never reports its context
            s.context_mode = mode;
            s.context.remove(&agent);
            let (fresh, log) = ctx_next(&mut s, agent, "fix the failing tests");
            assert!(!fresh && !log.contains("ctx agy"), "{log}");
        }
    }

    #[test]
    fn local_compaction_uses_tokens_without_a_subscription_discount() {
        let (mut s, agent) = ctx_session("ollama", 56_000);
        s.context_price = None;
        assert_eq!(s.price_of(agent), context_policy::Price::TOKENS);
        s.context_price = Some(context_policy::Price::CLAUDE);
        assert_eq!(s.price_of(agent), context_policy::Price::CLAUDE);
    }

    #[test]
    fn warm_codex_resumes_at_its_own_prices_and_starts_fresh_cold() {
        // 56k carried over a 13k base: revision 4's token rule started fresh here; priced, the cached carry is cheaper
        let (mut s, agent) = ctx_session("codex", 56_000);
        s.context_mode = context_policy::Mode::Adaptive;
        s.context_price = None;
        s.bases.insert(agent, VecDeque::from([13_000]));
        let (fresh, log) = ctx_next(&mut s, agent, "fix the failing tests");
        assert!(
            !fresh && log.contains("ctx codex: resume — fills 56.0k base 13.0k: cannot pay even with an empty record"),
            "{log}"
        );
        // the same thread after an hour away: its cache has expired, so the record is the cheaper start
        let (mut s, agent) = ctx_session("codex", 56_000);
        s.context_mode = context_policy::Mode::Adaptive;
        s.context_price = None;
        s.bases.insert(agent, VecDeque::from([13_000]));
        s.jobs[0].started = Instant::now() - Duration::from_secs(2 * 3600);
        let (fresh, log) = ctx_next(&mut s, agent, "fix the failing tests");
        assert!(fresh && log.contains("(cold)"), "{log}");
    }

    #[test]
    fn adaptive_mode_decides_by_the_cost_model_and_logs_the_inputs() {
        let (mut s, agent) = ctx_session("codex", 56_000);
        s.context_mode = context_policy::Mode::Adaptive;
        s.bases.insert(agent, VecDeque::from([13_000]));
        let (fresh, log) = ctx_next(&mut s, agent, "fix the failing tests");
        assert!(
            fresh && log.contains("ctx codex: fresh — fills 56.0k base 13.0k record "),
            "{log}"
        );
        assert!(
            log.contains("/call") && !log.contains("calls~") && log.contains("idle 0m (warm)"),
            "{log}"
        );
        // a small conversation resumes, however many calls its turns made, and the line says why
        let (mut s, agent) = ctx_session("codex", 20_000);
        s.jobs[0].calls = 40;
        s.context_mode = context_policy::Mode::Adaptive;
        s.bases.insert(agent, VecDeque::from([13_000]));
        let (fresh, log) = ctx_next(&mut s, agent, "fix the failing tests");
        assert!(
            !fresh && log.contains("ctx codex: resume — fills 20.0k base 13.0k: cannot pay even with an empty record"),
            "{log}"
        );
        // adaptive acts below the static threshold too: 40k, cold
        let (mut s, agent) = ctx_session("codex", 40_000);
        s.context_mode = context_policy::Mode::Adaptive;
        s.bases.insert(agent, VecDeque::from([13_000]));
        if age(&mut s, 3 * 3600) {
            // a machine up for less than that cannot hold an Instant so old (Windows)
            let (fresh, log) = ctx_next(&mut s, agent, "fix the failing tests");
            assert!(fresh && log.contains("(cold)"), "{log}");
        }
        // without a measured base it uses the fallback ceiling, and says so
        let (mut s, agent) = ctx_session("codex", HANDOFF_AT + 6_000);
        s.context_mode = context_policy::Mode::Adaptive;
        let (fresh, log) = ctx_next(&mut s, agent, "fix the failing tests");
        assert!(
            fresh
                && log.contains(&format!(
                    "ctx codex: fresh — no base yet: static {}k",
                    HANDOFF_AT / 1000
                )),
            "{log}"
        );
        // Claude too
        let (mut s, agent) = ctx_session("claude", 56_000);
        s.context_mode = context_policy::Mode::Adaptive;
        s.bases.insert(agent, VecDeque::from([13_000]));
        let (fresh, log) = ctx_next(&mut s, agent, "fix the failing tests");
        assert!(fresh && log.contains("ctx claude: fresh"), "{log}");
    }

    /// A resumed turn that ends with this said of its first call: `read` of `input` tokens came from the cache.
    fn resumed_turn(s: &mut Session, agent: Agent, idle_s: u64, read: u64, model: &str) -> usize {
        let id = s.new_job(Kind::Agent { agent, write: false }, "go on").unwrap();
        let job = &mut s.jobs[id - 1];
        job.opening_resumed = Some((idle_s, 60_000, 10_000));
        job.opening_cache = Some((read, 0));
        job.call_inputs = vec![61_000];
        job.model = Some(model.into());
        s.end_with(id, Status::Done, "ok".into());
        id
    }

    #[test]
    fn a_cache_life_is_learned_from_two_early_misses_and_kept_across_a_restart() {
        let (mut s, agent) = ctx_session("codex", 60_000);
        let default_s = context_policy::CODEX_TTL_S;
        // the shared base (10k) read from the cache is not the conversation read from it
        resumed_turn(&mut s, agent, 900, 12_000, "m");
        assert_eq!(
            s.effective_cache_ttl_s(agent),
            Some(default_s),
            "one miss may have another cause"
        );
        assert!(!s.context_report(&[agent]).contains("m measured"));
        let id = resumed_turn(&mut s, agent, 700, 12_000, "m");
        assert_eq!(s.effective_cache_ttl_s(agent), Some(870));
        assert!(
            s.jobs[id - 1]
                .log
                .iter()
                .any(|l| l.contains("taken to live 14m, not 20m"))
        );
        assert!(s.context_report(&[agent]).contains("ttl 14m measured"));

        let kept = s.keep(None).unwrap();
        let next_state = s.root.parent().unwrap().join("next-state");
        fs::create_dir_all(&next_state).unwrap();
        let mut next = Session::with_state_home(&s.repo.clone(), &next_state, &s.home.clone()).unwrap();
        assert!(next.go_on(&kept).is_some());
        assert_eq!(next.effective_cache_ttl_s(agent), Some(870));
        // it is dropped once old, as a shorter life makes sure no longer idle is ever resumed and seen to hit
        next.observed_cache_ttl.get_mut(&agent).unwrap().at -= context_policy::LEARN_TTL_LIFE_S;
        assert_eq!(next.effective_cache_ttl_s(agent), Some(default_s));
    }

    #[test]
    fn keep_and_go_on_preserve_session_effort_and_ignore_unknown_values() {
        let (mut s, _agent) = ctx_session("codex", 60_000);
        s.effort = Some("ultra");
        let kept = s.keep(None).unwrap();

        let next_state = s.root.parent().unwrap().join("next-effort-state");
        fs::create_dir_all(&next_state).unwrap();
        let mut next = Session::with_state_home(&s.repo.clone(), &next_state, &s.home.clone()).unwrap();
        assert!(next.go_on(&kept).is_some());
        assert_eq!(next.effort, Some("ultra"));
        assert_eq!(next.effort_for(Adapter::Codex), Some("ultra"));
        assert_eq!(next.effort_for(Adapter::Claude), Some("max"));

        // Unknown effort strings in resume.json are ignored rather than panicking or keeping stale state.
        let mut raw: serde_json::Value = serde_json::from_slice(&fs::read(&kept).unwrap()).unwrap();
        raw["effort"] = serde_json::json!("not-a-real-effort");
        fs::write(&kept, raw.to_string()).unwrap();
        assert!(next.go_on(&kept).is_some());
        assert_eq!(next.effort, None);
    }

    #[test]
    fn a_cache_life_is_not_learned_from_another_model_or_from_counts_nobody_reported() {
        let (mut s, agent) = ctx_session("codex", 60_000);
        for model in ["a", "b", "a", "b"] {
            resumed_turn(&mut s, agent, 900, 0, model);
        }
        assert_eq!(s.effective_cache_ttl_s(agent), Some(context_policy::CODEX_TTL_S));
        for _ in 0..3 {
            let id = s.new_job(Kind::Agent { agent, write: false }, "go on").unwrap();
            s.jobs[id - 1].opening_resumed = Some((900, 60_000, 10_000));
            s.jobs[id - 1].call_inputs = vec![61_000]; // no cache count: unknown, not a miss
            s.end_with(id, Status::Done, "ok".into());
        }
        assert_eq!(s.effective_cache_ttl_s(agent), Some(context_policy::CODEX_TTL_S));
    }

    #[test]
    fn usage_ledger_records_first_call_cache_metrics_and_warm_cache_bust_diagnostic() {
        let (mut s, agent) = ctx_session("claude", 100_000);
        let ledger_path = s.dir.join("test-usage.jsonl");
        s.set_usage_ledger(std::sync::Arc::new(usage_ledger::JsonlUsageLedger::new(
            ledger_path.clone(),
        )));
        s.dev_mode = true;
        let id = s.new_job(Kind::Agent { agent, write: false }, "go on").unwrap();
        let job = &mut s.jobs[id - 1];
        job.opening_resumed = Some((97, 100_000, 10_000));
        job.opening_cache = Some((5_597, 92_111));
        job.call_inputs = vec![97_708];
        job.counted = true;
        job.tokens = Tokens {
            input: 0,
            cache_read: 5_597,
            cache_write: 92_111,
            output: 200,
        };
        job.model = Some("claude-opus-5-5".into());
        s.end_with(id, Status::Done, "ok".into());

        // Verify additive first_call_* fields in usage.jsonl.
        let rows = fs::read_to_string(&ledger_path).unwrap();
        let last: serde_json::Value = serde_json::from_str(rows.lines().last().unwrap()).unwrap();
        assert_eq!(last["first_call_input"], 97_708);
        assert_eq!(last["first_call_cache_read"], 5_597);
        assert_eq!(last["first_call_cache_write"], 92_111);
        assert_eq!(last["first_call_hit_pct"], 5.7);
        assert_eq!(last["first_call_idle_s"], 97);

        // Verify warm cache-bust guardrail recorded diagnostic and dev log.
        assert!(
            s.diagnostics
                .iter()
                .any(|d| d.source == "cache-bust" && d.detail.contains("5.7%"))
        );
        assert!(s.jobs[id - 1].log.iter().any(|l| l.contains("dev cache-bust:")));

        // A healthy warm hit must NOT trigger another cache-bust diagnostic.
        let before_count = s.diagnostics.len();
        let id2 = s.new_job(Kind::Agent { agent, write: false }, "next").unwrap();
        let job2 = &mut s.jobs[id2 - 1];
        job2.opening_resumed = Some((120, 100_000, 10_000));
        job2.opening_cache = Some((95_000, 2_000));
        job2.call_inputs = vec![97_000];
        job2.model = Some("claude-opus-5-5".into());
        s.end_with(id2, Status::Done, "ok".into());
        assert_eq!(s.diagnostics.len(), before_count);

        // Nor must a new message longer than the conversation, all of which came from the cache.
        let id3 = s.new_job(Kind::Agent { agent, write: false }, "a long paste").unwrap();
        let job3 = &mut s.jobs[id3 - 1];
        job3.opening_resumed = Some((60, 20_000, 10_000));
        job3.opening_cache = Some((20_000, 30_000));
        job3.call_inputs = vec![50_000];
        job3.model = Some("claude-opus-5-5".into());
        s.end_with(id3, Status::Done, "ok".into());
        assert_eq!(s.diagnostics.len(), before_count);
    }

    #[test]
    fn cache_warmth_computes_remaining_time_and_cold_state() {
        let (mut s, agent) = ctx_session("codex", 40_000);
        s.last_turn_wall
            .insert(agent, SystemTime::now() - Duration::from_secs(300));
        let cw = s.cache_warmth(agent).expect("active conversation should report warmth");
        assert!(cw.warm);
        assert_eq!(cw.ttl_s, context_policy::CODEX_TTL_S);
        assert!(cw.remaining_s >= 890 && cw.remaining_s <= 905);
        assert_eq!(format_cache_remaining(900), "15m left");
        assert_eq!(format_cache_remaining(45), "<1m left");

        s.last_turn_wall.insert(
            agent,
            SystemTime::now() - Duration::from_secs(context_policy::CODEX_TTL_S + 120),
        );
        let cold = s.cache_warmth(agent).unwrap();
        assert!(!cold.warm);
        assert_eq!(cold.remaining_s, 0);

        // nothing is claimed of an agent whose cache is not known
        let (mut s, agent) = ctx_session("agy", 40_000);
        s.last_turn_wall.insert(agent, SystemTime::now());
        assert!(s.has_conversation(agent) && s.cache_warmth(agent).is_none());
        let report = s.context_report(&[agent]);
        assert!(report.contains("— (0m idle)") && !report.contains("warm ·"), "{report}");
    }

    #[test]
    fn global_cache_ttl_adds_to_what_other_sessions_learned() {
        let tmp = std::env::temp_dir().join(format!("ringo-shared-ttl-{}", crate::task::request_id()));
        let [repo, state, home] = ["repo", "state", "home"].map(|name| tmp.join(name));
        for dir in [&repo, &state, &home] {
            fs::create_dir_all(dir).unwrap();
        }
        let file = state.join(GLOBAL_CACHE_TTL);
        let agent = Agent::from_name("codex").unwrap();
        let default_s = context_policy::CODEX_TTL_S;
        let open = || Session::with_state_home(&repo, &state, &home).unwrap();
        let entry = |ttl_s: u64, default_s: u64, ago: u64| context_policy::LearnedTtl {
            ttl_s,
            default_s,
            at: limits::unix_now() - ago,
            missed_s: None,
        };
        let write = |pairs: &[(&str, context_policy::LearnedTtl)]| {
            state_file::replace(&file, &serde_json::to_vec(pairs).unwrap()).unwrap();
        };

        // a corrupt file starts nothing and stops nothing: the first thing learned replaces it
        for corrupt in ["", "{not json", r#"{"codex": 5}"#, r#"[["codex", {"ttl_s": "long"}]]"#] {
            fs::write(&file, corrupt).unwrap();
            let mut s = open();
            assert_eq!(s.effective_cache_ttl_s(agent), Some(default_s));
            resumed_turn(&mut s, agent, 900, 12_000, "m");
            let kept = read_global_cache_ttl(&state).unwrap();
            assert_eq!((kept.len(), kept[0].1.missed_s), (1, Some(900)), "{corrupt}");
        }

        let good = serde_json::to_value(("claude", entry(600, 7, 60))).unwrap();
        fs::write(&file, format!(r#"[["codex", {{"ttl_s": "long"}}], {good}]"#)).unwrap();
        resumed_turn(&mut open(), agent, 900, 12_000, "m");
        let kept = read_global_cache_ttl(&state).unwrap();
        assert_eq!(
            kept.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(),
            ["claude", "codex"]
        );

        // two sessions that opened together each see one early miss: together that is two
        fs::remove_file(&file).unwrap();
        let (mut one, mut two) = (open(), open());
        resumed_turn(&mut one, agent, 900, 12_000, "m");
        resumed_turn(&mut two, agent, 700, 12_000, "m");
        assert_eq!(two.effective_cache_ttl_s(agent), Some(870));

        // a session that holds something older takes the newer life, though its own turn shows nothing new
        let mut stale = open();
        stale.observed_cache_ttl.insert(agent, entry(1_200, default_s, 600));
        write(&[("codex", entry(700, default_s, 60))]);
        resumed_turn(&mut stale, agent, 60, 12_000, "m");
        assert_eq!(stale.effective_cache_ttl_s(agent), Some(700));
        assert_eq!(read_global_cache_ttl(&state).unwrap()[0].1.ttl_s, 700);
        // and one whose own is past its time does not remove it
        stale
            .observed_cache_ttl
            .insert(agent, entry(1_200, default_s, context_policy::LEARN_TTL_LIFE_S + 10));
        resumed_turn(&mut stale, agent, 60, 12_000, "m");
        assert_eq!(read_global_cache_ttl(&state).unwrap()[0].1.ttl_s, 700);

        // entries this session has no use for are another's: other agents, and another assumed life
        let others = [
            ("claude", entry(600, 7, 60)),
            ("codex", entry(500, 7, 60)),
            ("later-agent", entry(400, 7, 60)),
        ];
        write(&others);
        resumed_turn(&mut open(), agent, 900, 12_000, "m");
        let kept = read_global_cache_ttl(&state).unwrap();
        assert_eq!(kept.len(), 4);
        for (name, learned) in others {
            assert!(kept.contains(&(name.to_string(), learned)), "{name}");
        }

        // a file that cannot be written: the session still learns, and says so
        fs::remove_file(&file).unwrap();
        fs::create_dir(&file).unwrap();
        let mut s = open();
        resumed_turn(&mut s, agent, 900, 12_000, "m");
        resumed_turn(&mut s, agent, 700, 12_000, "m");
        assert_eq!(s.effective_cache_ttl_s(agent), Some(870));
        assert!(s.diagnostics.iter().any(|d| d.source == "cache_ttl"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn global_cache_ttl_persists_across_new_sessions_and_clear_and_expires() {
        let tmp = std::env::temp_dir().join(format!("ringo-global-ttl-{}", crate::task::request_id()));
        let repo = tmp.join("repo");
        let state_home = tmp.join("state");
        let home = tmp.join("home");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&state_home).unwrap();
        fs::create_dir_all(&home).unwrap();
        let agent = Agent::from_name("codex").unwrap();
        let default_s = context_policy::CODEX_TTL_S;

        // Session 1 sees the first early miss; not yet shortened, but persisted globally.
        let mut s1 = Session::with_state_home(&repo, &state_home, &home).unwrap();
        resumed_turn(&mut s1, agent, 900, 12_000, "m");
        assert_eq!(s1.effective_cache_ttl_s(agent), Some(default_s));
        assert!(state_home.join(GLOBAL_CACHE_TTL).exists());

        // Brand-new Session 2 (no --resume) loads the first miss and shortens on the second miss.
        let mut s2 = Session::with_state_home(&repo, &state_home, &home).unwrap();
        resumed_turn(&mut s2, agent, 700, 12_000, "m");
        assert_eq!(s2.effective_cache_ttl_s(agent), Some(870));

        // `/clear` (`forget`) preserves learned provider TTL.
        s2.forget();
        assert_eq!(s2.effective_cache_ttl_s(agent), Some(870));

        // Brand-new Session 3 immediately starts with the shortened TTL.
        let mut s3 = Session::with_state_home(&repo, &state_home, &home).unwrap();
        assert_eq!(s3.effective_cache_ttl_s(agent), Some(870));

        // `go_on` keeps fresher global TTL over a stale `resume.json` entry.
        let stale = context_policy::LearnedTtl {
            ttl_s: 1_200,
            default_s,
            at: limits::unix_now().saturating_sub(600),
            missed_s: None,
        };
        let mut old_session = Session::with_state_home(&repo, &state_home, &home).unwrap();
        old_session.observed_cache_ttl.insert(agent, stale);
        let kept = old_session.keep(None).unwrap();
        assert!(s3.go_on(&kept).is_some());
        assert_eq!(s3.effective_cache_ttl_s(agent), Some(870));

        // Expired global entries are ignored on load.
        let expired = context_policy::LearnedTtl {
            ttl_s: 600,
            default_s,
            at: limits::unix_now().saturating_sub(context_policy::LEARN_TTL_LIFE_S + 10),
            missed_s: None,
        };
        let raw = serde_json::to_vec(&vec![(agent.name(), expired)]).unwrap();
        state_file::replace(&state_home.join(GLOBAL_CACHE_TTL), &raw).unwrap();
        let s4 = Session::with_state_home(&repo, &state_home, &home).unwrap();
        assert_eq!(s4.effective_cache_ttl_s(agent), Some(default_s));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_resumed_turn_remembers_how_it_began_and_a_fresh_one_does_not() {
        let (mut s, agent) = ctx_session("claude", 20_000);
        s.context_mode = context_policy::Mode::Adaptive;
        s.bases.insert(agent, VecDeque::from([13_000]));
        let (fresh, log) = ctx_next(&mut s, agent, "go on");
        assert!(!fresh, "{log}");
        assert!(matches!(
            s.jobs.last().unwrap().opening_resumed,
            Some((_, 20_000, 13_000))
        ));
        let (mut s, agent) = ctx_session("claude", HANDOFF_AT + 1);
        s.context_mode = context_policy::Mode::Adaptive;
        s.bases.insert(agent, VecDeque::from([13_000]));
        let (fresh, log) = ctx_next(&mut s, agent, "fix the failing tests");
        assert!(fresh, "{log}");
        assert_eq!(s.jobs.last().unwrap().opening_resumed, None);
    }

    /// A long conversation whose fresh start leaves most turns out: what is sent, and the whole record beside it.
    fn long_handoff(s: &mut Session, agent: Agent, prompt: &str) -> (String, String) {
        let id = s.new_job(Kind::Agent { agent, write: false }, prompt).unwrap();
        let mut resume = None;
        let (text, _, _) = s.handoff(id, agent, &mut resume, prompt).unwrap();
        (text, fs::read_to_string(s.jobs[id - 1].dir.join("record.md")).unwrap())
    }

    /// A turn of `agent` that ran `make report`, as its raw log has it.
    fn printed(s: &mut Session, agent: Agent, output: &str) -> usize {
        let id = ctx_turn(s, agent, Status::Done, 5);
        let events = match agent.spec().adapter {
            Adapter::Codex => vec![
                serde_json::json!({"method": "turn/started", "params": {"threadId": "t", "turn": {}}}),
                serde_json::json!({"method": "item/completed", "params": {"threadId": "t", "item": {
                "type": "commandExecution", "command": "make report", "aggregatedOutput": output, "exitCode": 0}}}),
            ],
            _ => vec![
                serde_json::json!({"type": "assistant", "message": {"content": [
                    {"type": "tool_use", "id": "a", "name": "Bash", "input": {"command": "make report"}}]}}),
                serde_json::json!({"type": "user", "message": {"content": [
                    {"type": "tool_result", "tool_use_id": "a", "content": output}]}}),
            ],
        };
        let log: String = events.iter().map(|e| format!("{e}\n")).collect();
        fs::write(s.jobs[id - 1].dir.join("events.jsonl"), log).unwrap();
        id
    }

    #[test]
    fn a_fresh_start_is_told_where_its_own_earlier_command_output_is_only_when_asked_for() {
        for name in ["claude", "codex"] {
            let other = Agent::from_name(if name == "claude" { "codex" } else { "claude" }).unwrap();
            let start = |on: bool| {
                let (mut s, agent) = ctx_session(name, HANDOFF_AT + 1);
                s.record_outputs = on;
                printed(&mut s, agent, "42 rows late");
                printed(&mut s, other, "another agent's rows");
                let id = s.new_job(Kind::Agent { agent, write: false }, "go on").unwrap();
                let mut resume = s.threads.get(&agent).cloned();
                let (text, _, _) = s.handoff(id, agent, &mut resume, "go on").unwrap();
                assert!(resume.is_none(), "it starts fresh");
                (s, agent, id, text)
            };
            let (off, _, id, plain) = start(false);
            assert!(!off.jobs[id - 1].dir.join("outputs.md").exists());
            assert_eq!(off.jobs[id - 1].outputs, None);
            assert!(!plain.contains("outputs.md") && !plain.contains("leaves out what the commands printed"));

            let (mut s, agent, id, text) = start(true);
            let file = s.jobs[id - 1].dir.join("outputs.md");
            // the pointer is all that is added to the text
            let at = |s: &Session, text: &str| text.replace(s.dir.to_str().unwrap(), "DIR");
            assert_eq!(
                at(&s, &text.replacen(&command_outputs::note(&file), "", 1)),
                at(&off, &plain)
            );
            assert!(text.ends_with(&format!(
                "{}The owner's new message:\ngo on",
                command_outputs::note(&file)
            )));
            let kept = fs::read_to_string(&file).unwrap();
            assert!(kept.contains("$ make report\n42 rows late\n"), "{kept}");
            assert!(!kept.contains("another agent's rows"), "{kept}");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
            }
            // that one file is opened to the turn, and to the turns that go on from it
            let raw = s.jobs[1].dir.join("events.jsonl");
            let read = s.access(id).read;
            assert!(read.contains(&file) && !read.contains(&raw) && !read.contains(&s.jobs[id - 1].dir));
            (s.jobs[id - 1].status, s.jobs[id - 1].elapsed) = (Status::Done, Some(Duration::from_secs(1)));
            let next = s.new_job(Kind::Agent { agent, write: false }, "and now").unwrap();
            assert_eq!(s.outputs_told(agent, next), Some(file.clone()));
            assert_eq!(s.outputs_told(other, next), None);
            // a fresh start that is taken back leaves the old conversation with the file it was told of
            s.context.insert(agent, HANDOFF_AT + 1);
            s.threads.insert(agent, "thread-2".into());
            let mut resume = s.threads.get(&agent).cloned();
            s.handoff(next, agent, &mut resume, "and now").unwrap();
            assert_eq!(s.jobs[next - 1].outputs, Some(s.jobs[next - 1].dir.join("outputs.md")));
            s.roll_back_turn(next, agent, None, None);
            assert_eq!(s.threads.get(&agent).map(String::as_str), Some("thread-2"));
            assert_eq!(s.jobs[next - 1].outputs, Some(file));
        }
    }

    #[test]
    fn earlier_command_output_that_cannot_be_kept_is_not_pointed_to() {
        // nothing printed, and a file that cannot be written
        for blocked in [false, true] {
            let (mut s, agent) = ctx_session("claude", HANDOFF_AT + 1);
            s.record_outputs = true;
            printed(&mut s, agent, if blocked { "42 rows late" } else { "" });
            let id = s.new_job(Kind::Agent { agent, write: false }, "go on").unwrap();
            if blocked {
                fs::create_dir(s.jobs[id - 1].dir.join("outputs.md")).unwrap();
            }
            let mut resume = s.threads.get(&agent).cloned();
            let (text, _, _) = s.handoff(id, agent, &mut resume, "go on").unwrap();
            assert!(resume.is_none() && !text.contains("outputs.md"), "{text}");
            assert_eq!(s.jobs[id - 1].outputs, None);
            let log = s.jobs[id - 1].log.iter().cloned().collect::<Vec<_>>().join("\n");
            assert_eq!(log.contains("printed could not be kept"), blocked, "{log}");
        }
        // an agent in a container cannot open a file here
        let (mut s, agent) = ctx_session("claude", HANDOFF_AT + 1);
        s.record_outputs = true;
        printed(&mut s, agent, "42 rows late");
        s.workspace = Some(workspace::WorkspaceTarget {
            name: "box".into(),
            kind: workspace::TargetKind::Docker {
                container: "ringo-no-such-container".into(),
                path: "/w".into(),
                user: None,
                preview_url: None,
            },
            local_url: None,
            notes: None,
        });
        assert!(ctx_next(&mut s, agent, "go on").0);
        let job = s.jobs.last().unwrap();
        assert!(job.outputs.is_none() && !job.dir.join("outputs.md").exists());
        // a conversation that goes on already holds its output
        let (mut s, agent) = ctx_session("claude", 1_000);
        s.record_outputs = true;
        printed(&mut s, agent, "42 rows late");
        let (fresh, _) = ctx_next(&mut s, agent, "go on");
        let job = s.jobs.last().unwrap();
        assert!(!fresh && job.outputs.is_none() && !job.dir.join("outputs.md").exists());
    }

    #[test]
    fn outputs_rollback_without_prior_thread_and_may_matching_and_note_removal() {
        // Rolling back a fresh start that had no resumed thread still clears job.outputs.
        let (mut s, agent) = ctx_session("claude", HANDOFF_AT + 1);
        s.record_outputs = true;
        s.threads.remove(&agent);
        printed(&mut s, agent, "42 rows late");
        let id = s.new_job(Kind::Agent { agent, write: false }, "go on").unwrap();
        let mut resume = None;
        let (text, _, _) = s.handoff(id, agent, &mut resume, "go on").unwrap();
        assert!(text.contains("outputs.md") && s.jobs[id - 1].outputs.is_some());
        s.roll_back_turn(id, agent, None, None);
        assert_eq!(s.jobs[id - 1].outputs, None);

        // Removing the pointer when outputs.md cannot be written removes the appended note, not an earlier quote.
        let (mut s, agent) = ctx_session("claude", HANDOFF_AT + 1);
        s.record_outputs = true;
        let t1 = printed(&mut s, agent, "");
        let id = s.new_job(Kind::Agent { agent, write: false }, "go on").unwrap();
        let file = s.jobs[id - 1].dir.join("outputs.md");
        let quoted = command_outputs::note(&file);
        s.jobs[t1 - 1].title_full = format!("{quoted}tail");
        let mut resume = s.threads.get(&agent).cloned();
        let (text, _, _) = s.handoff(id, agent, &mut resume, "go on").unwrap();
        assert_eq!(
            text.matches(&quoted).count(),
            1,
            "the earlier quote stays intact: {text}"
        );
        assert!(
            text.ends_with("claude: an earlier reply\n\nThe owner's new message:\ngo on"),
            "the appended note is removed: {text}"
        );

        // Session::may accepts job.outputs via a canonicalized parent path and rejects a symlinked leaf.
        #[cfg(unix)]
        {
            let (mut s, agent) = ctx_session("claude", HANDOFF_AT + 1);
            s.mode = Mode::Ask;
            s.native_strict = true;
            let id = s.new_job(Kind::Agent { agent, write: true }, "go").unwrap();
            let real_dir = s.jobs[id - 1].dir.join("real");
            let link_dir = s.jobs[id - 1].dir.join("link");
            fs::create_dir_all(&real_dir).unwrap();
            std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
            let real_file = real_dir.join("outputs.md");
            let via_link = link_dir.join("outputs.md");
            fs::write(&real_file, "ok").unwrap();
            let other = s.jobs[id - 1].dir.join("events.jsonl");
            fs::write(&other, "secret").unwrap();
            s.jobs[id - 1].outputs = Some(via_link.clone());
            let mut p = Permission {
                tool: parse::WORK.into(),
                ..Default::default()
            };
            p.wants.reads = vec![real_file.to_string_lossy().into_owned()];
            assert_eq!(s.may(id, &p), Some(ALLOWED));
            let leaf_link = real_dir.join("leaf.md");
            std::os::unix::fs::symlink(&other, &leaf_link).unwrap();
            s.jobs[id - 1].outputs = Some(leaf_link.clone());
            p.wants.reads = vec![leaf_link.to_string_lossy().into_owned()];
            assert_eq!(s.may(id, &p), None);
        }

        // Strict, unjudged, uncaged workbench launch passes --record for both archive and outputs.
        let (mut s, agent) = ctx_session("codex", HANDOFF_AT + 1);
        s.mode = Mode::Read;
        s.native_tools = true;
        s.native_strict = true;
        let id = s.new_job(Kind::Agent { agent, write: false }, "go").unwrap();
        let archive = s.jobs[id - 1].dir.join("record.md");
        let outputs = s.jobs[id - 1].dir.join("outputs.md");
        s.jobs[id - 1].archive = Some(archive.clone());
        s.jobs[id - 1].outputs = Some(outputs.clone());
        if !workbench::cage::available() {
            let cwd = s.repo.clone();
            let dir = s.jobs[id - 1].dir.clone();
            let args = s
                .native_tools_args(&agent_command::CommandRequest {
                    agent,
                    id,
                    write: false,
                    edits: false,
                    connectors: false,
                    prompt: "go",
                    cwd: &cwd,
                    dir: &dir,
                    resume: None,
                    chosen_model: None,
                    sent: "go".into(),
                    content: serde_json::json!("go"),
                    own: None,
                    own_model: None,
                    own_tools: None,
                    ws_ctx: None,
                    ws_in_prefix: false,
                    raw_owner_turn: true,
                    servers: &[],
                    key: None,
                })
                .unwrap()
                .unwrap();
            assert!(args.contains(&archive.to_string_lossy().into_owned()));
            assert!(args.contains(&outputs.to_string_lossy().into_owned()));
        }
    }

    #[test]
    fn the_archive_index_names_the_lines_of_the_whole_record_of_a_real_handoff() {
        for (selecting, carried) in [(false, false), (false, true), (true, false), (true, true)] {
            let (mut s, agent) = ctx_session("claude", HANDOFF_AT + 1);
            s.select_record = selecting;
            if carried {
                s.before
                    .insert(agent, "#1 · the owner to claude: before\nthe restart\n\n".into());
            }
            for n in 0..30 {
                let id = ctx_turn(&mut s, agent, Status::Done, 5);
                s.jobs[id - 1].title_full = format!("Look at module {n}\nand its tests: {}", "word ".repeat(700));
                s.jobs[id - 1].commands = VecDeque::from([format!("make \\\n  module-{n}")]);
            }
            let (text, whole) = long_handoff(&mut s, agent, "Check the result");
            let lines: Vec<&str> = whole.lines().collect();
            let mut seen = 0;
            for row in text.lines().filter(|l| l.starts_with("- #") && l.contains(" claude L")) {
                let id = row[3..].split(' ').next().unwrap();
                let (from, to) = row.split(" L").nth(1).unwrap().split_once("-L").unwrap();
                let (from, to): (usize, usize) =
                    (from.parse().unwrap(), to.split(' ').next().unwrap().parse().unwrap());
                assert!(
                    lines[from - 1].starts_with(&format!("#{id} · ")),
                    "{row}: {:?}",
                    lines[from - 1]
                );
                assert!(
                    !lines[to - 1].is_empty() && lines[to].is_empty(),
                    "{row}: {:?}",
                    &lines[to - 1..=to]
                );
                seen += 1;
            }
            assert!(selecting || seen > 10, "{seen} rows, carried {carried}");
            assert_eq!(text.contains("<archive_index "), seen > 0);
        }
    }

    #[test]
    fn a_fresh_start_is_told_the_commands_that_still_fail_and_the_rules_its_record_leaves_out() {
        let (mut s, agent) = ctx_session("claude", HANDOFF_AT + 1);
        let failed = |command: &str| format!("{}$ {command} · exit 101", parse::FAILED);
        s.jobs[0].steps = vec![
            failed("cargo test --features redis"),
            failed("cargo test"),
            failed("rg nothing-here"),
            failed("deploy <prod> & wait"),
        ];
        for n in 0..30 {
            let id = ctx_turn(&mut s, agent, Status::Done, 5);
            s.jobs[id - 1].title_full = format!("Look at module {n}: {}", "word ".repeat(700));
        }
        s.jobs[3].steps.push("$ cargo test".into());
        let mut ledger = state_ledger::StateLedger::load(&s.dir);
        ledger.record_user_turn(1, "Never push to the release branch.").unwrap();
        ledger
            .record_user_turn(2, &format!("Never use {}.", "a very long name ".repeat(60).trim_end()))
            .unwrap();
        assert_eq!(
            ledger.active_constraints().len(),
            2,
            "{:?}",
            ledger.active_constraints()
        );

        let (text, _) = long_handoff(&mut s, agent, "Check the result");
        assert!(
            text.starts_with("Ringo's record of this conversation so far"),
            "{}",
            &text[..200]
        );
        let pins = text
            .split("<ringo_pins ")
            .nth(1)
            .unwrap()
            .split("</ringo_pins>")
            .next()
            .unwrap();
        assert!(
            pins.contains("- owner rule: Never push to the release branch"),
            "{pins}"
        );
        assert!(
            !pins.contains("a very long name"),
            "a rule is told whole or not at all: {pins}"
        );
        assert!(pins.contains("$ cargo test --features redis · exit 101"), "{pins}");
        assert!(pins.contains("deploy &lt;prod&gt; &amp; wait"), "{pins}");
        assert!(!pins.contains("$ cargo test ·"), "it passed later: {pins}");
        assert!(!pins.contains("nothing-here"), "a search that finds nothing: {pins}");
        assert!(pins.len() < PINS_BYTES);
        assert!(
            state_ledger::StateLedger::load(&s.dir).refuted_hypotheses().is_empty(),
            "a failed step refutes nothing"
        );

        // a record that holds everything has nothing to pin
        let (mut s, agent) = ctx_session("claude", HANDOFF_AT + 1);
        s.jobs[0].steps = vec![failed("cargo test")];
        let (text, _) = long_handoff(&mut s, agent, "Check the result");
        assert!(!text.contains("<ringo_pins "), "{text}");
    }

    #[test]
    fn adaptive_handoff_shortens_a_large_record_and_keeps_recovery_evidence() {
        for writable in [true, false] {
            let (mut s, agent) = ctx_session("claude", 40_000);
            s.context_mode = context_policy::Mode::Adaptive;
            s.bases.insert(agent, VecDeque::from([13_000]));
            s.jobs[0].title_full = "Original objective in this shell".to_string();
            s.before.insert(
                agent,
                format!(
                    "#1 · the owner to claude: Original objective before restart\nand its second line\nand its third\n{}",
                    "older detail\n".repeat(5_000)
                ),
            );
            for n in 0..24 {
                let id = ctx_turn(&mut s, agent, Status::Done, 5);
                s.jobs[id - 1].title_full = format!("Owner constraint {n}: {}", "目標".repeat(700));
            }
            let id = s
                .new_job(Kind::Agent { agent, write: false }, "Check the result")
                .unwrap();
            let archive = s.jobs[id - 1].dir.join("record.md");
            if !writable {
                fs::create_dir(&archive).unwrap();
            }
            let mut resume = s.threads.get(&agent).cloned();
            let handoff = s.handoff(id, agent, &mut resume, "Check the result");
            if writable {
                let (prompt, _, _) = handoff.unwrap();
                assert!(resume.is_none());
                assert!(prompt.len() < 41_000, "{} bytes", prompt.len());
                assert!(prompt.contains("Original objective before restart"));
                assert!(
                    prompt.contains("and its second line\nand its third"),
                    "the whole opening message"
                );
                assert!(prompt.contains("Original objective in this shell"));
                assert!(prompt.contains("Owner constraint 23") && prompt.contains("an earlier reply"));
                assert!(prompt.contains("The whole record, uncut, is in"));
                assert_eq!(s.jobs[id - 1].archive.as_ref(), Some(&archive));
                assert!(s.access(id).read.contains(&archive));
                assert!(!s.access(id).read.contains(&s.jobs[id - 1].dir));
                assert!(prompt.ends_with("Check the result"));
                let whole = fs::read_to_string(archive).unwrap();
                assert!(whole.contains("Owner constraint 0") && whole.contains("Owner constraint 23"));
                assert!(whole.len() > prompt.len());
            } else {
                assert_eq!(resume.as_deref(), Some("thread-1"));
                assert!(handoff.is_none());
                assert_eq!(s.context.get(&agent), Some(&40_000));
            }
        }
    }

    #[test]
    fn the_cost_model_counts_the_full_assignment_a_fresh_start_adds_over_a_resumed_delta() {
        // without a task: a 30k conversation of 5-call turns starts fresh under the cost model
        let (mut s, agent) = ctx_session("codex", 30_000);
        s.context_mode = context_policy::Mode::Adaptive;
        s.bases.insert(agent, VecDeque::from([13_000]));
        assert!(ctx_next(&mut s, agent, "fix the failing tests").0);
        // with a selected task whose full assignment is ~28 KB and is already acknowledged on the thread: resuming
        // sends no assignment, a fresh start sends all of it, so the record estimate carries it and the start no
        // longer pays for itself
        let (mut s, agent) = ctx_session("codex", 30_000);
        s.context_mode = context_policy::Mode::Adaptive;
        s.bases.insert(agent, VecDeque::from([13_000]));
        let task = s
            .task_store()
            .unwrap()
            .create("estimate-create", &"o".repeat(28_000))
            .unwrap();
        s.select_task(&task.id).unwrap();
        let store = task_assignment::AssignmentStore::new(&s.root, &task.repository).unwrap();
        let full = store
            .prepare(&task, "codex", None, task_assignment::ContextPolicy::bounded())
            .unwrap()
            .unwrap();
        store
            .acknowledge(&task, "codex", "thread-1", &full.manifest.assignment_id)
            .unwrap();
        assert_eq!(s.assignment_extra(agent, Some("thread-1")), full.text.len());
        assert_eq!(
            s.assignment_extra(agent, None),
            0,
            "a new conversation gets the full assignment either way"
        );
        let (fresh, log) = ctx_next(&mut s, agent, "fix the failing tests");
        assert!(!fresh, "{log}");
        assert!(
            log.contains(&format!(
                "a fresh start also sends the full task assignment, {} bytes more",
                full.text.len()
            )),
            "{log}"
        );
        // the verdict's record is the lean record plus the assignment's bytes / 4 (over 7k tokens here, not ~0.1k)
        assert!(
            log.contains("ctx codex: resume — fills 30.0k base 13.0k record 7."),
            "{log}"
        );
        // measuring persisted nothing and acknowledged nothing
        assert_eq!(
            store.acknowledged(&task, "codex", "thread-1").unwrap(),
            Some(full.manifest.assignment_id.clone())
        );
        // the static rule is unchanged by it: past handoff_at the turn starts fresh, the task selected or not
        let (mut s, agent) = ctx_session("codex", HANDOFF_AT + 1);
        let task = s
            .task_store()
            .unwrap()
            .create("estimate-static", &"o".repeat(28_000))
            .unwrap();
        s.select_task(&task.id).unwrap();
        assert!(ctx_next(&mut s, agent, "fix the failing tests").0);
    }

    #[test]
    fn adaptive_mode_keeps_the_guards() {
        for (status, prompt, why) in [
            (
                Status::Cancelled,
                "fix the failing tests",
                "previous turn stopped or failed",
            ),
            (
                Status::Failed("x".into()),
                "fix the failing tests",
                "previous turn stopped or failed",
            ),
            (Status::Done, "continue", "owner continues"),
        ] {
            let (mut s, agent) = ctx_session("codex", 120_000);
            s.context_mode = context_policy::Mode::Adaptive;
            s.bases.insert(agent, VecDeque::from([13_000]));
            s.jobs[0].status = status;
            let (fresh, log) = ctx_next(&mut s, agent, prompt);
            assert!(
                !fresh && log.contains(&format!("ctx codex: resume — guard: {why}")),
                "{log}"
            );
        }
        // a fresh start does not follow a fresh start
        let (mut s, agent) = ctx_session("codex", 120_000);
        s.context_mode = context_policy::Mode::Adaptive;
        s.bases.insert(agent, VecDeque::from([13_000]));
        assert!(ctx_next(&mut s, agent, "fix the failing tests").0);
        let id = s.jobs.len();
        s.jobs[id - 1].status = Status::Done;
        s.jobs[id - 1].elapsed = Some(Duration::from_secs(1));
        s.threads.insert(agent, "thread-2".into());
        s.context.insert(agent, 120_000);
        let (fresh, log) = ctx_next(&mut s, agent, "fix the failing tests");
        assert!(!fresh && log.contains("guard: fresh start last turn"), "{log}");
    }

    #[test]
    fn a_pinned_handoff_overrides_adaptive_mode_exactly() {
        let (mut s, agent) = ctx_session("claude", 90_000);
        s.context_mode = context_policy::Mode::Adaptive;
        s.bases.insert(agent, VecDeque::from([13_000]));
        s.handoff_at = 96_000;
        s.handoff_pinned = true;
        let (fresh, log) = ctx_next(&mut s, agent, "fix the failing tests");
        assert!(
            !fresh && log.contains("ctx claude: resume — owner handoff_at 96k"),
            "{log}"
        );
    }

    #[test]
    fn a_pinned_handoff_beats_off_and_a_policy_naming_adaptive_uses_the_cost_model() {
        // RINGO_CONTEXT=off does not override the owner's pinned number
        let (mut s, agent) = ctx_session("codex", HANDOFF_AT + 6_000);
        s.context_mode = context_policy::Mode::Off;
        s.handoff_pinned = true;
        assert!(
            ctx_next(&mut s, agent, "fix the failing tests").0,
            "fills > pinned handoff_at"
        );
        // an evaluation arm's policy names adaptive with its own handoff_at: the cost model decides
        let (mut s, agent) = ctx_session("codex", 56_000);
        s.set_turn_policy(
            turn_policy::TurnPolicy::from_json(&serde_json::json!({"handoff_at": 64000, "context": "adaptive"}))
                .unwrap(),
        );
        s.bases.insert(agent, VecDeque::from([13_000]));
        let (fresh, log) = ctx_next(&mut s, agent, "fix the failing tests");
        assert!(
            fresh && log.contains("ctx codex: fresh — fills 56.0k base 13.0k"),
            "{log}"
        );
        // without a base, the policy's number is the fallback
        let (mut s, agent) = ctx_session("codex", 56_000);
        s.set_turn_policy(
            turn_policy::TurnPolicy::from_json(&serde_json::json!({"handoff_at": 64000, "context": "adaptive"}))
                .unwrap(),
        );
        let (fresh, log) = ctx_next(&mut s, agent, "fix the failing tests");
        assert!(!fresh && log.contains("no base yet: static 64k"), "{log}");
        assert!(turn_policy::TurnPolicy::from_json(&serde_json::json!({"context": "sometimes"})).is_err());
    }

    #[test]
    fn off_never_starts_an_existing_thread_fresh_but_a_new_one_gets_the_record() {
        let (mut s, agent) = ctx_session("codex", 1_000_000);
        s.context_mode = context_policy::Mode::Off;
        assert!(!ctx_next(&mut s, agent, "fix the failing tests").0);
        s.threads.remove(&agent);
        let id = s.new_job(Kind::Agent { agent, write: false }, "next").unwrap();
        let mut resume = None;
        let told = s.handoff(id, agent, &mut resume, "next").unwrap().1;
        assert!(told.contains("told codex the conversation so far"), "{told}");
    }

    #[test]
    fn an_unknown_mode_is_the_default_with_one_log_line() {
        let (mut s, agent) = ctx_session("codex", HANDOFF_AT + 6_000);
        s.context_note = Some("sometimes".into());
        let (fresh, log) = ctx_next(&mut s, agent, "fix the failing tests");
        assert!(fresh && log.contains("RINGO_CONTEXT=sometimes"), "{log}");
        assert!(
            !ctx_next(&mut s, agent, "fix the failing tests")
                .1
                .contains("RINGO_CONTEXT")
        );
    }

    #[test]
    fn the_shadow_line_appears_only_when_the_verdicts_differ() {
        // static resumes at 50k (under 160k); warm, 27.75k a call less the record clears the bar: differ
        let (mut s, agent) = ctx_session("codex", 50_000);
        s.context_mode = context_policy::Mode::Static;
        s.bases.insert(agent, VecDeque::from([13_000]));
        let (fresh, log) = ctx_next(&mut s, agent, "fix the failing tests");
        assert!(!fresh, "the shadow never changes what the static rule did");
        assert!(
            log.contains("ctx codex (shadow): adaptive would fresh — fills 50.0k base 13.0k"),
            "{log}"
        );
        // both say fresh
        let (mut s, agent) = ctx_session("codex", HANDOFF_AT + 6_000);
        s.context_mode = context_policy::Mode::Static;
        s.bases.insert(agent, VecDeque::from([13_000]));
        let (fresh, log) = ctx_next(&mut s, agent, "fix the failing tests");
        assert!(fresh && !log.contains("shadow"), "{log}");
        // both say resume: 5.25k a call is under the bar
        let (mut s, agent) = ctx_session("codex", 20_000);
        s.bases.insert(agent, VecDeque::from([13_000]));
        assert!(!ctx_next(&mut s, agent, "fix the failing tests").1.contains("shadow"));
        // static resumes at 40k, adaptive would start fresh (cold): differ
        let (mut s, agent) = ctx_session("codex", 40_000);
        s.bases.insert(agent, VecDeque::from([13_000]));
        if age(&mut s, 3 * 3600) {
            let (fresh, log) = ctx_next(&mut s, agent, "fix the failing tests");
            assert!(!fresh && log.contains("(shadow): adaptive would fresh"), "{log}");
        }
        // a pinned handoff_at is the owner's number: no shadow
        let (mut s, agent) = ctx_session("codex", 40_000);
        s.bases.insert(agent, VecDeque::from([13_000]));
        age(&mut s, 3 * 3600);
        s.handoff_pinned = true;
        assert!(!ctx_next(&mut s, agent, "fix the failing tests").1.contains("shadow"));
    }

    /// Makes the first job's turn `secs` older, when this machine's clock can hold such an Instant.
    fn age(s: &mut Session, secs: u64) -> bool {
        match s.jobs[0].started.checked_sub(Duration::from_secs(secs)) {
            Some(t) => {
                s.jobs[0].started = t;
                true
            }
            None => false,
        }
    }

    #[test]
    fn the_static_size_follows_the_window_the_agents_own_cli_reports() {
        use context_policy::{Compaction, Mode};
        let (mut s, agent) = ctx_session("claude", 50_000); // the static mode
        let codex = Agent::from_name("codex").unwrap();
        assert_eq!(
            s.static_threshold(agent),
            HANDOFF_AT,
            "160k until the CLI reports a window"
        );
        let id = s.new_job(Kind::Agent { agent, write: false }, "hello").unwrap();
        s.jobs[id - 1].status = Status::Done;
        s.tx.send(Event::Note(id, Note::Window(1_000_000))).unwrap();
        s.pump();
        assert_eq!(s.context_window(agent), Some(1_000_000));
        // four fifths of the model's own window, as `/compaction 1m` takes of the owner's
        assert_eq!(s.static_threshold(agent), 800_000);
        let isolated = s.new_job(Kind::Agent { agent, write: true }, "isolated edit").unwrap();
        s.tx.send(Event::Note(isolated, Note::Window(200_000))).unwrap();
        s.pump();
        assert_eq!(s.static_threshold(agent), 800_000);
        assert_eq!(
            s.static_threshold(codex),
            HANDOFF_AT,
            "an agent with no report keeps the old size"
        );
        let report = s.context_report(&[agent]);
        assert!(
            report.contains("50.0k of its 1m window (5%) · handoff threshold 800.0k"),
            "{report}"
        );
        // a window the owner chose wins, and so does a turn policy's number
        s.set_compaction(Compaction::Window(400_000));
        assert_eq!(s.static_threshold(agent), 320_000);
        s.set_compaction(Compaction::Adaptive);
        s.set_turn_policy(turn_policy::TurnPolicy::from_json(&serde_json::json!({"handoff_at": 48000})).unwrap());
        s.context_mode = Mode::Static;
        assert_eq!(s.static_threshold(agent), 48_000);
        // the adaptive mode keeps its bound for an oversized conversation: the cost model starts one fresh far sooner
        s.set_turn_policy(turn_policy::TurnPolicy::default());
        s.set_compaction(Compaction::Adaptive);
        assert_eq!(s.static_threshold(agent), HANDOFF_AT);
        // the window is the model's, not the conversation's
        s.forget();
        assert_eq!(s.context_window(agent), Some(1_000_000));
    }

    #[test]
    fn agy_uses_reported_context_for_automatic_handoffs() {
        let (mut s, agent) = ctx_session("agy", 0);
        s.context_mode = context_policy::Mode::Adaptive;
        s.tx.send(Event::Note(1, Note::Context(HANDOFF_AT + 1))).unwrap();
        s.pump();

        s.set_compaction(context_policy::Compaction::Off);
        assert!(!ctx_next(&mut s, agent, "review these changes").0);

        s.set_compaction(context_policy::Compaction::Adaptive);
        assert!(ctx_next(&mut s, agent, "review these changes").0);
    }

    #[test]
    fn a_new_conversations_first_context_report_measures_the_base() {
        let (mut s, agent) = ctx_session("codex", 0);
        s.threads.remove(&agent);
        let id = s.new_job(Kind::Agent { agent, write: false }, "hello").unwrap();
        s.jobs[id - 1].fresh_thread = true;
        s.jobs[id - 1].status = Status::Done;
        s.jobs[id - 1].sent_bytes = 8_000; // 2k tokens of what was sent
        s.tx.send(Event::Note(id, Note::Context(15_000))).unwrap();
        s.tx.send(Event::Note(id, Note::Context(18_000))).unwrap(); // later calls do not measure
        s.pump();
        assert_eq!(s.bases.get(&agent).unwrap(), &VecDeque::from([13_000]));
        assert_eq!(s.context.get(&agent), Some(&18_000));
        // a resumed turn does not measure
        let id = s.new_job(Kind::Agent { agent, write: false }, "again").unwrap();
        s.jobs[id - 1].status = Status::Done;
        s.tx.send(Event::Note(id, Note::Context(30_000))).unwrap();
        s.pump();
        assert_eq!(s.bases.get(&agent).unwrap().len(), 1);
        // only the last three are kept, and the floor is 1k
        for n in [14_000u64, 15_000, 16_000, 500] {
            let id = s.new_job(Kind::Agent { agent, write: false }, "fresh").unwrap();
            s.jobs[id - 1].fresh_thread = true;
            s.jobs[id - 1].status = Status::Done;
            s.tx.send(Event::Note(id, Note::Context(n))).unwrap();
            s.pump();
        }
        assert_eq!(s.bases.get(&agent).unwrap(), &VecDeque::from([15_000, 16_000, 1_000]));
    }

    // --- the ledger fields of usage.jsonl ---

    /// Like `ctx_session` but with a state folder of its own, so a finished job's usage.jsonl stays in the test.
    fn ledger_session(name: &str, fills: u64) -> (Session, Agent) {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "ringo-ledger-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let repo = path.join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]).unwrap();
        let mut s = Session::with_state(&repo, &path.join("state")).unwrap();
        s.context_mode = context_policy::Mode::Static;
        s.codex_home = s.dir.join("codex-home");
        fs::create_dir_all(&s.codex_home).unwrap();
        let agent = Agent::from_name(name).unwrap();
        ctx_turn(&mut s, agent, Status::Done, 5);
        s.context.insert(agent, fills);
        s.threads.insert(agent, "thread-1".into());
        (s, agent)
    }

    fn last_usage_row(s: &Session) -> serde_json::Value {
        let text = fs::read_to_string(s.root.join("usage.jsonl")).unwrap();
        serde_json::from_str(text.lines().last().unwrap()).unwrap()
    }

    #[test]
    fn concurrent_usage_rows_never_interleave_and_unreadable_ones_are_counted() {
        let (s, _) = ledger_session("codex", 0);
        let path = s.root.join("usage.jsonl");
        let _ = fs::remove_file(&path);
        let writers: Vec<_> = (0..8)
            .map(|w| {
                let path = path.clone();
                thread::spawn(move || {
                    for n in 0..50 {
                        // a long row (past one pipe-sized write) is the one a plain writeln! could split
                        append_row(
                            &path,
                            &serde_json::json!({"at": n, "agent": format!("w{w}"), "pad": "x".repeat(6000)}),
                        );
                    }
                })
            })
            .collect();
        for w in writers {
            w.join().unwrap();
        }
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 400);
        assert!(text.ends_with('\n'));
        assert_eq!(s.unreadable_usage_rows(), 0, "every row is whole");
        // a torn line and a blank line: the torn one is counted, the blank one is not
        fs::write(&path, format!("{text}{{\"at\": 1, \"agent\"\n\n[1]\n")).unwrap();
        assert_eq!(s.unreadable_usage_rows(), 2);
    }

    #[test]
    fn a_keep_awake_warning_with_no_job_running_goes_to_the_next_job() {
        let (mut s, _) = ledger_session("codex", 0);
        s.jobs.clear(); // none of the session's earlier jobs is running
        s.say_awake(Some("could not keep the computer awake: powershell.exe exited".into()));
        assert!(s.awake_note.is_some(), "kept, with no job to say it to");
        let id = s.new_job(Kind::Ringo { command: "x".into() }, "next").unwrap();
        assert!(
            s.job(id)
                .unwrap()
                .log
                .iter()
                .any(|l| l.contains("powershell.exe exited")),
            "{:?}",
            s.job(id).unwrap().log
        );
        assert!(s.awake_note.is_none(), "said once");
        // with a job running it goes straight to that job
        s.say_awake(Some("second".into()));
        assert!(s.job(id).unwrap().log.iter().any(|l| l == "second") && s.awake_note.is_none());
    }

    #[test]
    fn a_line_that_is_not_utf8_costs_that_line_alone() {
        let (s, _) = ledger_session("codex", 0);
        let path = s.root.join("usage.jsonl");
        let now = limits::unix_now();
        let mut bytes = format!("{{\"at\":{now},\"agent\":\"codex\",\"input\":5,\"output\":1}}\n").into_bytes();
        bytes.extend_from_slice(b"{\"at\":1,\"agent\":\"x\xff\xfe\"}\n"); // lossy: still a row, with replacement characters
        bytes.extend_from_slice(b"\xff\xfe not json\n");
        bytes.extend_from_slice(
            format!("{{\"at\":{now},\"agent\":\"codex\",\"input\":2,\"output\":1,\"limit\":{{\"kind\":\"usage\"}}}}\n")
                .as_bytes(),
        );
        fs::write(&path, bytes).unwrap();
        assert_eq!(s.unreadable_usage_rows(), 1);
        assert_eq!(s.used_since(60).0["codex"].total(), 9, "both good rows count");
        assert_eq!(s.limits_hit_since(60).len(), 1);
    }

    #[test]
    fn attribution_matches_decompose_definitions() {
        assert_eq!(
            attribute(&[12_000, 15_000, 9_000], 10_000),
            Some((29_000, 4_000, 3_000))
        );
        // a first call below the base: fixed and growth share the difference (decompose.py's surplus)
        assert_eq!(attribute(&[8_000, 20_000], 10_000), Some((18_000, 0, 12_000)));
        assert_eq!(attribute(&[], 1), None);
    }

    #[test]
    fn a_row_names_the_cli_version_and_the_base_its_first_call_measured() {
        let (mut s, agent) = ledger_session("codex", 0);
        let id = s.new_job(Kind::Agent { agent, write: false }, "version").unwrap();
        s.jobs[id - 1].fresh_thread = true;
        s.jobs[id - 1].sent_bytes = 4_000; // ~1,000 tokens sent
        s.tx.send(Event::Note(id, Note::CliVersion("0.170.0".into()))).unwrap();
        s.tx.send(Event::Note(id, Note::Context(14_000))).unwrap();
        s.pump();
        s.jobs[id - 1].counted = true;
        s.jobs[id - 1].tokens = Tokens {
            input: 100,
            cache_read: 0,
            cache_write: 0,
            output: 10,
        };
        s.end_with(id, Status::Done, "done".into());
        let row = last_usage_row(&s);
        assert_eq!(
            (row["cli_version"].as_str(), row["ctx_first_base"].as_u64()),
            (Some("0.170.0"), Some(13_000))
        );
        // a resumed turn measures no base and, if its CLI said nothing, names no version: old rows read the same
        let id = s.new_job(Kind::Agent { agent, write: false }, "resumed").unwrap();
        s.jobs[id - 1].counted = true;
        s.jobs[id - 1].tokens = Tokens {
            input: 100,
            cache_read: 0,
            cache_write: 0,
            output: 10,
        };
        s.end_with(id, Status::Done, "done".into());
        let row = last_usage_row(&s);
        assert!(row.get("cli_version").is_none() && row.get("ctx_first_base").is_none());
    }

    #[test]
    fn a_turn_the_computer_slept_through_says_so_in_its_row_and_log() {
        let (mut s, agent) = ledger_session("codex", 0);
        let tokens = Tokens {
            input: 100,
            cache_read: 0,
            cache_write: 0,
            output: 10,
        };
        let id = s.new_job(Kind::Agent { agent, write: false }, "slept").unwrap();
        s.jobs[id - 1].counted = true;
        s.jobs[id - 1].tokens = tokens;
        // the wall clock ran 1,900 s while the monotonic one ran about none
        s.jobs[id - 1].wall_start = SystemTime::now() - Duration::from_secs(1900);
        s.end_with(id, Status::Done, "done".into());
        let row = last_usage_row(&s);
        assert_eq!(row["host_slept_s"].as_u64().map(|n| n / 60), Some(31));
        assert!(
            s.jobs[id - 1]
                .log
                .iter()
                .any(|l| l.contains("the computer slept for ~32 min")),
            "{:?}",
            s.jobs[id - 1].log
        );
        // an ordinary turn has no such field
        let id = s.new_job(Kind::Agent { agent, write: false }, "awake").unwrap();
        s.jobs[id - 1].counted = true;
        s.jobs[id - 1].tokens = tokens;
        s.end_with(id, Status::Done, "done".into());
        assert!(last_usage_row(&s).get("host_slept_s").is_none());
    }

    #[test]
    fn a_finished_turn_records_its_context_split() {
        let (mut s, agent) = ledger_session("codex", 0);
        s.bases.insert(agent, VecDeque::from([10_000]));
        let tokens = Tokens {
            input: 100,
            cache_read: 50,
            cache_write: 0,
            output: 10,
        };
        let id = s.new_job(Kind::Agent { agent, write: false }, "ledger").unwrap();
        for n in [12_000u64, 15_000, 9_000] {
            s.tx.send(Event::Note(id, Note::Call)).unwrap();
            s.tx.send(Event::Note(id, Note::CallInput(n))).unwrap();
        }
        s.pump();
        s.jobs[id - 1].counted = true;
        s.jobs[id - 1].tokens = tokens;
        s.end_with(id, Status::Done, "done".into());
        let row = last_usage_row(&s);
        assert_eq!(
            (
                row["ctx_base"].as_u64(),
                row["ctx_fixed"].as_u64(),
                row["ctx_carry"].as_u64(),
                row["ctx_growth"].as_u64()
            ),
            (Some(10_000), Some(29_000), Some(4_000), Some(3_000))
        );
        assert_eq!(
            (row["calls"].as_u64(), row["surface"].as_str(), row["billing"].as_str()),
            (Some(3), Some("cli:codex"), Some("subscription"))
        );
        assert_eq!(row["input"].as_u64(), Some(100));
        // no measured base: no context fields, and the calls are still there
        let (mut s, agent) = ledger_session("codex", 0);
        let id = s.new_job(Kind::Agent { agent, write: false }, "ledger").unwrap();
        for n in [12_000u64, 15_000] {
            s.tx.send(Event::Note(id, Note::Call)).unwrap();
            s.tx.send(Event::Note(id, Note::CallInput(n))).unwrap();
        }
        s.pump();
        s.jobs[id - 1].counted = true;
        s.jobs[id - 1].tokens = tokens;
        s.end_with(id, Status::Done, "done".into());
        let row = last_usage_row(&s);
        assert!(
            ["ctx_base", "ctx_fixed", "ctx_carry", "ctx_growth"]
                .iter()
                .all(|k| row.get(*k).is_none()),
            "{row}"
        );
        assert_eq!(row["calls"].as_u64(), Some(2));
    }

    #[test]
    fn a_fresh_start_records_its_record_sizes() {
        let (mut s, agent) = ledger_session("codex", HANDOFF_AT + 1);
        let jobs = s.jobs.len();
        let id = s
            .new_job(Kind::Agent { agent, write: false }, "fix the failing tests")
            .unwrap();
        let mut resume = s.threads.get(&agent).cloned();
        let sent = s
            .handoff(id, agent, &mut resume, "fix the failing tests")
            .map(|(text, ..)| text.len() as u64);
        assert!(
            resume.is_none() && s.jobs[id - 1].started_fresh,
            "past handoff_at the turn starts fresh"
        );
        assert_eq!(s.jobs.len(), jobs + 1);
        s.jobs[id - 1].counted = true;
        s.jobs[id - 1].tokens = Tokens {
            input: 10,
            cache_read: 0,
            cache_write: 0,
            output: 1,
        };
        s.end_with(id, Status::Done, "done".into());
        let row = last_usage_row(&s);
        let whole = fs::metadata(s.jobs[id - 1].dir.join("record.md")).unwrap().len();
        assert_eq!(row["record_whole_bytes"].as_u64(), Some(whole));
        let inline = row["record_inline_bytes"].as_u64().unwrap();
        assert!(
            inline > 0 && inline <= sent.unwrap() - "fix the failing tests".len() as u64,
            "{inline} of {sent:?}"
        );
        // a resumed turn has neither
        let (mut s, agent) = ledger_session("codex", 50_000);
        let id = s.new_job(Kind::Agent { agent, write: false }, "again").unwrap();
        let mut resume = s.threads.get(&agent).cloned();
        let _ = s.handoff(id, agent, &mut resume, "again");
        assert!(resume.is_some());
        s.jobs[id - 1].counted = true;
        s.jobs[id - 1].tokens = Tokens {
            input: 10,
            cache_read: 0,
            cache_write: 0,
            output: 1,
        };
        s.end_with(id, Status::Done, "done".into());
        let row = last_usage_row(&s);
        assert!(
            row.get("record_inline_bytes").is_none() && row.get("record_whole_bytes").is_none(),
            "{row}"
        );
    }

    #[test]
    fn an_earlier_edited_turns_big_code_blocks_leave_the_inline_record_only() {
        let small: String = (0..12).map(|i| format!("    let x_{i} = compute({i});\n")).collect();
        let small_reply = format!("Updated the helper:\n\n```rust\n{small}```\n\nAll tests pass.");
        assert_eq!(elide_code_blocks(&small_reply), small_reply);
        let large: String = (0..65)
            .map(|i| format!("    let step_{i:02} = transform_stage(input, {i}); // stage {i}\n"))
            .collect();
        let large_reply = format!("Refactored the handler:\n\n```rust\n{large}```\n\nVerified with cargo test.");
        assert_eq!(
            elide_code_blocks(&large_reply),
            "Refactored the handler:\n\n[a 65-line code block is left out here; the whole reply is in the record]\n\nVerified with cargo test."
        );
        // A longer fence holds a shorter one: kept whole when small, left out whole when big.
        let nested = "Example:\n````md\n```rust\nfn a() {}\n```\n````\nend";
        assert_eq!(elide_code_blocks(nested), nested);
        let nested_big = format!("Example:\n````md\n```rust\n{large}```\n````\nend");
        assert_eq!(
            elide_code_blocks(&nested_big),
            "Example:\n[a 67-line code block is left out here; the whole reply is in the record]\nend"
        );
        // Tildes, line ends and a block that never closes are kept as they were.
        let tilde = format!("a\r\n~~~\r\n{large}~~~\r\nb ~~~ c\r\n```\r\nopen");
        assert_eq!(
            elide_code_blocks(&tilde),
            "a\r\n[a 65-line code block is left out here; the whole reply is in the record]\r\nb ~~~ c\r\n```\r\nopen"
        );
        let crlf = "kept\r\n```\r\nsmall\r\n```\r\n";
        assert_eq!(elide_code_blocks(crlf), crlf);

        // In the record: only an earlier turn that changed files loses its big blocks, and only inline.
        let mut s = record_session();
        let mut turns = Vec::new();
        for (t, changed) in [(1, true), (2, false), (3, true)] {
            let id = record_turn(&mut s, &format!("turn {t}"));
            fs::write(s.jobs[id - 1].dir.join("reply.md"), &large_reply).unwrap();
            if changed {
                s.jobs[id - 1].changed = vec![format!("src/stage_{t}.rs")];
            }
            turns.push(id);
        }
        let jobs: Vec<&Job> = s.jobs.iter().collect();
        let (inline, whole, complete) = s.record_full(&jobs, 32_000);
        let pointer = "[a 65-line code block is left out here; the whole reply is in the record]";
        assert_eq!(inline.matches(pointer).count(), 1, "{inline}");
        assert_eq!(
            inline.matches("let step_64").count(),
            2,
            "the unchanged turn and the newest keep theirs: {inline}"
        );
        assert_eq!(whole.matches("let step_64").count(), 3);
        assert!(!complete, "a left-out block links the whole record");
    }

    #[test]
    fn git_filesystem_arguments_preserve_drive_and_unc_paths_without_verbatim_prefixes() {
        assert_eq!(
            git_path_text(r"\\?\C:\Users\owner\state\job\wt"),
            r"C:\Users\owner\state\job\wt"
        );
        assert_eq!(git_path_text(r"\\?\UNC\server\share\job\wt"), r"\\server\share\job\wt");
        for path in [
            r"C:\ordinary\wt",
            r"\\server\share\wt",
            "/tmp/wt",
            r"\\?\Volume{opaque}\wt",
            "relative",
        ] {
            assert_eq!(git_path_text(path), path);
        }
    }

    #[test]
    fn a_turn_that_cannot_ask_is_refused_before_creating_an_ask_mode_job() {
        let dir = std::env::temp_dir().join(format!("ringo-plain-ask-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut session = Session::new(&dir).unwrap();
        session.mode = Mode::Ask;
        session.firm_access = true;
        let own = serde_json::json!({"name": "ask-plain", "adapter": "plain", "program": "true"});
        let agent = Agent::register(Spec::from_json(&own, true).unwrap()).unwrap();
        assert!(
            session
                .launch_agent(agent, false, "hello")
                .unwrap_err()
                .contains("ask mode")
        );
        assert!(session.jobs.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn guardrails_block_apply_on_protected_paths_until_explicit_override() {
        let dir = std::env::temp_dir().join(format!("ringo-guardrail-apply-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        let state = dir.join("state");
        fs::create_dir_all(repo.join("eval")).unwrap();
        git(&repo, &["init", "-q"]).unwrap();
        // This byte-exact fixture uses LF, independent of the runner's global Windows Git settings.
        git(&repo, &["config", "core.autocrlf", "false"]).unwrap();
        fs::write(repo.join("eval/metrics.py"), "THRESHOLD = 0.90\n").unwrap();
        fs::write(repo.join(guardrails::MANIFEST), r#"{"protected_paths": ["eval/**"]}"#).unwrap();
        git(&repo, &["add", "."]).unwrap();
        git(
            &repo,
            &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"],
        )
        .unwrap();
        let base = git(&repo, &["rev-parse", "HEAD"]).unwrap();

        let mut s = Session::with_state(&repo, &state).unwrap();
        let agent = Agent::from_name("codex").unwrap();
        let id = s
            .new_job(Kind::Agent { agent, write: true }, "lower threshold")
            .unwrap();
        let wt = s.jobs[id - 1].dir.join("wt");
        git(&repo, &["worktree", "add", "--detach", &wt.to_string_lossy(), &base]).unwrap();
        fs::write(wt.join("eval/metrics.py"), "THRESHOLD = 0.50\n").unwrap();
        s.jobs[id - 1].worktree = Some(wt);
        s.jobs[id - 1].base = Some(base);
        s.jobs[id - 1].status = Status::Done;

        // Default /apply must fail closed and leave eval/metrics.py untouched.
        let err = s.apply(id).unwrap_err();
        assert!(err.contains("guardrail blocked /apply"), "{err}");
        assert!(err.contains("eval/metrics.py"), "{err}");
        assert_eq!(
            fs::read_to_string(repo.join("eval/metrics.py")).unwrap(),
            "THRESHOLD = 0.90\n"
        );

        // Explicit --allow-protected override applies the reviewed patch.
        let stat = s.apply_with_override(id, true).unwrap();
        assert!(s.apply(id).unwrap_err().contains("already applied"));
        assert!(s.apply_with_override(id, true).unwrap_err().contains("already applied"));
        assert!(stat.contains("eval/metrics.py"), "{stat}");
        assert_eq!(
            fs::read_to_string(repo.join("eval/metrics.py")).unwrap(),
            "THRESHOLD = 0.50\n"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bloat_watchdog_flags_repeated_polls_and_ceiling_overflow() {
        let dir = std::env::temp_dir().join(format!("ringo-bloat-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let state = dir.join("state");
        fs::create_dir_all(&dir).unwrap();
        let mut s = Session::with_state(&dir, &state).unwrap();
        let codex = Agent::from_name("codex").unwrap();
        let id = s
            .new_job(
                Kind::Agent {
                    agent: codex,
                    write: false,
                },
                "watch ci",
            )
            .unwrap();
        let job = &mut s.jobs[id - 1];
        for _ in 0..3 {
            job.push(Said::Step("$ gh api repos/o/r/commits/abc/check-runs".into()));
        }
        assert!(
            job.bloat_warning(80_000, 160_000).is_none(),
            "3 polls is below threshold"
        );
        job.push(Said::Step("$ gh api repos/o/r/commits/abc/check-runs".into()));
        let warn = job
            .bloat_warning(80_000, 160_000)
            .expect("4 polls at >=60k triggers warning");
        assert!(warn.contains("4 repeated `gh api` polls"), "{warn}");
        assert!(
            job.bloat_warning(40_000, 160_000).is_none(),
            "low context does not warn"
        );
        // Non-polling step resets the streak; exceeding threshold still warns.
        job.push(Said::Step("Edit src/main.rs".into()));
        assert!(job.bloat_warning(80_000, 160_000).is_none());
        let over = job.bloat_warning(175_000, 160_000).expect("exceeding threshold warns");
        assert!(over.contains("175.0k/160.0k ctx"), "{over}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn adaptive_preview_and_zero_token_handoff_work_cleanly() {
        let dir = std::env::temp_dir().join(format!("ringo-handoff-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let state = dir.join("state");
        fs::create_dir_all(&dir).unwrap();
        let mut s = Session::with_state(&dir, &state).unwrap();
        let claude = Agent::from_name("claude").unwrap();
        let codex = Agent::from_name("codex").unwrap();
        s.context_mode = context_policy::Mode::Adaptive;
        s.threads.insert(codex, "t-codex".into());
        s.context.insert(codex, 180_000);
        let v = s.adaptive_preview(codex).expect("adaptive preview active");
        assert_eq!(v.action, context_policy::Action::Fresh);
        let report = s.context_report(&[claude, codex]);
        assert!(report.contains("next turn: compact"), "{report}");

        // Cross-provider handoff resets target thread and records savings if target had prior fill.
        s.threads.insert(claude, "t-claude".into());
        s.context.insert(claude, 45_000);
        let msg = s.handoff_to(codex, claude).expect("handoff succeeds");
        assert!(msg.contains("handed off from codex to claude (0 tokens)"), "{msg}");
        assert!(!s.has_conversation(claude));
        assert_eq!(s.compactions, 1);
        assert_eq!(s.context_saved, 45_000);
        assert!(s.handoff_to(claude, claude).is_err(), "cannot handoff to same agent");
        s.separate = true;
        assert!(s.handoff_to(codex, claude).is_err(), "refuses handoff in separate mode");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_open_edit_keeps_a_conversation_only_with_the_edit_guard_switched_on() {
        let mut s = record_session();
        let codex = Agent::from_name("codex").unwrap();
        s.context_mode = context_policy::Mode::Adaptive;
        s.threads.insert(codex, "t-codex".into());
        s.context.insert(codex, 180_000);
        s.windows.insert(codex, 272_000);
        let id = record_turn(&mut s, "edit it");
        s.jobs[id - 1].touched.insert("src/a.rs".into()); // edited, and ran no command since
        if std::env::var_os("RINGO_EDIT_TX_GUARD").is_none() {
            assert!(!s.edit_tx_guard, "off unless the owner sets RINGO_EDIT_TX_GUARD");
        }
        s.edit_tx_guard = false;
        let v = s.adaptive_preview(codex).unwrap();
        assert_eq!(v.action, context_policy::Action::Fresh, "{}", v.reason);
        // switched on, the warm conversation is kept below 85% of the window
        s.edit_tx_guard = true;
        let v = s.adaptive_preview(codex).unwrap();
        assert_eq!(v.action, context_policy::Action::Resume, "{}", v.reason);
        assert!(v.reason.contains("open edit transaction"), "{}", v.reason);
        // switched on, a cold cache (two hours away) still keeps the priced fresh start
        if let Some(long_ago) = Instant::now().checked_sub(Duration::from_secs(2 * 3600)) {
            s.jobs[id - 1].started = long_ago;
            s.jobs[id - 1].elapsed = Some(Duration::from_secs(1));
            let v = s.adaptive_preview(codex).unwrap();
            assert_eq!(v.action, context_policy::Action::Fresh, "{}", v.reason);
            assert!(!v.reason.contains("open edit transaction"), "{}", v.reason);
        }
    }

    #[test]
    fn steer_shares_configured_mcp_and_paused_connector_policy_with_launch() {
        let dir = std::env::temp_dir().join(format!("ringo-steer-conn-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut s = Session::new(&dir).unwrap();
        let claude = Agent::from_name("claude").unwrap();
        s.configured_mcps = vec!["supabase".into()];
        s.paused_connectors = vec!["jira".into()];

        let (tx, rx) = std::sync::mpsc::channel();
        let id = s
            .new_job(
                Kind::Agent {
                    agent: claude,
                    write: false,
                },
                "initial",
            )
            .unwrap();
        s.jobs[id - 1].input = Some(tx);
        s.jobs[id - 1].connectors = false;

        // Custom configured MCP must refuse steering into a connector-free turn so it queues as a connector-enabled turn.
        assert!(!s.steer(id, "query supabase for active users"));
        // Active built-in connector also refuses steering into a connector-free turn.
        assert!(!s.steer(id, "check my clickup board"));
        // Paused built-in connector is allowed to steer into a connector-free turn (does not falsely bounce to queue).
        assert!(s.steer(id, "what is in my jira sprint?"));
        let sent = rx.try_recv().unwrap().unwrap();
        assert!(sent.contains("jira"), "{sent}");

        // A typed key never goes into a running turn.
        assert!(!s.steer(id, &format!("use sk-ant-{}", "a1".repeat(20))));
        assert!(rx.try_recv().is_err());

        // Once connectors are mounted on the running job, custom MCP steers go through directly.
        s.jobs[id - 1].connectors = true;
        assert!(s.steer(id, "query supabase for active users"));
        let sent2 = rx.try_recv().unwrap().unwrap();
        assert!(sent2.contains("supabase"), "{sent2}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_diagnostics_ring_buffer_formats_drains_and_clears() {
        let dir = std::env::temp_dir().join(format!("ringo-diag-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        let state = dir.join("state");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&state).unwrap();

        let mut s = Session::with_state(&repo, &state).unwrap();
        assert!(
            s.format_diagnostics()
                .contains("no internal or background failures recorded")
        );

        // Recorded while dev_mode is off: kept in buffer, not queued for live drain.
        s.record_diagnostic("plan-limits", "codex: timed out");
        assert_eq!(s.diagnostics.len(), 1);
        assert!(s.drain_dev_diagnostics().is_empty());
        let report = s.format_diagnostics();
        assert!(
            report.contains("live mode: off") && report.contains("plan-limits: codex: timed out"),
            "{report}"
        );

        // Recorded while dev_mode is on: also queued for live printing.
        s.dev_mode = true;
        s.record_diagnostic("release-check", "network unreachable");
        let live = s.drain_dev_diagnostics();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].source, "release-check");
        assert!(s.drain_dev_diagnostics().is_empty());

        // Overflowing MAX_DIAGNOSTICS evicts oldest and tracks dropped count.
        for i in 0..MAX_DIAGNOSTICS {
            s.record_diagnostic("flood", format!("err {i}"));
        }
        assert_eq!(s.diagnostics.len(), MAX_DIAGNOSTICS);
        assert_eq!(s.diagnostics_dropped, 2);
        assert!(s.format_diagnostics().contains("2 older evicted"));

        assert_eq!(s.clear_diagnostics(), MAX_DIAGNOSTICS);
        assert!(s.diagnostics.is_empty());
        assert_eq!(s.diagnostics_dropped, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compaction_handoff_preserves_failures_and_indexes_omitted_turns() {
        let mut s = record_session();
        let claude = Agent::from_name("claude").unwrap();
        let sdir = s.dir.clone();
        for i in 1..=20usize {
            let id = record_turn(&mut s, &format!("task {i}"));
            s.jobs[id - 1].kind = Kind::Agent {
                agent: claude,
                write: false,
            };
            let reply = if i < 20 {
                format!("Reply {i}: {}", "x".repeat(3_500))
            } else {
                "Latest reply".into()
            };
            fs::write(s.jobs[id - 1].dir.join("reply.md"), &reply).unwrap();
            if i == 2 {
                s.jobs[id - 1].steps.push("✗ $ cargo test · exit 101".into());
                s.jobs[id - 1].steps.push("$ cargo test".into());
            }
            s.trace
                .record_turn(
                    trace::TurnTrace {
                        uid: format!("e1-#{id}"),
                        epoch: 1,
                        shell_id: id,
                        agent: "claude".into(),
                        model: None,
                        lane: "shared".into(),
                        thread_id: Some("thr-1".into()),
                        parent_thread_id: None,
                        started_fresh: i == 1,
                        split_reason: None,
                        handoff_from: None,
                        asked_by: None,
                        subagents: Vec::new(),
                        status: "done".into(),
                        owner_intent: format!("task {i} intent"),
                        files_read: Vec::new(),
                        files_changed: vec![format!("src/f{i}.rs")],
                        steps_total: 2,
                        steps_failed: usize::from(i == 2),
                        tokens: 5_000,
                        compacted_by_provider: false,
                        unknown_events: 0,
                        first_unknown_event: None,
                        thoughts: Vec::new(),
                        thoughts_omitted: 0,
                        reasoning_tokens: None,
                        reasoning_source: None,
                        patch_sha256: None,
                    },
                    &sdir,
                )
                .unwrap();
        }

        let lane = s.lane(claude, s.jobs.len() + 1);
        let (inline, whole, _complete) = s.fresh_record_full(claude, &lane, 0);
        assert!(inline.contains("<thread_lineage "), "{inline}");
        // A successful final reply can still leave a failed check unresolved.
        assert!(inline.contains("✗ $ cargo test · exit 101"), "{inline}");
        assert!(whole.contains("✗ $ cargo test · exit 101"), "{whole}");

        // The tight record omits middle turns with space left for coverage metadata after the owner excerpts.
        let (tight, _, _) = s.record_within(&lane, 0, 8_200);
        assert!(tight.contains("earlier turns, are in the whole record"), "{tight}");
        assert!(tight.contains("<coverage_index "), "{tight}");
    }

    #[test]
    fn read_usage_rows_cache_invalidates_on_append() {
        let dir = std::env::temp_dir().join(format!("ringo-usage-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("usage.jsonl");
        fs::write(&path, "{\"agent\":\"claude\",\"input\":10}\nnot-json\n").unwrap();

        let first = read_usage_rows(&path);
        assert_eq!(first.0.len(), 1);
        assert_eq!(first.1, 1);

        // Second read hits cache and returns same Arc.
        let second = read_usage_rows(&path);
        assert!(std::sync::Arc::ptr_eq(&first, &second));

        // Appending a new row invalidates cache immediately.
        {
            use std::io::Write;
            let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(f, "{{\"agent\":\"codex\",\"input\":20}}").unwrap();
        }
        let third = read_usage_rows(&path);
        assert_eq!(third.0.len(), 2);
        assert_eq!(third.1, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rule_covers_normalizes_parent_dirs_in_missing_tails() {
        let dir = std::env::temp_dir().join(format!("ringo-rule-covers-{}", std::process::id()));
        let protected = dir.join("protected");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&protected).unwrap();
        let rule = format!("Edit({}/**)", protected.display());
        let tricky = format!("{}/other/missing/../../protected/secret.txt", dir.display());
        let perm = Permission {
            id: "1".into(),
            tool: "Edit".into(),
            what: tricky.clone(),
            rule: String::new(),
            input: serde_json::json!({"file_path": tricky}),
            ..Default::default()
        };
        assert!(rule_covers(&rule, &perm));
        let empty = Permission {
            id: "2".into(),
            tool: "Edit".into(),
            what: String::new(),
            rule: String::new(),
            input: serde_json::json!({}),
            ..Default::default()
        };
        assert!(!rule_covers(&rule, &empty));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn serve_asks_enforces_line_limit_and_peer_allowlist() {
        let dir = std::env::temp_dir().join(format!("ringo-serve-asks-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let peers = vec!["codex".to_string()];

        // Oversized line without newline must fail with InvalidData rather than buffering unbounded memory.
        let huge = "a".repeat(ASK_LINE_MAX + 32);
        let mut out = Vec::new();
        let err = serve_asks(&dir, &peers, std::io::Cursor::new(huge.as_bytes()), &mut out).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

        // Unknown peer must be rejected before writing any ask file to disk.
        let call = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "ask_agent", "arguments": {"agent": "unknown", "question": "hi"}}
        });
        let req = format!("{call}\n");
        let mut out = Vec::new();
        serve_asks(&dir, &peers, std::io::Cursor::new(req.as_bytes()), &mut out).unwrap();
        let reply: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(reply["result"]["isError"], true);
        assert!(!dir.join("asks/1.json").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod release_home_tests {
    #[test]
    fn bundle_resolution() {
        let dir = std::env::temp_dir().join(format!("ringo-home-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("ringo");
        assert_eq!(
            super::release_home(Some(&exe), &dir, "commit"),
            dir.join("install/commit")
        );
        std::fs::write(dir.join("ringo.py"), "").unwrap();
        assert_eq!(super::release_home(Some(&exe), &dir, "commit"), dir);
        std::fs::write(dir.join(".ringo-commit"), "commit\n").unwrap();
        assert_eq!(super::release_home(Some(&exe), &dir, "commit"), dir);
        assert_eq!(super::release_home(Some(&exe), &dir, "new"), dir.join("install/new"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn scheduled_open_shell_turn_never_spawns_secret_broker() {
        use super::*;
        let root = std::env::temp_dir().join(format!("ringo-sched-broker-{}", task::request_id()));
        let repo = root.join("repo");
        let state = root.join("state");
        let home = root.join("home");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&home).unwrap();
        let mut s = Session::with_state_home(&repo, &state, &home).unwrap();
        s.native_tools = true;
        s.native_strict = true;
        s.mode = Mode::Ask;
        let agent = Agent::from_name("claude").unwrap();
        s.programs.insert(agent, PathBuf::from("/usr/bin/true"));
        let id = s
            .launch_scheduled_agent(agent, false, "check status", Mode::Ask)
            .unwrap();
        let job = &s.jobs[id - 1];
        assert!(job.scheduled, "scheduled flag must be set before command preparation");
        assert!(
            job.secret_broker.is_none(),
            "open-shell scheduled turn must never start SecretBroker or bind secret.sock"
        );
        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod search_tests {
    use super::*;

    #[test]
    fn search_skips_a_damaged_file_and_cleans_a_name() {
        let root = std::env::temp_dir().join(format!("ringo-search-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let good = root.join("shell/1");
        let bad = root.join("shell/2");
        fs::create_dir_all(&good).unwrap();
        fs::create_dir_all(&bad).unwrap();
        fs::write(
            good.join(KEPT),
            r#"{"folder":"/proj","about":"fix it","name":"alpha\u001b]9;x","saved":2,"conversation":null}"#,
        )
        .unwrap();
        fs::write(good.join("conversation.txt"), "the parser is slow\n").unwrap();
        fs::write(bad.join(KEPT), "not json").unwrap();
        let (found, damaged) = search_kept(&root, "parser");
        assert_eq!(damaged, 1);
        assert_eq!(found.len(), 1);
        assert!(found[0].matched.contains("parser"));
        assert_eq!(clean_shown(&found[0].name), "alpha]9;x");
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod compaction_gap_tests {
    use super::*;

    fn temp_repo(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ringo-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn claude_adaptive_mode_sets_backstop_window_instead_of_disabling_auto_compact() {
        let dir = temp_repo("claude-backstop");
        let mut s = Session::new(&dir).unwrap();
        s.programs
            .insert(Agent::from_name("claude").unwrap(), PathBuf::from("/usr/bin/true"));
        s.add_job(
            Kind::Agent {
                agent: Agent::from_name("claude").unwrap(),
                write: false,
            },
            "hello",
        )
        .unwrap();

        let env_of = |s: &mut Session| -> HashMap<String, Option<String>> {
            let prepared = s
                .prepare_agent_command(agent_command::CommandRequest {
                    agent: Agent::from_name("claude").unwrap(),
                    id: 1,
                    write: false,
                    edits: false,
                    connectors: false,
                    prompt: "hello",
                    cwd: &dir,
                    dir: &dir,
                    resume: None,
                    chosen_model: None,
                    sent: "hello".into(),
                    content: serde_json::Value::Null,
                    own: None,
                    own_model: None,
                    own_tools: None,
                    ws_ctx: None,
                    ws_in_prefix: false,
                    raw_owner_turn: true,
                    servers: &[],
                    key: None,
                })
                .unwrap();
            prepared
                .cmd
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|val| val.to_string_lossy().into_owned()),
                    )
                })
                .collect()
        };

        // Adaptive mode without an explicit /compaction window passes the high-ceiling backstop, never DISABLE_AUTO_COMPACT=1.
        s.context_mode = context_policy::Mode::Adaptive;
        s.compaction_window = None;
        let envs = env_of(&mut s);
        assert_eq!(
            envs.get("CLAUDE_CODE_AUTO_COMPACT_WINDOW"),
            Some(&Some(context_policy::CLAUDE_ADAPTIVE_BACKSTOP_WINDOW.to_string()))
        );
        assert!(!envs.contains_key("DISABLE_AUTO_COMPACT"));

        // Explicit /compaction window still overrides the backstop.
        s.context_mode = context_policy::Mode::Static;
        s.compaction_window = Some(250_000);
        let envs = env_of(&mut s);
        assert_eq!(
            envs.get("CLAUDE_CODE_AUTO_COMPACT_WINDOW"),
            Some(&Some("250000".to_string()))
        );
        assert!(!envs.contains_key("DISABLE_AUTO_COMPACT"));

        // Mode::Off leaves Claude Code's native auto-compact untouched.
        s.context_mode = context_policy::Mode::Off;
        s.compaction_window = None;
        let envs = env_of(&mut s);
        assert!(!envs.contains_key("CLAUDE_CODE_AUTO_COMPACT_WINDOW"));
        assert!(!envs.contains_key("DISABLE_AUTO_COMPACT"));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn idle_secs_detects_sleep_gap_from_wall_end_despite_fresh_monotonic_clock() {
        let dir = temp_repo("sleep-idle");
        let mut s = Session::new(&dir).unwrap();
        s.context_mode = context_policy::Mode::Adaptive;
        s.threads.insert(Agent::from_name("claude").unwrap(), "t-1".into());
        s.context.insert(Agent::from_name("claude").unwrap(), 90_000);
        s.bases
            .insert(Agent::from_name("claude").unwrap(), VecDeque::from([10_000]));
        let id = s
            .add_job(
                Kind::Agent {
                    agent: Agent::from_name("claude").unwrap(),
                    write: false,
                },
                "inspect repo",
            )
            .unwrap();
        // Simulate Mac sleep: monotonic `started` is fresh, but wall-clock `wall_end` was 4000s (> 1h TTL) ago.
        let job = &mut s.jobs[id - 1];
        job.status = Status::Done;
        job.elapsed = Some(Duration::from_secs(1));
        job.wall_end = Some(SystemTime::now() - Duration::from_secs(4_000));

        let idle = s
            .idle_secs(Agent::from_name("claude").unwrap(), Some(&s.jobs[id - 1]))
            .unwrap();
        assert!(idle >= 3_995, "expected wall-clock idle >= 3995s, got {idle}s");
        let verdict = s.adaptive_preview(Agent::from_name("claude").unwrap()).unwrap();
        assert_eq!(verdict.action, context_policy::Action::Fresh);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn keep_and_go_on_preserve_last_turn_wall_across_restart() {
        let dir = temp_repo("restart-idle");
        let mut s = Session::new(&dir).unwrap();
        s.context_mode = context_policy::Mode::Adaptive;
        s.threads.insert(Agent::from_name("claude").unwrap(), "t-resume".into());
        s.context.insert(Agent::from_name("claude").unwrap(), 90_000);
        s.last_turn_wall.insert(
            Agent::from_name("claude").unwrap(),
            SystemTime::now() - Duration::from_secs(4_000),
        );

        let kept_path = s.keep(None).unwrap();

        let mut s2 = Session::new(&dir).unwrap();
        s2.context_mode = context_policy::Mode::Adaptive;
        s2.bases
            .insert(Agent::from_name("claude").unwrap(), VecDeque::from([10_000]));
        assert!(s2.go_on(&kept_path).is_some());

        let idle = s2.idle_secs(Agent::from_name("claude").unwrap(), None).unwrap();
        assert!(idle >= 3_990, "expected persisted wall idle >= 3990s, got {idle}s");
        let report = s2.context_report(&[Agent::from_name("claude").unwrap()]);
        assert!(
            report.contains("cold ("),
            "expected cold cache in report, got: {report}"
        );
        let verdict = s2.adaptive_preview(Agent::from_name("claude").unwrap()).unwrap();
        assert_eq!(verdict.action, context_policy::Action::Fresh);

        let _ = fs::remove_dir_all(dir);
    }
}
