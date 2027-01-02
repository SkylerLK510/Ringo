//! Warm persistent subprocess pool for `claude` (`--input-format stream-json`) and `codex app-server`.
//!
//! Cuts turns 2+ Time-to-First-Token by keeping one initialized agent process alive per session
//! instead of cold-booting a new CLI process and TLS/WebSocket connection on every message.
//!
//! Guardrails:
//! - Launch fingerprint (`WarmKey`, `launch_fingerprint`): the program, folder, every argument and the
//!   environment the turn would have started with, an instructions file by its content. Any change (`/mode`,
//!   `/tier`, `/model`, `/connect web`, connectors, an allowed rule, an edited rules.md, CLAUDE.md or specialist
//!   file) starts a new process instead.
//! - A Claude process serves only the conversation it holds (`WarmSlot::session`); a turn that resumes another one
//!   starts a new process.
//! - Turns that can ask another agent stay cold: their ask server is bound to their own job folder.
//! - Host sleep/wake & idle detection (`assess_health`): detects wall-clock vs. monotonic jumps
//!   (>= 30s sleep) or long idle (>= 30m), recycles the warm process, and warns the user explicitly.
//! - Session reset guardrail: `recycle()` tears down warm Claude sessions on `/compact`, `/clear`,
//!   model switches, or fresh-start handoffs (Codex `app-server` is natively multi-thread).
//! - One owner reaps and signals: the reader thread. A child is signalled only while it has not been reaped, and a
//!   retired one gets its input closed, a grace period, then a stop.
//! - Escape hatch: `RINGO_WARM=0` disables warm pooling immediately.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::framing;
use crate::parse::{Note, Parser, Style};
use crate::{Agent, Event, EventLog, Gate, RetryWatch, Status, stop_group};

/// Wall-clock jump beyond monotonic time that signals the host slept (e.g. lid closed).
pub const WARM_SLEEP_LIMIT: Duration = Duration::from_secs(30);
/// Idle duration after which a warm process is recycled to avoid stale TLS/OAuth state.
pub const WARM_IDLE_LIMIT: Duration = Duration::from_secs(30 * 60);
/// How long a retired process has to exit by itself once its input closes, before it is stopped.
const RETIRE_GRACE: Duration = Duration::from_secs(2);

/// Returns false when the user explicitly opted out via `RINGO_WARM=0`.
pub fn enabled() -> bool {
    std::env::var("RINGO_WARM").map(|v| v.trim() != "0").unwrap_or(true)
}

/// Idle TTL for warm subprocesses (`RINGO_WARM_IDLE_SECS` override, default `WARM_IDLE_LIMIT`).
pub fn idle_limit() -> Duration {
    std::env::var("RINGO_WARM_IDLE_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&secs| secs > 0)
        .map(Duration::from_secs)
        .unwrap_or(WARM_IDLE_LIMIT)
}

/// Which warm process a turn may use: its agent's, started with the same launch (`launch_fingerprint`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WarmKey {
    pub agent: Agent,
    pub launch: u64,
}

/// A fingerprint of everything a process is started with: program, folder, arguments and environment, so harness
/// permissions, web-access overrides, connector policies or instructions can never leak across turns. Left out: a
/// resumed turn's session (`--resume ID`, `--system-prompt-snapshot`), which the warm process already holds
/// (`WarmPool::try_reuse` checks it), and with it the wait for MCP servers a resumed turn starts with, which a running
/// process has behind it. An instructions file counts by its content, not its path: each job writes its
/// own copy, and an edit to the file must start a new process.
pub fn launch_fingerprint(cmd: &Command) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    cmd.get_program().hash(&mut h);
    cmd.get_current_dir().hash(&mut h);
    let mut args = cmd.get_args();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--resume" | "--system-prompt-snapshot") => {
                args.next();
            }
            Some("--append-system-prompt-file") => {
                arg.hash(&mut h);
                args.next().map(|path| std::fs::read(path).ok()).hash(&mut h);
            }
            _ => arg.hash(&mut h),
        }
    }
    let mut envs: Vec<_> = cmd
        .get_envs()
        .filter(|(name, _)| *name != "MCP_CONNECTION_NONBLOCKING")
        .collect();
    envs.sort();
    envs.hash(&mut h);
    h.finish()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WarmHealth {
    Healthy,
    Dead,
    Slept(u64),
    Idle(u64),
}

/// Pure health check for a warm process between turns (testable without sleeping).
pub fn assess_health(alive: bool, wall_dt: Duration, mono_dt: Duration) -> WarmHealth {
    assess_health_with_limit(alive, wall_dt, mono_dt, WARM_IDLE_LIMIT)
}

/// Pure health check with an explicit idle TTL.
pub fn assess_health_with_limit(alive: bool, wall_dt: Duration, mono_dt: Duration, idle_limit: Duration) -> WarmHealth {
    if !alive {
        return WarmHealth::Dead;
    }
    let slept = wall_dt.saturating_sub(mono_dt);
    if slept >= WARM_SLEEP_LIMIT {
        return WarmHealth::Slept(slept.as_secs());
    }
    if mono_dt >= idle_limit {
        return WarmHealth::Idle(mono_dt.as_secs() / 60);
    }
    WarmHealth::Healthy
}

pub fn sleep_warning(agent: Agent, slept_secs: u64) -> String {
    let mins = (slept_secs + 30) / 60;
    let span = if mins >= 1 {
        format!("~{mins}m")
    } else {
        format!("{slept_secs}s")
    };
    format!(
        "⚠ host slept ({span}) — restarted warm {} process so stale connections do not hang",
        agent.name()
    )
}

pub fn idle_warning(agent: Agent, idle_mins: u64) -> String {
    format!(
        "⚠ warm {} process was idle {idle_mins}m — restarted cleanly for fresh auth/network state",
        agent.name()
    )
}

pub(crate) struct WarmTurn {
    pub(crate) id: usize,
    pub(crate) dir: PathBuf,
    pub(crate) parser: Parser,
    pub(crate) gate: Arc<Mutex<Gate>>,
    pub(crate) watch: Arc<Mutex<RetryWatch>>,
    pub(crate) cancel: Arc<AtomicBool>,
    pub(crate) tx: crate::wake::EventSender,
}

/// Stops the child's process group only while the child has not been reaped: once it is, its pid (and group) may
/// belong to another process. `try_wait` caches the status of a reaped child, so this never signals one.
fn stop_if_running(child: &Mutex<Child>, pid: u32, grace: Duration) {
    let mut c = child.lock().unwrap_or_else(|e| e.into_inner());
    if matches!(c.try_wait(), Ok(None)) {
        stop_group(pid, grace, false);
    }
}

/// Closes the child's input (Claude and `codex app-server` exit at its end), gives it `RETIRE_GRACE` to exit, stops
/// it if it has not, and reaps it. Only the reader thread calls this.
fn retire(child: &Mutex<Child>, pid: u32, stdin: &Sender<Option<String>>) -> Option<ExitStatus> {
    let _ = stdin.send(None);
    let deadline = Instant::now() + RETIRE_GRACE;
    loop {
        {
            let mut c = child.lock().unwrap_or_else(|e| e.into_inner());
            match c.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) if Instant::now() >= deadline => {
                    stop_group(pid, Duration::from_secs(3), false);
                    return c.wait().ok();
                }
                Ok(None) => {}
                Err(_) => return None,
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// How long a process whose output ended is given to exit on its own before Ringo closes its input.
const OWN_EXIT: Duration = Duration::from_millis(500);

/// The exit of a process that ends by itself within `within`: a program that crashes or gives up closes its output
/// as it exits. One still running then exits, if it does, because Ringo closes its input or stops it, and that exit
/// says nothing about why the turn failed.
fn exits_by_itself(child: &Mutex<Child>, within: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + within;
    loop {
        match child.lock().unwrap_or_else(|e| e.into_inner()).try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => {}
            _ => return None,
        }
        thread::sleep(Duration::from_millis(10));
    }
}

struct WarmSlot {
    pid: u32,
    child: Arc<Mutex<Child>>,
    key: WarmKey,
    stdin_tx: Sender<Option<String>>,
    /// Each turn, with how much stderr the process had written before it was given that turn's input.
    turn_tx: Sender<(WarmTurn, u64)>,
    /// The process's stderr file (`Reader::stderr`).
    stderr: PathBuf,
    alive: Arc<AtomicBool>,
    /// True while a turn is actively running on this warm process; prevents proactive idle reaping.
    busy: Arc<AtomicBool>,
    /// The conversation the process holds, as its last turn named it (Claude's session id).
    session: Arc<Mutex<Option<String>>>,
    last_wall: Arc<Mutex<SystemTime>>,
    last_mono: Arc<Mutex<Instant>>,
}

impl WarmSlot {
    fn is_running(&self) -> bool {
        if !self.alive.load(Ordering::SeqCst) {
            return false;
        }
        matches!(self.child.lock().ok().and_then(|mut c| c.try_wait().ok()), Some(None))
    }

    /// Takes the process out of service. Dropping the slot drops its turn channel, so the reader retires the process
    /// (`retire`) as soon as it is idle: at once between turns, after its turn when one is running.
    fn shutdown(self) {
        self.alive.store(false, Ordering::SeqCst);
    }
}

/// Pool of warm persistent agent subprocesses owned by a `Session`.
#[derive(Default)]
pub struct WarmPool {
    slots: HashMap<Agent, WarmSlot>,
    /// What the owner should hear about a process reaped between turns, told with that agent's next turn (a reap
    /// after the host slept says so, as the check at the next turn did before reaping moved into the idle loop).
    held_notes: HashMap<Agent, String>,
}

impl Drop for WarmPool {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

type ReuseResult = Result<(u32, Sender<Option<String>>), (Option<String>, WarmTurn)>;

impl WarmPool {
    pub fn new() -> Self {
        Self {
            slots: HashMap::new(),
            held_notes: HashMap::new(),
        }
    }

    /// Stops and removes any warm process for `agent`, returning an optional user-facing note.
    pub fn recycle(&mut self, agent: Agent, reason: &str) -> Option<String> {
        let slot = self.slots.remove(&agent)?;
        let was_running = slot.is_running();
        slot.shutdown();
        was_running.then(|| format!("warm {} process reset ({reason})", agent.name()))
    }

    pub fn shutdown_all(&mut self) {
        for (_, slot) in self.slots.drain() {
            slot.shutdown();
        }
    }

    /// Number of warm subprocess slots currently tracked.
    pub fn active_count(&self) -> usize {
        self.slots.len()
    }

    /// Proactively retires idle warm subprocesses whose TTL has elapsed (or whose host slept / child exited),
    /// freeing RAM without waiting for the next turn. Busy slots running a turn are never touched. Returns each agent
    /// retired with why, for the diagnostics log.
    pub fn reap_idle(&mut self) -> Vec<(Agent, String)> {
        if self.slots.is_empty() {
            return Vec::new();
        }
        self.reap_idle_at(SystemTime::now(), Instant::now(), idle_limit())
    }

    fn reap_idle_at(&mut self, now_wall: SystemTime, now_mono: Instant, limit: Duration) -> Vec<(Agent, String)> {
        let expired: Vec<(Agent, WarmHealth)> = self
            .slots
            .iter()
            .filter(|(_, slot)| !slot.busy.load(Ordering::SeqCst))
            .filter_map(|(agent, slot)| {
                if !slot.is_running() {
                    return Some((*agent, WarmHealth::Dead));
                }
                let wall_dt = now_wall
                    .duration_since(*slot.last_wall.lock().unwrap_or_else(|e| e.into_inner()))
                    .unwrap_or_default();
                let mono_dt =
                    now_mono.saturating_duration_since(*slot.last_mono.lock().unwrap_or_else(|e| e.into_inner()));
                match assess_health_with_limit(true, wall_dt, mono_dt, limit) {
                    WarmHealth::Healthy => None,
                    health => Some((*agent, health)),
                }
            })
            .collect();
        let mut reaped = Vec::new();
        for (agent, health) in expired {
            if let Some(slot) = self.slots.remove(&agent) {
                slot.shutdown();
            }
            let why = match health {
                WarmHealth::Slept(secs) => {
                    self.held_notes.insert(agent, sleep_warning(agent, secs));
                    format!(
                        "retired warm {} process after the host slept ~{}m",
                        agent.name(),
                        (secs + 30) / 60
                    )
                }
                WarmHealth::Idle(mins) => {
                    format!("retired warm {} process idle {mins}m to free memory", agent.name())
                }
                _ => format!("removed warm {} process that had already exited", agent.name()),
            };
            reaped.push((agent, why));
        }
        reaped
    }

    /// Earliest monotonic instant at which an idle warm subprocess will reach its idle TTL,
    /// so the event loop can wake up to reap it instead of polling.
    pub fn next_idle_expiry(&self) -> Option<Instant> {
        if self.slots.is_empty() {
            return None;
        }
        self.next_idle_expiry_with(idle_limit())
    }

    fn next_idle_expiry_with(&self, limit: Duration) -> Option<Instant> {
        self.slots
            .values()
            .filter(|slot| !slot.busy.load(Ordering::SeqCst) && slot.alive.load(Ordering::SeqCst))
            .map(|slot| *slot.last_mono.lock().unwrap_or_else(|e| e.into_inner()) + limit)
            .min()
    }

    /// Takes the slot for `agent` out of service with an optional note.
    fn drop_slot(&mut self, agent: Agent, note: Option<String>) -> Option<String> {
        if let Some(old) = self.slots.remove(&agent) {
            old.shutdown();
        }
        note
    }

    /// Attempts to dispatch `turn` + `payload` onto an existing healthy warm process matching `key` and, when given,
    /// holding the conversation `session`. Returns `Ok((pid, stdin_tx))` on reuse, or `Err((optional_warning, turn))`
    /// when a fresh spawn is needed.
    // A cold launch is a normal result. Return the owned turn without an extra allocation.
    #[allow(clippy::result_large_err)]
    pub(crate) fn try_reuse(
        &mut self,
        key: &WarmKey,
        session: Option<&str>,
        payload: String,
        turn: WarmTurn,
    ) -> ReuseResult {
        let agent = key.agent;
        if !enabled() {
            return Err((self.drop_slot(agent, None), turn));
        }
        let Some(slot) = self.slots.get(&agent) else {
            return Err((self.held_notes.remove(&agent), turn));
        };
        if !slot.is_running() {
            return Err((self.drop_slot(agent, None), turn));
        }
        if slot.key != *key {
            let note = format!("warm {} restarted (settings changed)", agent.name());
            return Err((self.drop_slot(agent, Some(note)), turn));
        }
        if let Some(want) = session {
            let held = slot.session.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if held.as_deref() != Some(want) {
                let note = format!("warm {} restarted (another conversation)", agent.name());
                return Err((self.drop_slot(agent, Some(note)), turn));
            }
        }
        let wall_dt = SystemTime::now()
            .duration_since(*slot.last_wall.lock().unwrap_or_else(|e| e.into_inner()))
            .unwrap_or_default();
        let mono_dt =
            Instant::now().saturating_duration_since(*slot.last_mono.lock().unwrap_or_else(|e| e.into_inner()));
        match assess_health_with_limit(true, wall_dt, mono_dt, idle_limit()) {
            WarmHealth::Healthy => {}
            WarmHealth::Dead => return Err((self.drop_slot(agent, None), turn)),
            WarmHealth::Slept(secs) => return Err((self.drop_slot(agent, Some(sleep_warning(agent, secs))), turn)),
            WarmHealth::Idle(mins) => return Err((self.drop_slot(agent, Some(idle_warning(agent, mins))), turn)),
        }

        let pid = slot.pid;
        let stdin_tx = slot.stdin_tx.clone();
        slot.busy.store(true, Ordering::SeqCst);
        // The turn goes to the reader before its input goes to the process, so nothing the process says is unread. Its
        // stderr is measured here for the same reason: a process that fails at once may be done before the reader looks.
        let from = std::fs::metadata(&slot.stderr).map_or(0, |m| m.len());
        if let Err(err) = slot.turn_tx.send((turn, from)) {
            slot.busy.store(false, Ordering::SeqCst);
            let note = format!("warm {} disconnected — restarted cleanly", agent.name());
            return Err((self.drop_slot(agent, Some(note)), err.0.0));
        }
        if stdin_tx.send(Some(payload)).is_err() {
            // Its input is gone, so the process is: the reader sees its output end and fails the turn.
            self.drop_slot(agent, None);
        }
        Ok((pid, stdin_tx))
    }

    /// Spawns a new warm persistent child for `key`, runs `first_turn`, and registers the slot for reuse.
    pub(crate) fn spawn(
        &mut self,
        key: WarmKey,
        mut cmd: Command,
        initial_stdin: String,
        first_turn: WarmTurn,
    ) -> Result<(u32, Sender<Option<String>>), String> {
        let stderr_path = first_turn.dir.join("stderr.txt");
        let stderr =
            std::fs::File::create(&stderr_path).map_err(|e| format!("{}: {e}", cmd.get_program().to_string_lossy()))?;
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(stderr);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0200);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("{}: {e}", cmd.get_program().to_string_lossy()))?;
        let pid = child.id();
        let stdout = child.stdout.take();
        let (stdin_tx, stdin_rx) = channel::<Option<String>>();
        let (turn_tx, turn_rx) = channel::<(WarmTurn, u64)>();
        let alive = Arc::new(AtomicBool::new(true));
        let busy = Arc::new(AtomicBool::new(true));
        let session = Arc::new(Mutex::new(None));
        let last_wall = Arc::new(Mutex::new(SystemTime::now()));
        let last_mono = Arc::new(Mutex::new(Instant::now()));

        if let Some(mut pipe) = child.stdin.take() {
            let _ = stdin_tx.send(Some(initial_stdin));
            thread::spawn(move || {
                while let Ok(Some(line)) = stdin_rx.recv() {
                    if pipe.write_all(line.as_bytes()).and_then(|_| pipe.flush()).is_err() {
                        break;
                    }
                }
            });
        }

        let child = Arc::new(Mutex::new(child));
        let _ = turn_tx.send((first_turn, 0)); // the file is new: all of it is the first turn's
        let reader = Reader {
            child: child.clone(),
            pid,
            stdin: stdin_tx.clone(),
            alive: alive.clone(),
            busy: busy.clone(),
            session: session.clone(),
            last_wall: last_wall.clone(),
            last_mono: last_mono.clone(),
            stderr: stderr_path.clone(),
        };
        thread::spawn(move || reader.run(stdout, turn_rx));

        let agent = key.agent;
        self.held_notes.remove(&agent);
        if let Some(old) = self.slots.insert(
            agent,
            WarmSlot {
                pid,
                child,
                key,
                stdin_tx: stdin_tx.clone(),
                turn_tx,
                stderr: stderr_path,
                alive,
                busy,
                session,
                last_wall,
                last_mono,
            },
        ) {
            old.shutdown();
        }
        Ok((pid, stdin_tx))
    }
}

/// The thread that reads a warm process's output, one turn after another, and the only one that reaps it.
struct Reader {
    child: Arc<Mutex<Child>>,
    pid: u32,
    stdin: Sender<Option<String>>,
    alive: Arc<AtomicBool>,
    busy: Arc<AtomicBool>,
    session: Arc<Mutex<Option<String>>>,
    last_wall: Arc<Mutex<SystemTime>>,
    last_mono: Arc<Mutex<Instant>>,
    /// The process's stderr, for all its turns (the first job's file); each turn gets its own part in its own folder.
    stderr: PathBuf,
}

/// The stderr the process wrote since `from`: copied into this turn's own folder when the file is another job's.
fn turn_stderr(file: &Path, from: u64, dir: &Path) -> String {
    let bytes = std::fs::read(file).unwrap_or_default();
    let mine = &bytes[(from as usize).min(bytes.len())..];
    let own = dir.join("stderr.txt");
    if own != file {
        let _ = std::fs::write(own, mine);
    }
    String::from_utf8_lossy(mine).into_owned()
}

impl Reader {
    fn run(self, stdout: Option<ChildStdout>, turn_rx: Receiver<(WarmTurn, u64)>) {
        let Some(stdout) = stdout else {
            self.alive.store(false, Ordering::SeqCst);
            retire(&self.child, self.pid, &self.stdin);
            return;
        };
        let mut frames = framing::FrameReader::new(BufReader::new(stdout), framing::MAX_FRAME);
        let mut claude_model = String::new();
        while let Ok((turn, from)) = turn_rx.recv() {
            if !self.turn(&mut frames, turn, from, &mut claude_model) {
                return;
            }
        }
        // the slot was dropped (recycled, settings changed, the session ended) while the process was idle
        self.alive.store(false, Ordering::SeqCst);
        retire(&self.child, self.pid, &self.stdin);
    }

    /// Reads one turn to its end; its stderr starts at `from`. True when the process stays warm for the next one.
    fn turn<R: std::io::BufRead>(
        &self,
        frames: &mut framing::FrameReader<R>,
        mut turn: WarmTurn,
        from: u64,
        claude_model: &mut String,
    ) -> bool {
        let (pid, stdin_tx) = (self.pid, &self.stdin);
        let style = turn.parser.style();
        turn.parser.swap_claude_model(claude_model);
        let mut events = EventLog::new(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(turn.dir.join("events.jsonl"))
                .ok(),
            framing::MAX_EVENTS_LOG,
        );
        let mut fatal = false;
        let mut eof = false;

        loop {
            let Some(frame) = frames.next_frame() else {
                eof = true;
                break;
            };
            match frame {
                framing::Frame::Line { text, .. } => {
                    let line = text.trim_end();
                    events.write(line);
                    for note in turn.parser.line(line) {
                        match &note {
                            Note::Fail(_) => {
                                fatal = true;
                                stop_if_running(&self.child, pid, Duration::from_secs(3));
                            }
                            Note::Session(id) if !id.is_empty() => {
                                *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(id.clone());
                            }
                            _ => {}
                        }
                        let _ = turn.tx.send(Event::Note(turn.id, note));
                    }
                    if style == Style::Codex {
                        let mut w = turn.watch.lock().unwrap_or_else(|e| e.into_inner());
                        (w.since, w.last) = turn
                            .parser
                            .retry_state()
                            .map_or((None, String::new()), |(s, l)| (Some(s), l));
                    }
                    for out_line in turn.parser.take_writes() {
                        let _ = stdin_tx.send(Some(format!("{out_line}\n")));
                    }
                    if fatal {
                        break;
                    }
                    if turn.parser.completed() {
                        let settled = {
                            let mut gate = turn.gate.lock().unwrap_or_else(|e| e.into_inner());
                            if turn.parser.settled(gate.sent) {
                                gate.closed = true;
                                true
                            } else {
                                false
                            }
                        };
                        if settled {
                            break;
                        }
                    }
                }
                framing::Frame::Oversized { bytes } => {
                    fatal = true;
                    let reason = format!(
                        "an output line over the {}-byte limit ({bytes} bytes seen before it was cut off)",
                        framing::MAX_FRAME
                    );
                    for note in turn.parser.violation(reason) {
                        stop_if_running(&self.child, pid, Duration::from_secs(3));
                        let _ = turn.tx.send(Event::Note(turn.id, note));
                    }
                    break;
                }
                framing::Frame::InvalidUtf8 => {
                    fatal = true;
                    for note in turn.parser.violation("a protocol frame that is not valid UTF-8".into()) {
                        stop_if_running(&self.child, pid, Duration::from_secs(3));
                        let _ = turn.tx.send(Event::Note(turn.id, note));
                    }
                    break;
                }
            }
        }

        let (sent, taken) = {
            let mut gate = turn.gate.lock().unwrap_or_else(|e| e.into_inner());
            gate.closed = true;
            (gate.sent, turn.parser.taken())
        };
        for n in taken.min(sent)..sent {
            let _ = turn.tx.send(Event::Note(turn.id, Note::Refused(n)));
        }
        let end = turn.watch.lock().unwrap_or_else(|e| e.into_inner()).stream_end();
        for note in turn.parser.leftover(end) {
            let _ = turn.tx.send(Event::Note(turn.id, note));
        }

        let cancelled = turn.cancel.load(Ordering::SeqCst);
        let stalled = turn.watch.lock().unwrap_or_else(|e| e.into_inner()).stalled.clone();
        let finish_res = turn.parser.finish();

        if !turn.parser.reply().is_empty() {
            let _ = std::fs::write(turn.dir.join("reply.md"), turn.parser.reply());
        }

        let reusable = !fatal
            && !eof
            && !cancelled
            && stalled.is_none()
            && finish_res.is_ok()
            && sent == 0
            && self.alive.load(Ordering::SeqCst);
        if reusable {
            // Brief yield so a process that exits right after emitting its final result (or fails with non-zero exit)
            // is observed as exited rather than kept warm. Runs after the final reply is already delivered (0 ms TTFT).
            thread::sleep(Duration::from_millis(5));
        }
        let still_running = matches!(self.child.lock().ok().and_then(|mut c| c.try_wait().ok()), Some(None));
        if reusable && still_running {
            turn.parser.swap_claude_model(claude_model);
            turn_stderr(&self.stderr, from, &turn.dir);
            turn.watch.lock().unwrap_or_else(|e| e.into_inner()).done = true;
            *self.last_wall.lock().unwrap_or_else(|e| e.into_inner()) = SystemTime::now();
            *self.last_mono.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            self.busy.store(false, Ordering::SeqCst);
            let _ = turn.tx.send(Event::Ended(turn.id, Status::Done));
            return true;
        }

        self.busy.store(false, Ordering::SeqCst);
        self.alive.store(false, Ordering::SeqCst);
        // Set under the watch's lock before the process is reaped: the runner signals under the same lock, so it
        // either signals a process that is still there or sees `done` and leaves it alone.
        turn.watch.lock().unwrap_or_else(|e| e.into_inner()).done = true;
        // seen before Ringo closes its input, a failed turn's exit is the program's own (`exits_by_itself`)
        let own = (eof && finish_res.is_err() && !cancelled && stalled.is_none())
            .then(|| exits_by_itself(&self.child, OWN_EXIT))
            .flatten();
        let exit = retire(&self.child, pid, stdin_tx);
        let stderr = turn_stderr(&self.stderr, from, &turn.dir);
        let status = if cancelled {
            Status::Cancelled
        } else if let Some(reason) = stalled {
            Status::Failed(reason)
        } else if let Err(reason) = finish_res {
            Status::Failed(crate::stopped_short(
                reason,
                turn.parser.failed_explicitly(),
                own.as_ref(),
                || stderr.clone(),
            ))
        } else {
            match exit {
                Some(code) if code.success() => Status::Done,
                Some(code) => Status::Failed(crate::exit_reason(&code, &stderr)),
                None => Status::Failed("child wait failed".into()),
            }
        };
        if style == Style::Claude
            && turn.parser.was_resumed()
            && matches!(status, Status::Failed(_))
            && (turn.parser.lost_session_seen() || crate::parse::mentions_lost_session(&stderr))
        {
            let _ = turn.tx.send(Event::Note(turn.id, Note::ResumeLost));
        }
        let _ = turn.tx.send(Event::Ended(turn.id, status));
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assess_health_detects_sleep_idle_and_dead_processes() {
        assert_eq!(
            assess_health(false, Duration::from_secs(1), Duration::from_secs(1)),
            WarmHealth::Dead
        );
        assert_eq!(
            assess_health(true, Duration::from_secs(10), Duration::from_secs(10)),
            WarmHealth::Healthy
        );
        // Host slept ~120s (wall clock jumped 125s while monotonic only advanced 5s)
        assert_eq!(
            assess_health(true, Duration::from_secs(125), Duration::from_secs(5)),
            WarmHealth::Slept(120)
        );
        // Idle 35 minutes without sleep
        assert_eq!(
            assess_health(true, Duration::from_secs(35 * 60), Duration::from_secs(35 * 60)),
            WarmHealth::Idle(35)
        );
    }

    #[test]
    fn warnings_clearly_explain_sleep_and_idle_restarts() {
        let claude = Agent::from_name("claude").unwrap();
        let codex = Agent::from_name("codex").unwrap();
        assert!(sleep_warning(claude, 180).contains("host slept (~3m)"));
        assert!(sleep_warning(claude, 180).contains("restarted warm claude"));
        assert!(idle_warning(codex, 45).contains("idle 45m"));
        assert!(idle_warning(codex, 45).contains("restarted cleanly"));
    }

    #[test]
    fn the_launch_fingerprint_ignores_the_resumed_session_and_follows_everything_else() {
        let dir = std::env::temp_dir().join(format!("ringo-warm-fp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (one, two) = (dir.join("1.md"), dir.join("2.md"));
        std::fs::write(&one, "be brief").unwrap();
        std::fs::write(&two, "be brief").unwrap();
        let launch = |resume: Option<&str>, file: &Path, extra: &[&str]| {
            let mut cmd = Command::new("claude");
            cmd.args(["-p", "--permission-mode", "acceptEdits"]).args(extra);
            if let Some(id) = resume {
                cmd.args(["--resume", id, "--system-prompt-snapshot", "off"]);
                cmd.env("MCP_CONNECTION_NONBLOCKING", "0");
            }
            cmd.arg("--append-system-prompt-file")
                .arg(file)
                .current_dir(&dir)
                .env("RINGO_CHILD", "1");
            launch_fingerprint(&cmd)
        };
        let first = launch(None, &one, &[]);
        assert_eq!(
            first,
            launch(Some("s1"), &one, &[]),
            "a resumed turn of the same launch matches"
        );
        assert_eq!(
            first,
            launch(Some("s1"), &two, &[]),
            "the same instructions in another job's copy match"
        );
        assert_ne!(
            first,
            launch(None, &one, &["--allowedTools", "Bash(ls)"]),
            "a new allowed rule does not"
        );
        assert_ne!(
            first,
            launch(None, &one, &["--tools", "Read"]),
            "nor a specialist's tools"
        );
        std::fs::write(&two, "be thorough").unwrap();
        assert_ne!(first, launch(Some("s1"), &two, &[]), "nor edited instructions");
        let mut env = Command::new("claude");
        env.args(["-p", "--permission-mode", "acceptEdits", "--append-system-prompt-file"])
            .arg(&one)
            .current_dir(&dir)
            .env("RINGO_CHILD", "1")
            .env("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1");
        assert_ne!(first, launch_fingerprint(&env), "nor another environment");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_warm_process_serves_only_its_own_launch_and_conversation_and_retires_when_dropped() {
        // A stand-in that answers every input line with a Claude result naming session s1, and exits at its end.
        let dir = std::env::temp_dir().join(format!("ringo-warm-pool-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = r#"while IFS= read -r line; do
if [ "$line" = 'first' ]; then
  printf '%s\n' '{"type":"system","subtype":"init","session_id":"s1","model":"claude-example"}'
fi
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"ok","session_id":"s1","modelUsage":{"claude-example":{"contextWindow":1000000}}}'
done"#;
        let (tx, rx) = crate::wake::events();
        let turn = |id: usize| WarmTurn {
            id,
            dir: dir.clone(),
            parser: Parser::new(Style::Claude),
            gate: Arc::default(),
            watch: Arc::default(),
            cancel: Arc::default(),
            tx: tx.clone(),
        };
        let ended = |rx: &Receiver<Event>, id: usize| {
            let mut window = None;
            loop {
                match rx.recv_timeout(Duration::from_secs(10)).expect("the turn ends") {
                    Event::Note(n, Note::Window(tokens)) if n == id => window = Some(tokens),
                    Event::Ended(n, status) if n == id => break (status, window),
                    _ => {}
                }
            }
        };
        let agent = Agent::from_name("claude").unwrap();
        let key = WarmKey { agent, launch: 1 };
        let mut pool = WarmPool::new();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        let (pid, _) = pool.spawn(key.clone(), cmd, "first\n".into(), turn(1)).unwrap();
        assert_eq!(ended(&rx, 1), (Status::Done, Some(1_000_000)));
        let Ok((again, _)) = pool.try_reuse(&key, Some("s1"), "{}\n".into(), turn(2)) else {
            panic!("not reused")
        };
        assert_eq!((again, ended(&rx, 2)), (pid, (Status::Done, Some(1_000_000))));
        let other = pool
            .try_reuse(&key, Some("s2"), "{}\n".into(), turn(3))
            .expect_err("another conversation");
        assert!(other.0.unwrap().contains("another conversation"));
        assert!(pool.slots.is_empty(), "and the process is retired");
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        pool.spawn(key.clone(), cmd, "first\n".into(), turn(4)).unwrap();
        assert_eq!(ended(&rx, 4), (Status::Done, Some(1_000_000)));
        let changed = WarmKey { agent, launch: 2 };
        let err = pool
            .try_reuse(&changed, Some("s1"), "{}\n".into(), turn(5))
            .expect_err("settings changed");
        assert!(err.0.unwrap().contains("settings changed"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_process_that_fails_before_its_reader_looks_still_says_why() {
        let dir = std::env::temp_dir().join(format!("ringo-warm-crash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (tx, rx) = crate::wake::events();
        let turn = |id: usize| {
            let dir = dir.join(id.to_string());
            std::fs::create_dir_all(&dir).unwrap();
            WarmTurn {
                id,
                dir,
                parser: Parser::new(Style::Claude),
                gate: Arc::default(),
                watch: Arc::default(),
                cancel: Arc::default(),
                tx: tx.clone(),
            }
        };
        let ended = |id: usize| loop {
            match rx.recv_timeout(Duration::from_secs(10)).expect("the turn ends") {
                Event::Ended(n, status) if n == id => break status,
                _ => {}
            }
        };
        let refused = Status::Failed("exit 1: Error: connect ECONNREFUSED 127.0.0.1:443".into());

        // the first turn: the process is over, its stderr written, before its reader starts
        let first = turn(1);
        let stderr = first.dir.join("stderr.txt");
        let mut child = Command::new("sh")
            .args(["-c", "echo 'Error: connect ECONNREFUSED 127.0.0.1:443' >&2; exit 1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&stderr).unwrap())
            .spawn()
            .unwrap();
        let (pid, stdout) = (child.id(), child.stdout.take());
        child.wait().unwrap();
        let (turn_tx, turn_rx) = channel();
        turn_tx.send((first, 0)).unwrap();
        Reader {
            child: Arc::new(Mutex::new(child)),
            pid,
            stdin: channel().0,
            alive: Arc::new(AtomicBool::new(true)),
            busy: Arc::new(AtomicBool::new(true)),
            session: Arc::default(),
            last_wall: Arc::new(Mutex::new(SystemTime::now())),
            last_mono: Arc::new(Mutex::new(Instant::now())),
            stderr,
        }
        .run(stdout, turn_rx);
        assert_eq!(ended(1), refused);

        // a later turn: it gets the reason it failed, and not what the process said in the turn before
        let script = r#"read -r _; echo 'a warning of the first turn' >&2
printf '%s\n' '{"type":"system","subtype":"init","session_id":"s1"}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"ok","session_id":"s1"}'
read -r _; echo 'Error: connect ECONNREFUSED 127.0.0.1:443' >&2; exit 1"#;
        let agent = Agent::from_name("claude").unwrap();
        let key = WarmKey { agent, launch: 1 };
        let mut pool = WarmPool::new();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        pool.spawn(key.clone(), cmd, "first\n".into(), turn(2)).unwrap();
        assert_eq!(ended(2), Status::Done);
        assert!(pool.try_reuse(&key, Some("s1"), "{}\n".into(), turn(3)).is_ok());
        assert_eq!(ended(3), refused);
        let said = |id: &str| std::fs::read_to_string(dir.join(id).join("stderr.txt")).unwrap();
        assert_eq!(said("3"), "Error: connect ECONNREFUSED 127.0.0.1:443\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn reap_idle_retires_expired_idle_slot_and_preserves_busy_slot() {
        let dir = std::env::temp_dir().join(format!("ringo-warm-reap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = r#"while IFS= read -r _; do
            echo '{"type":"system","subtype":"init","session_id":"s1","apiKeySource":"none"}'
            echo '{"type":"result","subtype":"success","is_error":false,"result":"ok"}'
        done"#;
        let (tx, rx) = crate::wake::events();
        let turn = |id| WarmTurn {
            id,
            dir: dir.clone(),
            parser: Parser::new(Style::Claude),
            gate: Arc::new(Mutex::new(Gate::default())),
            watch: Arc::new(Mutex::new(RetryWatch::default())),
            cancel: Arc::new(AtomicBool::new(false)),
            tx: tx.clone(),
        };
        let agent = Agent::from_name("claude").unwrap();
        let key = WarmKey { agent, launch: 7 };
        let mut pool = WarmPool::new();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        pool.spawn(key, cmd, "first\n".into(), turn(1)).unwrap();
        loop {
            if matches!(
                rx.recv_timeout(Duration::from_secs(5)),
                Ok(Event::Ended(1, Status::Done))
            ) {
                break;
            }
        }
        assert_eq!(pool.active_count(), 1);
        let limit = Duration::from_secs(60);
        let expiry = pool.next_idle_expiry_with(limit).expect("idle slot should have expiry");
        let now_mono = Instant::now();
        let now_wall = SystemTime::now();
        assert!(expiry > now_mono, "expiry is in the future");
        assert!(
            pool.reap_idle_at(now_wall, now_mono, limit).is_empty(),
            "not expired yet"
        );

        // Mark busy: even past the TTL, a busy slot must not be reaped.
        pool.slots.get(&agent).unwrap().busy.store(true, Ordering::SeqCst);
        assert_eq!(pool.next_idle_expiry_with(limit), None, "busy slot has no idle expiry");
        assert!(
            pool.reap_idle_at(now_wall + limit, now_mono + limit + Duration::from_secs(1), limit)
                .is_empty(),
            "busy slot must not be reaped"
        );

        // Mark idle again: past the TTL, the slot is proactively reaped.
        pool.slots.get(&agent).unwrap().busy.store(false, Ordering::SeqCst);
        let reaped = pool.reap_idle_at(now_wall + limit, now_mono + limit + Duration::from_secs(1), limit);
        assert_eq!(reaped.len(), 1);
        assert_eq!(reaped[0].0, agent);
        assert!(reaped[0].1.contains("idle"), "{}", reaped[0].1);
        assert_eq!(pool.active_count(), 0);
        assert_eq!(pool.next_idle_expiry_with(limit), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_process_reaped_after_host_sleep_is_told_with_the_next_turn() {
        let dir = std::env::temp_dir().join(format!("ringo-warm-sleep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = r#"while IFS= read -r _; do
            echo '{"type":"system","subtype":"init","session_id":"s1","apiKeySource":"none"}'
            echo '{"type":"result","subtype":"success","is_error":false,"result":"ok"}'
        done"#;
        let (tx, rx) = crate::wake::events();
        let turn = |id| WarmTurn {
            id,
            dir: dir.clone(),
            parser: Parser::new(Style::Claude),
            gate: Arc::new(Mutex::new(Gate::default())),
            watch: Arc::new(Mutex::new(RetryWatch::default())),
            cancel: Arc::new(AtomicBool::new(false)),
            tx: tx.clone(),
        };
        let agent = Agent::from_name("claude").unwrap();
        let key = WarmKey { agent, launch: 7 };
        let mut pool = WarmPool::new();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        pool.spawn(key.clone(), cmd, "first\n".into(), turn(1)).unwrap();
        while !matches!(
            rx.recv_timeout(Duration::from_secs(5)),
            Ok(Event::Ended(1, Status::Done))
        ) {}
        // five minutes of wall time passed and no monotonic time: the host slept
        let reaped = pool.reap_idle_at(
            SystemTime::now() + Duration::from_secs(300),
            Instant::now(),
            Duration::from_secs(1800),
        );
        assert_eq!(reaped.len(), 1);
        assert!(reaped[0].1.contains("slept"), "{}", reaped[0].1);
        let Err((note, _)) = pool.try_reuse(&key, Some("s1"), "{}\n".into(), turn(2)) else {
            panic!("the reaped process was reused");
        };
        assert!(note.is_some_and(|n| n.contains("host slept")));
        let Err((note, _)) = pool.try_reuse(&key, Some("s1"), "{}\n".into(), turn(3)) else {
            panic!("the reaped process was reused");
        };
        assert!(note.is_none(), "the warning is told once");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
