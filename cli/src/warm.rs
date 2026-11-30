//! Warm persistent subprocess pool for `claude` (`--input-format stream-json`) and `codex app-server`.
//!
//! Cuts turns 2+ Time-to-First-Token by keeping one initialized agent process alive per session
//! instead of cold-booting a new CLI process and TLS/WebSocket connection on every message.
//!
//! Guardrails:
//! - Exact spawn-config fingerprint (`WarmKey`): any change to `/mode`, `/tier`, `/model`,
//!   `/connect web`, connector loading, or worktree mode recycles the warm process automatically.
//! - Host sleep/wake & idle detection (`assess_health`): detects wall-clock vs. monotonic jumps
//!   (>= 30s sleep) or long idle (>= 30m), recycles the warm process, and warns the user explicitly.
//! - Session reset guardrail: `recycle()` tears down warm Claude sessions on `/compact`, `/clear`,
//!   model switches, or fresh-start handoffs (Codex `app-server` is natively multi-thread).
//! - Live liveness check (`try_wait`) before reuse + clean `Drop` so no orphans linger.
//! - Escape hatch: `RINGO_WARM=0` disables warm pooling immediately.

use std::collections::HashMap;
use std::io::{BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::framing;
use crate::parse::{Note, Parser, Style};
use crate::{stop_group, Agent, Event, EventLog, Gate, Mode, RetryWatch, Status, Tier};

/// Wall-clock jump beyond monotonic time that signals the host slept (e.g. lid closed).
pub const WARM_SLEEP_LIMIT: Duration = Duration::from_secs(30);
/// Idle duration after which a warm process is recycled to avoid stale TLS/OAuth state.
pub const WARM_IDLE_LIMIT: Duration = Duration::from_secs(30 * 60);

/// Returns false when the user explicitly opted out via `RINGO_WARM=0`.
pub fn enabled() -> bool {
    std::env::var("RINGO_WARM").map(|v| v.trim() != "0").unwrap_or(true)
}

/// Exact spawn-time configuration fingerprint. Any mismatch forces a clean respawn so harness
/// permissions, web-access overrides, or connector policies can never leak across turns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WarmKey {
    pub agent: Agent,
    pub cwd: PathBuf,
    pub program: PathBuf,
    pub mode: Mode,
    pub tier: Tier,
    pub model: Option<String>,
    pub web_access: bool,
    pub connectors: bool,
    pub edits: bool,
    pub can_ask: bool,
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
    if !alive {
        return WarmHealth::Dead;
    }
    let slept = wall_dt.saturating_sub(mono_dt);
    if slept >= WARM_SLEEP_LIMIT {
        return WarmHealth::Slept(slept.as_secs());
    }
    if mono_dt >= WARM_IDLE_LIMIT {
        return WarmHealth::Idle(mono_dt.as_secs() / 60);
    }
    WarmHealth::Healthy
}

pub fn sleep_warning(agent: Agent, slept_secs: u64) -> String {
    let mins = (slept_secs + 30) / 60;
    let span = if mins >= 1 { format!("~{mins}m") } else { format!("{slept_secs}s") };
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
    pub(crate) tx: Sender<Event>,
}

struct WarmSlot {
    pid: u32,
    child: Arc<Mutex<Child>>,
    key: WarmKey,
    stdin_tx: Sender<Option<String>>,
    turn_tx: Sender<WarmTurn>,
    alive: Arc<AtomicBool>,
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

    fn shutdown(self) {
        self.alive.store(false, Ordering::SeqCst);
        let _ = self.stdin_tx.send(None);
        stop_group(self.pid, Duration::from_millis(500), false);
        if let Ok(mut c) = self.child.lock() {
            let _ = c.wait();
        }
    }
}

/// Pool of warm persistent agent subprocesses owned by a `Session`.
#[derive(Default)]
pub struct WarmPool {
    slots: HashMap<Agent, WarmSlot>,
}

impl Drop for WarmPool {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

impl WarmPool {
    pub fn new() -> Self {
        Self { slots: HashMap::new() }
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

    /// Attempts to dispatch `turn` + `payload` onto an existing healthy warm process matching `key`.
    /// Returns `Ok((pid, stdin_tx))` on reuse, or `Err((optional_warning, turn))` when a fresh spawn is needed.
    pub(crate) fn try_reuse(
        &mut self,
        key: &WarmKey,
        payload: String,
        turn: WarmTurn,
    ) -> Result<(u32, Sender<Option<String>>), (Option<String>, WarmTurn)> {
        if !enabled() {
            return Err((None, turn));
        }
        let Some(slot) = self.slots.get(&key.agent) else {
            return Err((None, turn));
        };
        if !slot.is_running() {
            if let Some(old) = self.slots.remove(&key.agent) {
                old.shutdown();
            }
            return Err((None, turn));
        }
        if slot.key != *key {
            let old = self.slots.remove(&key.agent).unwrap();
            old.shutdown();
            return Err((Some(format!("warm {} restarted (settings changed)", key.agent.name())), turn));
        }
        let wall_dt = SystemTime::now()
            .duration_since(*slot.last_wall.lock().unwrap_or_else(|e| e.into_inner()))
            .unwrap_or_default();
        let mono_dt = Instant::now().saturating_duration_since(*slot.last_mono.lock().unwrap_or_else(|e| e.into_inner()));
        match assess_health(true, wall_dt, mono_dt) {
            WarmHealth::Healthy => {}
            WarmHealth::Dead => {
                if let Some(old) = self.slots.remove(&key.agent) {
                    old.shutdown();
                }
                return Err((None, turn));
            }
            WarmHealth::Slept(secs) => {
                if let Some(old) = self.slots.remove(&key.agent) {
                    old.shutdown();
                }
                return Err((Some(sleep_warning(key.agent, secs)), turn));
            }
            WarmHealth::Idle(mins) => {
                if let Some(old) = self.slots.remove(&key.agent) {
                    old.shutdown();
                }
                return Err((Some(idle_warning(key.agent, mins)), turn));
            }
        }

        let pid = slot.pid;
        let stdin_tx = slot.stdin_tx.clone();
        if let Err(err) = slot.turn_tx.send(turn) {
            let turn = err.0;
            if let Some(old) = self.slots.remove(&key.agent) {
                old.shutdown();
            }
            return Err((Some(format!("warm {} disconnected — restarted cleanly", key.agent.name())), turn));
        }
        if stdin_tx.send(Some(payload)).is_err() {
            if let Some(old) = self.slots.remove(&key.agent) {
                old.shutdown();
            }
            return Ok((pid, stdin_tx));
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
        let stderr = std::fs::File::create(first_turn.dir.join("stderr.txt"))
            .map_err(|e| format!("{}: {e}", cmd.get_program().to_string_lossy()))?;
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
        let (turn_tx, turn_rx) = channel::<WarmTurn>();
        let alive = Arc::new(AtomicBool::new(true));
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
        let _ = turn_tx.send(first_turn);
        let reader_child = child.clone();
        let reader_stdin = stdin_tx.clone();
        let reader_alive = alive.clone();
        let reader_wall = last_wall.clone();
        let reader_mono = last_mono.clone();
        thread::spawn(move || {
            run_warm_reader(stdout, reader_child, pid, turn_rx, reader_stdin, reader_alive, reader_wall, reader_mono);
        });

        let agent = key.agent;
        if let Some(old) = self.slots.insert(
            agent,
            WarmSlot {
                pid,
                child,
                key,
                stdin_tx: stdin_tx.clone(),
                turn_tx,
                alive,
                last_wall,
                last_mono,
            },
        ) {
            old.shutdown();
        }
        Ok((pid, stdin_tx))
    }
}

fn run_warm_reader(
    stdout: Option<ChildStdout>,
    child: Arc<Mutex<Child>>,
    pid: u32,
    turn_rx: Receiver<WarmTurn>,
    stdin_tx: Sender<Option<String>>,
    alive: Arc<AtomicBool>,
    last_wall: Arc<Mutex<SystemTime>>,
    last_mono: Arc<Mutex<Instant>>,
) {
    let Some(stdout) = stdout else {
        alive.store(false, Ordering::SeqCst);
        if let Ok(mut c) = child.lock() {
            let _ = c.wait();
        }
        return;
    };
    let mut frames = framing::FrameReader::new(BufReader::new(stdout), framing::MAX_FRAME);

    while let Ok(mut turn) = turn_rx.recv() {
        let style = turn.parser.style();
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
                        if matches!(note, Note::Fail(_)) {
                            fatal = true;
                            stop_group(pid, Duration::from_secs(3), false);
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
                        stop_group(pid, Duration::from_secs(3), false);
                        let _ = turn.tx.send(Event::Note(turn.id, note));
                    }
                    break;
                }
                framing::Frame::InvalidUtf8 => {
                    fatal = true;
                    for note in turn.parser.violation("a protocol frame that is not valid UTF-8".into()) {
                        stop_group(pid, Duration::from_secs(3), false);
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
        for note in turn.parser.leftover() {
            let _ = turn.tx.send(Event::Note(turn.id, note));
        }
        turn.watch.lock().unwrap_or_else(|e| e.into_inner()).done = true;

        let cancelled = turn.cancel.load(Ordering::SeqCst);
        let stalled = turn.watch.lock().unwrap_or_else(|e| e.into_inner()).stalled.clone();
        let finish_res = turn.parser.finish();

        if !turn.parser.reply().is_empty() {
            let _ = std::fs::write(turn.dir.join("reply.md"), turn.parser.reply());
        }

        if !fatal && !eof && !cancelled && stalled.is_none() && finish_res.is_ok() && sent == 0 {
            // Brief yield so a process that exits right after emitting its final result (or fails with non-zero exit)
            // is observed as exited rather than kept warm. Runs after the final reply is already delivered (0 ms TTFT).
            thread::sleep(Duration::from_millis(5));
        }
        let still_running = matches!(child.lock().ok().and_then(|mut c| c.try_wait().ok()), Some(None));
        let keep_warm = !fatal && !eof && !cancelled && stalled.is_none() && finish_res.is_ok() && sent == 0 && still_running;
        if keep_warm {
            *last_wall.lock().unwrap_or_else(|e| e.into_inner()) = SystemTime::now();
            *last_mono.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            let _ = turn.tx.send(Event::Ended(turn.id, Status::Done));
            continue;
        }

        alive.store(false, Ordering::SeqCst);
        let _ = stdin_tx.send(None);
        let exit = child.lock().ok().and_then(|mut c| c.wait().ok());
        let status = if cancelled {
            Status::Cancelled
        } else if let Some(reason) = stalled {
            Status::Failed(reason)
        } else if let Err(reason) = finish_res {
            Status::Failed(reason)
        } else {
            match exit {
                Some(code) if code.success() => Status::Done,
                Some(code) => {
                    let tail = std::fs::read_to_string(turn.dir.join("stderr.txt")).unwrap_or_default();
                    let tail: String = tail.trim().lines().rev().take(2).collect::<Vec<_>>().join(" | ");
                    Status::Failed(format!(
                        "exit {}{}",
                        code.code().unwrap_or(-1),
                        if tail.is_empty() { String::new() } else { format!(": {}", crate::parse::short(&tail, 200)) }
                    ))
                }
                None => Status::Failed("child wait failed".into()),
            }
        };
        if style == Style::Claude
            && turn.parser.was_resumed()
            && matches!(status, Status::Failed(_))
            && (turn.parser.lost_session_seen()
                || std::fs::read_to_string(turn.dir.join("stderr.txt"))
                    .is_ok_and(|e| crate::parse::mentions_lost_session(&e)))
        {
            let _ = turn.tx.send(Event::Note(turn.id, Note::ResumeLost));
        }
        let _ = turn.tx.send(Event::Ended(turn.id, status));
        return;
    }

    alive.store(false, Ordering::SeqCst);
    let _ = stdin_tx.send(None);
    stop_group(pid, Duration::from_millis(500), false);
    if let Ok(mut c) = child.lock() {
        let _ = c.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assess_health_detects_sleep_idle_and_dead_processes() {
        assert_eq!(assess_health(false, Duration::from_secs(1), Duration::from_secs(1)), WarmHealth::Dead);
        assert_eq!(assess_health(true, Duration::from_secs(10), Duration::from_secs(10)), WarmHealth::Healthy);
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
}
