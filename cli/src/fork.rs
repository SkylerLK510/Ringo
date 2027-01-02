//! Conversation forking (`/fork N` and `/fork N edit`).
//!
//! Creates a sibling session directory leaving the parent conversation byte-for-byte intact:
//! - Codex forks via `thread/fork` with `threadId` and `lastTurnId` and carries the exact
//!   cumulative `usage_so_far` at that turn (or marks the first forked turn's usage unknown when
//!   no baseline was recorded).
//! - Claude at its last turn uses `--resume ID --fork-session` on the next turn.
//! - Claude at an earlier turn and all other agents start fresh from Ringo's record up to turn N.
//!
//! Approvals given "for this session", plan approvals, active talks, and queued lines do not come
//! along, and both the owner and each forked agent are told that project files did not go back.

use super::*;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

/// How long Codex may take to fork a conversation. The shell draws nothing meanwhile.
// ceiling: off the drawing thread if a real fork is ever seen to take more than a moment.
const FORK_WAIT: Duration = Duration::from_secs(10);

/// One-line notice prepended to each agent's first turn after a fork.
pub const FORK_FILES_NOTICE: &str = "This conversation was forked from an earlier turn; files in the project were not rolled back and may have changed since.";

/// Serializable summary of a finished read turn kept in `resume.json` so `/fork N` survives
/// restarts without losing Codex turn IDs or per-turn usage baselines.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptForkTurn {
    pub id: usize,
    pub agent: String,
    pub title: String,
    pub title_full: String,
    pub dir: PathBuf,
    pub ok: bool,
    #[serde(default)]
    pub failed: Option<String>,
    #[serde(default)]
    pub cancelled: bool,
    #[serde(default)]
    pub lane: Option<String>,
    #[serde(default)]
    pub talk: bool,
    #[serde(default)]
    pub reached: bool,
    #[serde(default)]
    pub task_thread: Option<String>,
    #[serde(default)]
    pub codex_turn: Option<(String, String)>,
    #[serde(default)]
    pub usage_after: Option<[u64; 4]>,
    #[serde(default)]
    pub reasoning_after: Option<u64>,
    #[serde(default)]
    pub steps: Vec<String>,
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub touched: Vec<String>,
    #[serde(default)]
    pub read: Vec<String>,
    #[serde(default)]
    pub counted: bool,
    #[serde(default)]
    pub tokens: [u64; 4],
}

/// Result of a successful [`Session::fork_at`].
pub struct ForkResult {
    pub session: Session,
    pub cutoff: usize,
    pub edit_text: Option<String>,
    pub summary: String,
}

/// Calls Codex `app-server`'s `thread/fork` JSON-RPC method and returns the new forked thread id.
/// Leaves the source thread untouched and enforces `timeout`.
pub fn codex_thread_fork(
    agent: Agent,
    program: &Path,
    cwd: &Path,
    thread_id: &str,
    last_turn_id: &str,
    timeout: Duration,
) -> Result<String, String> {
    let mut cmd = Command::new(program);
    cmd.arg("app-server")
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    agent_env(&mut cmd);
    agent.spec().use_account(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("could not start {}: {e}", program.display()))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "codex app-server stdin unavailable".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "codex app-server stdout unavailable".to_string())?;
    let stderr = child.stderr.take();
    let stderr_handle = stderr.map(|err| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let mut reader = BufReader::new(err);
            let _ = std::io::Read::read_to_end(&mut std::io::Read::take(&mut reader, 8192), &mut buf);
            String::from_utf8_lossy(&buf).trim().to_string()
        })
    });
    let hello = serde_json::json!({
        "id": 1,
        "method": "initialize",
        "params": {"clientInfo": {"name": "ringo", "version": env!("CARGO_PKG_VERSION")}}
    });
    let init_done = serde_json::json!({"method": "initialized"});
    let fork_req = serde_json::json!({
        "id": 2,
        "method": "thread/fork",
        "params": {
            "threadId": thread_id,
            "lastTurnId": last_turn_id,
            "excludeTurns": true
        }
    });
    let write_res = writeln!(stdin, "{hello}")
        .and_then(|()| writeln!(stdin, "{init_done}"))
        .and_then(|()| writeln!(stdin, "{fork_req}"))
        .and_then(|()| stdin.flush());
    if let Err(e) = write_res {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("could not send thread/fork to codex: {e}"));
    }
    let (tx, rx) = channel::<Result<String, String>>();
    let first = thread_id.to_string();
    thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            let line = match line {
                Ok(l) => l,
                Err(e) => {
                    let _ = tx.send(Err(format!("reading codex thread/fork response: {e}")));
                    return;
                }
            };
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            if v.get("id").and_then(serde_json::Value::as_u64) == Some(2) {
                if let Some(err) = v.get("error") {
                    let msg = err
                        .get("message")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown error");
                    let _ = tx.send(Err(format!("codex thread/fork failed: {msg}")));
                    return;
                }
                let new_id = v
                    .pointer("/result/thread/id")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                match new_id {
                    Some(id) if id == first => {
                        let _ = tx.send(Err("codex thread/fork gave back the first conversation".into()));
                    }
                    Some(id) => {
                        let _ = tx.send(Ok(id));
                    }
                    None => {
                        let _ = tx.send(Err("codex thread/fork returned no thread id".into()));
                    }
                }
                return;
            }
        }
        let _ = tx.send(Err("codex app-server closed before answering thread/fork".into()));
    });
    let deadline = Instant::now() + timeout;
    let remaining = deadline.saturating_duration_since(Instant::now());
    let answer = rx
        .recv_timeout(remaining)
        .unwrap_or_else(|_| Err("codex thread/fork timed out".into()));
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    let stderr_tail = stderr_handle.and_then(|h| h.join().ok()).filter(|s| !s.is_empty());
    match (answer, stderr_tail) {
        (Err(msg), Some(tail)) => Err(format!("{msg}: {tail}")),
        (res, _) => res,
    }
}

impl Session {
    /// Captures finished read turns for persistence in `resume.json`.
    pub(crate) fn kept_fork_turns(&self) -> Vec<KeptForkTurn> {
        self.jobs[self.start.saturating_sub(1)..]
            .iter()
            .filter_map(|j| {
                let Kind::Agent { agent, write: false } = j.kind else {
                    return None;
                };
                if j.running() || j.title_full.trim() == "/compact" {
                    return None;
                }
                let (ok, failed, cancelled) = match &j.status {
                    Status::Done => (true, None, false),
                    Status::Failed(msg) | Status::Lost(msg) => (false, Some(msg.clone()), false),
                    Status::Cancelled => (false, None, true),
                    Status::Running => return None,
                };
                Some(KeptForkTurn {
                    id: j.id,
                    agent: agent.name().to_string(),
                    title: j.title.clone(),
                    title_full: j.title_full.clone(),
                    dir: j.dir.clone(),
                    ok,
                    failed,
                    cancelled,
                    lane: j.lane.map(|a| a.name().to_string()),
                    talk: j.talk,
                    reached: j.reached,
                    task_thread: j.task_thread.clone(),
                    codex_turn: j.codex_turn.clone(),
                    usage_after: j.usage_after.map(|t| [t.input, t.cache_write, t.cache_read, t.output]),
                    reasoning_after: j.reasoning_after,
                    steps: j.steps.clone(),
                    commands: j.commands.iter().cloned().collect(),
                    touched: j.touched.iter().cloned().collect(),
                    read: j.read.clone(),
                    counted: j.counted,
                    tokens: [
                        j.tokens.input,
                        j.tokens.cache_write,
                        j.tokens.cache_read,
                        j.tokens.output,
                    ],
                })
            })
            .collect()
    }

    /// Restores historical read turns from `resume.json` so `/fork N` works after a restart.
    pub(crate) fn restore_fork_turns(&mut self, value: Option<serde_json::Value>) {
        let Some(value) = value else { return };
        let Ok(turns) = serde_json::from_value::<Vec<KeptForkTurn>>(value) else {
            return;
        };
        for t in turns {
            let Some(agent) = Agent::from_name(&t.agent) else {
                continue;
            };
            let status = if t.ok {
                Status::Done
            } else if t.cancelled {
                Status::Cancelled
            } else {
                Status::Failed(t.failed.unwrap_or_default())
            };
            let Ok(id) = self.add_job(Kind::Agent { agent, write: false }, &t.title_full) else {
                continue;
            };
            let job = &mut self.jobs[id - 1];
            job.was_id = (t.id != id).then_some(t.id);
            job.title = t.title;
            job.title_full = t.title_full;
            job.status = status;
            job.elapsed = Some(Duration::ZERO);
            if t.dir.is_dir() {
                let _ = fs::remove_dir(&job.dir);
                job.dir = t.dir;
            }
            job.lane = t.lane.as_deref().and_then(Agent::from_name);
            job.talk = t.talk;
            job.reached = t.reached;
            job.task_thread = t.task_thread;
            job.codex_turn = t.codex_turn;
            job.usage_after = t.usage_after.map(|[input, cache_write, cache_read, output]| Tokens {
                input,
                cache_write,
                cache_read,
                output,
            });
            job.reasoning_after = t.reasoning_after;
            job.steps = t.steps;
            job.commands = t.commands.into_iter().collect();
            job.touched = t.touched.into_iter().collect();
            job.read = t.read;
            job.counted = t.counted;
            job.tokens = Tokens {
                input: t.tokens[0],
                cache_write: t.tokens[1],
                cache_read: t.tokens[2],
                output: t.tokens[3],
            };
            job.restored = true;
            job.historical = true;
        }
    }

    /// The turns a restart gave another number, as the owner knew them and as they are now (`#3-#5 are #2-#4`): the
    /// conversation on the screen still has the first. None when every number is as it was.
    pub fn renumbered_turns(&self) -> Option<String> {
        let mut runs: Vec<[usize; 4]> = Vec::new();
        for job in self.jobs.iter().filter(|j| j.historical) {
            let Some(was) = job.was_id else { continue };
            match runs.last_mut() {
                Some([_, to, _, now]) if was == *to + 1 && job.id == *now + 1 => (*to, *now) = (was, job.id),
                _ => runs.push([was, was, job.id, job.id]),
            }
        }
        let shown = |[from, to, first, last]: &[usize; 4]| match from == to {
            true => format!("#{from} is #{first}"),
            false => format!("#{from}-#{to} are #{first}-#{last}"),
        };
        (!runs.is_empty()).then(|| runs.iter().map(shown).collect::<Vec<_>>().join(", "))
    }

    /// Forks the conversation at turn `turn_id` (`edit = false` ends with `turn_id`; `edit = true`
    /// ends before `turn_id` and returns its owner message for the input box).
    ///
    /// Leaves `self` and its on-disk directory completely unchanged whether the fork succeeds or fails.
    pub fn fork_at(&self, turn_id: usize, edit: bool) -> Result<ForkResult, String> {
        if self.running() > 0 {
            return Err("wait for running turns to finish (or /kill them) before /fork".into());
        }
        if turn_id < self.start || turn_id > self.jobs.len() {
            return Err(format!("no turn #{turn_id} in this conversation"));
        }
        let target = &self.jobs[turn_id - 1];
        if !matches!(target.kind, Kind::Agent { write: false, .. }) || target.title_full.trim() == "/compact" {
            return Err(format!("#{turn_id} is not a conversation turn"));
        }
        let cutoff = if edit { turn_id - 1 } else { turn_id };
        let edit_text = edit.then(|| target.title_full.clone());

        // Collect every agent that spoke up to `cutoff`.
        let mut agents: Vec<Agent> = Vec::new();
        for j in &self.jobs[self.start.saturating_sub(1)..cutoff] {
            if let Kind::Agent { agent, write: false } = j.kind
                && j.title_full.trim() != "/compact"
                && !agents.contains(&agent)
            {
                agents.push(agent);
            }
        }
        let mut planned_threads: HashMap<Agent, String> = HashMap::new();
        let mut planned_pending_fork: HashMap<Agent, String> = HashMap::new();
        let mut planned_before: HashMap<Agent, String> = HashMap::new();
        let mut planned_usage: HashMap<(Agent, String), Tokens> = HashMap::new();
        let mut planned_synced: HashSet<(Agent, String)> = HashSet::new();
        let mut planned_unknown: HashSet<(Agent, String)> = HashSet::new();
        let mut planned_reasoning: HashMap<(Agent, String), u64> = HashMap::new();
        let mut planned_heard: HashMap<Agent, BTreeSet<usize>> = HashMap::new();
        let mut planned_notice: HashSet<Agent> = HashSet::new();
        let mut notes = Vec::new();

        let has_restored_history = self.jobs[self.start.saturating_sub(1)..cutoff]
            .iter()
            .any(|j| j.restored && j.historical);
        for agent in agents {
            let lane_jobs: Vec<&Job> = self.jobs[self.start.saturating_sub(1)..cutoff]
                .iter()
                .filter(|j| match j.kind {
                    Kind::Agent { agent: a, write: false } => {
                        (!j.restored || j.historical)
                            && !j.running()
                            && j.title_full.trim() != "/compact"
                            && (a == agent || (!self.separate && j.lane.is_none()))
                    }
                    _ => false,
                })
                .collect();
            let last_own = lane_jobs
                .iter()
                .rev()
                .copied()
                .find(|j| matches!(j.kind, Kind::Agent { agent: a, write: false } if a == agent));
            let Some(last_own) = last_own else {
                continue;
            };
            let any_after = self.jobs[cutoff..].iter().any(|j| {
                matches!(j.kind, Kind::Agent { agent: a, write: false } if a == agent)
                    && j.title_full.trim() != "/compact"
                    && (!j.restored || j.historical)
            });
            planned_notice.insert(agent);
            match agent.spec().adapter {
                Adapter::Codex => {
                    if let Some((ref tid, ref codex_turn_id)) = last_own.codex_turn {
                        // Native `thread/fork` runs before creating the new session dir so any
                        // failure leaves the first conversation untouched.
                        let new_tid =
                            codex_thread_fork(agent, &self.program(agent), &self.repo, tid, codex_turn_id, FORK_WAIT)?;
                        let key = (agent, new_tid.clone());
                        planned_threads.insert(agent, new_tid.clone());
                        if let Some(usage) = last_own.usage_after {
                            planned_usage.insert(key.clone(), usage);
                            planned_synced.insert(key.clone());
                        } else {
                            // Unknown usage at fork point: first forked turn stays unknown, never zero.
                            planned_unknown.insert(key.clone());
                        }
                        if let Some(reasoning) = last_own.reasoning_after {
                            planned_reasoning.insert(key, reasoning);
                        }
                        let heard: BTreeSet<usize> = self
                            .heard
                            .get(&agent)
                            .into_iter()
                            .flatten()
                            .copied()
                            .filter(|&id| id <= last_own.id)
                            .collect();
                        if !heard.is_empty() {
                            planned_heard.insert(agent, heard);
                        }
                        notes.push(format!(
                            "{}: forked thread at #{}/{}",
                            agent.name(),
                            last_own.id,
                            codex_turn_id
                        ));
                    } else {
                        if !has_restored_history && let Some(prev) = self.before.get(&agent) {
                            planned_before.insert(agent, prev.clone());
                        }
                        notes.push(format!("{}: fresh from record through #{cutoff}", agent.name()));
                    }
                }
                Adapter::Claude if !any_after && last_own.task_thread.is_some() => {
                    let sid = last_own.task_thread.clone().expect("checked is_some");
                    planned_threads.insert(agent, sid.clone());
                    planned_pending_fork.insert(agent, sid);
                    let heard: BTreeSet<usize> = self
                        .heard
                        .get(&agent)
                        .into_iter()
                        .flatten()
                        .copied()
                        .filter(|&id| id <= last_own.id)
                        .collect();
                    if !heard.is_empty() {
                        planned_heard.insert(agent, heard);
                    }
                    notes.push(format!("{}: will fork session at #{}", agent.name(), last_own.id));
                }
                _ => {
                    if !has_restored_history && let Some(prev) = self.before.get(&agent) {
                        planned_before.insert(agent, prev.clone());
                    }
                    notes.push(format!("{}: fresh from record through #{cutoff}", agent.name()));
                }
            }
        }

        // Build the new isolated session only after every native fork has succeeded.
        // Its folder is one of its own; `source` stays empty, so the parent's resume.json is never touched or renamed.
        let mut forked = Session::with_state_home(&self.repo, &self.root, &self.home)?;
        forked.about = self.jobs[self.start.saturating_sub(1)..cutoff]
            .iter()
            .rev()
            .find(|j| matches!(j.kind, Kind::Agent { write: false, .. }))
            .map(|j| j.title.clone())
            .unwrap_or_default();
        forked.separate = self.separate;
        forked.mode = self.mode;
        forked.tier = self.tier;
        forked.effort = self.effort;
        forked.web_access = self.web_access;
        forked.paused_connectors = self.paused_connectors.clone();
        forked.models = self.models.clone();
        forked.always_ask = self.always_ask.clone();
        forked.free_rules = self.free_rules.clone();
        forked.windows = self.windows.clone();
        forked.peers = self.peers.clone();
        forked.asker = self.asker.clone();
        forked.programs = self.programs.clone();
        forked.codex_home = self.codex_home.clone();
        forked.ringo_home = self.ringo_home.clone();
        forked.pipeline = self.pipeline.clone();
        forked.context_mode = self.context_mode;
        forked.compaction_window = self.compaction_window;
        forked.native_tools = self.native_tools;
        forked.native_choice = self.native_choice;
        forked.native_strict = self.native_strict;
        forked.firm_access = self.firm_access;
        forked.folder_edits_go = self.folder_edits_go;
        forked.observe_decisions = self.observe_decisions;
        forked.selected_task = self.selected_task.clone();
        forked.backend = self.backend.clone();
        forked.workspace = self.workspace.clone();
        forked.dev_mode = self.dev_mode;
        forked.max_jobs = self.max_jobs;
        forked.hold = self.hold.clone();
        forked.handoff_at = self.handoff_at;
        forked.handoff_pinned = self.handoff_pinned;
        forked.context_price = self.context_price;
        forked.claude_limits = self.claude_limits.clone();
        forked.codex_limits = self.codex_limits.clone();
        forked.bases = self.bases.clone();
        if !self.name.is_empty() {
            forked.name = format!("{} (fork)", self.name);
        }
        // What belongs to a conversation of an agent's goes along where that conversation does.
        for (agent, thread) in &planned_threads {
            if let Some(model) = self.thread_models.get(agent) {
                forked.thread_models.insert(*agent, model.clone());
            }
            if let Some(ttl) = self.observed_cache_ttl.get(agent) {
                forked.observed_cache_ttl.insert(*agent, *ttl);
            }
            // Claude goes on under the first conversation's id until its own is told: what that one cost is not the
            // fork's, and a compaction the task state was not told after is still owed.
            let first = (*agent, thread.clone());
            if let Some(cost) = self.cost_so_far.get(&first) {
                forked.cost_so_far.insert(first.clone(), *cost);
            }
            if self.compacted_threads.contains(&first) {
                forked.compacted_threads.insert(first);
            }
            let spoke_after = self.jobs[cutoff..]
                .iter()
                .any(|j| matches!(j.kind, Kind::Agent { agent: a, write: false } if a == *agent));
            if !spoke_after {
                if let Some(fill) = self.context.get(agent) {
                    forked.context.insert(*agent, *fill);
                }
                if let Some(ended) = self.last_turn_wall.get(agent) {
                    forked.last_turn_wall.insert(*agent, *ended);
                }
            }
        }
        if self.selected_task.is_none() {
            plan::carry(
                &plan::PlanPaths::in_dir(&self.dir),
                &plan::PlanPaths::in_dir(&forked.dir),
                true,
            )?;
        }
        forked.threads = planned_threads;
        forked.pending_fork = planned_pending_fork;
        forked.before = planned_before;
        forked.usage_so_far = planned_usage;
        forked.usage_synced = planned_synced;
        forked.unknown_usage_fork = planned_unknown;
        forked.reasoning_so_far = planned_reasoning;
        forked.fork_notice = planned_notice;
        // Approvals for this session, active talks, and queued lines explicitly do NOT transfer.
        forked.allowed.clear();
        forked.kept_talk = None;

        // Copy historical job stubs for `self.start..=cutoff` (never modifying parent job dirs),
        // remapping IDs so `jobs[id - 1].id == id` holds even if write jobs or `/compact` were skipped.
        let mut id_map = HashMap::new();
        for src in &self.jobs[self.start.saturating_sub(1)..cutoff] {
            let Kind::Agent { agent, write: false } = src.kind else {
                continue;
            };
            if src.title_full.trim() == "/compact" {
                continue;
            }
            let Ok(id) = forked.add_job(Kind::Agent { agent, write: false }, &src.title_full) else {
                continue;
            };
            id_map.insert(src.id, id);
            let dst = &mut forked.jobs[id - 1];
            dst.title = src.title.clone();
            dst.title_full = src.title_full.clone();
            dst.status = src.status.clone();
            dst.elapsed = src.elapsed;
            // what a turn said, in the fork's own folder: neither conversation reaches into the other's
            for name in ["reply.md", "prompt.txt"] {
                match fs::copy(src.dir.join(name), dst.dir.join(name)) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        return Err(format!("could not take #{} along: {e}", src.id));
                    }
                    _ => {}
                }
            }
            dst.lane = src.lane;
            dst.talk = src.talk;
            dst.reached = src.reached;
            dst.task_thread = src.task_thread.clone();
            dst.codex_turn = src.codex_turn.clone();
            dst.usage_after = src.usage_after;
            dst.reasoning_after = src.reasoning_after;
            dst.steps = src.steps.clone();
            dst.commands = src.commands.clone();
            dst.touched = src.touched.clone();
            dst.read = src.read.clone();
            dst.counted = src.counted;
            dst.tokens = src.tokens;
            dst.restored = false;
            dst.historical = true;
        }
        forked.heard = planned_heard
            .into_iter()
            .map(|(agent, ids)| {
                let remapped = ids.into_iter().filter_map(|old| id_map.get(&old).copied()).collect();
                (agent, remapped)
            })
            .filter(|(_, ids): &(Agent, BTreeSet<usize>)| !ids.is_empty())
            .collect();
        // If `self` was created via restart (so `jobs` had `restored = true`), `forked.jobs` now has
        // `restored = false, historical = true`, and `forked.before` was kept empty so nothing duplicates.
        forked.keep(None)?;
        let summary = if notes.is_empty() {
            format!("forked before #{turn_id}; files were not rolled back (/undo goes back in files)")
        } else {
            format!(
                "forked through #{cutoff} ({}) · files were not rolled back; /undo goes back in files",
                notes.join("; ")
            )
        };
        Ok(ForkResult {
            session: forked,
            cutoff,
            edit_text,
            summary,
        })
    }
}
