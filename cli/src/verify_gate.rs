//! Ringo-owned post-turn verification gate ("done-by-default").
//!
//! After an agent's turn changes files, Ringo runs `ringo check` (src/check.py) on the change, off the UI thread,
//! the same way for every agent (Claude, Codex, `agy`, `@ollama`, custom agents) rather than relying on
//! vendor-specific Stop hooks. `ringo check` runs the project's checks, writes a receipt, and decides the verdict in
//! code; the gate turns that verdict into what happens next. Off by default per project (`/check auto on|review|off`).
//!
//! Invariants:
//! 1. `/check auto on` makes zero model calls (`--no-review`). The cross-vendor review is a separate, paid opt-in
//!    (`/check auto review`), bounded by `--timeout` and `--max-cost`, and never runs on an Ultra turn, which Ringo
//!    already reviews.
//! 2. Only the change's own failures go back to the agent: a failed check (`not_done`) or review defects
//!    (`needs_attention`). When Ringo cannot decide (`blocked`, a timeout, a crash), or nothing executed backs a
//!    "done" (`unverified`), the owner hears it and the agent is not told to fix anything.
//! 3. At most two blocks per root turn, carried across the retry turns; the second block becomes `NeedsAttention`, so
//!    an agent can never loop.
//! 4. When no project check is configured or detected, the verdict is `Unverified`, never `Passed`.

use crate::{Agent, billing};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const MAX_BLOCKS_PER_ROOT: u32 = 2;
/// `ringo check`'s own limit for one check it is given with `--test` (check.py `CHECK_TIMEOUT_S`).
const CHECK_TIMEOUT: Duration = Duration::from_secs(900);
/// The review's soft limit (`ringo check --timeout`) and the most it may spend (`--max-cost`), when it is opted in.
pub const REVIEW_TIMEOUT_S: u64 = 300;
pub const REVIEW_MAX_COST_USD: f64 = 0.50;
/// Past the check's and the review's own limits: python's start, git snapshots, writing the receipt.
const SLACK: Duration = Duration::from_secs(60);
/// After `ringo check` exits, how long its output may take to close (a background child left holding the pipes).
const PIPE_GRACE: Duration = Duration::from_secs(3);
const MAX_OUTPUT_BYTES: usize = 256 * 1024;
/// How much of the failing output goes back to the agent.
const FEEDBACK_CHARS: usize = 3_000;
const MAX_CONFIG_BYTES: u64 = 65_536;
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateVerdict {
    Passed,
    Blocked,
    NeedsAttention,
    Unverified,
    Skipped,
}

impl GateVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            GateVerdict::Passed => "passed",
            GateVerdict::Blocked => "blocked",
            GateVerdict::NeedsAttention => "needs_attention",
            GateVerdict::Unverified => "unverified",
            GateVerdict::Skipped => "skipped",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckAutoConfig {
    #[serde(default)]
    pub auto_check: bool,
    /// Also have a model from another vendor review a change whose checks passed (paid: `/check auto review`).
    #[serde(default)]
    pub review: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

/// One finished turn to verify.
#[derive(Clone, Debug)]
pub struct GateRequest<'a> {
    pub root_turn_id: usize,
    pub author: Agent,
    /// The model the author said it ran, when it said (`RINGO_AUTHOR_MODEL` for the receipt).
    pub author_model: Option<String>,
    /// What the author's turn cost, as its CLI reported it (`RINGO_AUTHOR_COST_USD` for the receipt).
    pub author_cost_usd: Option<f64>,
    pub repo: &'a Path,
    pub files_changed: &'a [String],
    /// False on a turn Ringo reviews anyway (Ultra): the gate then runs the checks alone.
    pub review_allowed: bool,
    /// The backend that reviews; None leaves it to `ringo check`, which picks another vendor's than the author.
    pub reviewer: Option<String>,
}

/// The backend `ringo check` picks for this author among those that are installed (`check.py`'s `OTHER_VENDOR`).
pub fn usual_reviewer(author: Agent, installed: impl Fn(&str) -> bool) -> Option<&'static str> {
    let order: &[(&str, &str)] = match check_author(author) {
        "claude" => &[("codex", "codex-chatgpt")],
        "codex" => &[("claude", "claude")],
        "agy" | "grok" => &[("claude", "claude"), ("codex", "codex-chatgpt")],
        _ => &[("codex", "codex-chatgpt"), ("claude", "claude")],
    };
    order
        .iter()
        .find(|(program, _)| installed(program))
        .map(|(_, backend)| *backend)
}

/// How the gate runs `ringo check`: its arguments after `ringo.py`, extra environment, and the deadline.
#[derive(Clone, Debug, PartialEq)]
pub struct CheckInvocation {
    pub repo: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub timeout: Duration,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GateRecord {
    pub root_turn_id: usize,
    pub agent: String,
    pub check_command: Option<String>,
    pub check_exit_code: Option<i32>,
    /// `ringo check`'s reason for its verdict, or why the gate did not run it.
    pub check_summary: String,
    /// What goes back to the agent when the change is blocked: the failing output or the review's findings.
    #[serde(default)]
    pub feedback: String,
    pub cross_vendor_reviewer: Option<String>,
    pub review_summary: Option<String>,
    pub review_model_calls: u32,
    #[serde(default)]
    pub review_cost_usd: Option<f64>,
    #[serde(default)]
    pub receipt: Option<String>,
    pub block_count: u32,
    pub verdict: GateVerdict,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hollow_findings: Vec<HollowTestFinding>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HollowTestFinding {
    pub path: String,
    pub kind: String,
    pub detail: String,
}

impl GateRecord {
    fn new(req: &GateRequest<'_>, block_count: u32, verdict: GateVerdict, summary: impl Into<String>) -> Self {
        GateRecord {
            root_turn_id: req.root_turn_id,
            agent: req.author.name().to_string(),
            check_command: None,
            check_exit_code: None,
            check_summary: summary.into(),
            feedback: String::new(),
            cross_vendor_reviewer: None,
            review_summary: None,
            review_model_calls: 0,
            review_cost_usd: None,
            receipt: None,
            block_count,
            verdict,
            hollow_findings: Vec::new(),
        }
    }

    fn calls(&self) -> String {
        let cost = self.review_cost_usd.map(|c| format!(", ${c:.2}")).unwrap_or_default();
        match (&self.cross_vendor_reviewer, self.review_model_calls) {
            (Some(rev), n) if n > 0 => {
                format!("review by {rev}: {n} model call{}{cost}", if n == 1 { "" } else { "s" })
            }
            _ => "0 model calls".into(),
        }
    }

    /// Single-line verdict shown after the turn.
    pub fn last_line(&self) -> String {
        match self.verdict {
            GateVerdict::Passed => format!("check: passed — {} ({})", self.check_summary, self.calls()),
            GateVerdict::Blocked => format!(
                "check: blocked ({}/{MAX_BLOCKS_PER_ROOT}) — {}; sent back to {} ({})",
                self.block_count,
                self.check_summary,
                self.agent,
                self.calls()
            ),
            GateVerdict::NeedsAttention => format!(
                "check: needs_attention ({}/{MAX_BLOCKS_PER_ROOT} blocks) — {}; not retried again, /check last shows it",
                self.block_count, self.check_summary
            ),
            GateVerdict::Unverified => format!("check: unverified — {}", self.check_summary),
            GateVerdict::Skipped => format!("check: skipped — {}", self.check_summary),
        }
    }

    /// The message sent back to the author agent when the gate returns `Blocked`.
    pub fn retry_prompt(&self) -> String {
        let receipt = self
            .receipt
            .as_deref()
            .map(|r| format!("\n\nThe whole receipt (each check's full log is next to it): {r}"))
            .unwrap_or_default();
        format!(
            "Ringo ran `ringo check` on your change and it is not done ({}/{MAX_BLOCKS_PER_ROOT}): {}.\n\n{}\n\n\
             Fix it here in this folder and say what you changed. If a finding is wrong, say why and leave it.{receipt}",
            self.block_count,
            self.check_summary,
            self.feedback.trim()
        )
    }

    /// Multi-line summary for `/check last`.
    pub fn detailed_report(&self) -> String {
        let mut lines = vec![
            format!(
                "  Last verification gate (root turn #{}, author {}): {}",
                self.root_turn_id,
                self.agent,
                self.verdict.as_str()
            ),
            format!(
                "    blocks: {}/{MAX_BLOCKS_PER_ROOT} · {}",
                self.block_count,
                self.calls()
            ),
        ];
        if let Some(cmd) = &self.check_command {
            let code = self.check_exit_code.map(|c| format!(" (exit {c})")).unwrap_or_default();
            lines.push(format!("    check: `{cmd}`{code} — {}", self.check_summary));
        } else {
            lines.push(format!("    check: {}", self.check_summary));
        }
        if let Some(rev) = &self.cross_vendor_reviewer {
            let detail = self.review_summary.as_deref().unwrap_or("ok");
            lines.push(format!("    review ({rev}): {detail}"));
        }
        if let Some(receipt) = &self.receipt {
            lines.push(format!("    receipt: {receipt}"));
        }
        lines.join("\n")
    }
}

#[derive(Clone, Debug, Default)]
pub struct VerificationGate {
    pub enabled: bool,
    pub review: bool,
    pub custom_command: Option<String>,
    blocks_by_root: HashMap<usize, u32>,
    pub last: Option<GateRecord>,
}

fn project_settings_path(state_root: &Path, repo: &Path) -> PathBuf {
    let canonical = fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(canonical.to_string_lossy().as_bytes());
    let hex: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    state_root.join("project-settings").join(format!("{}.json", &hex[..24]))
}

pub fn load_config_at(state_root: &Path, repo: &Path) -> CheckAutoConfig {
    let path = project_settings_path(state_root, repo);
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return CheckAutoConfig::default();
    };
    if !meta.file_type().is_file() || meta.len() > MAX_CONFIG_BYTES {
        return CheckAutoConfig::default();
    }
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<CheckAutoConfig>(&raw).ok())
        .unwrap_or_default()
}

pub fn save_config_at(state_root: &Path, repo: &Path, cfg: &CheckAutoConfig) -> Result<(), String> {
    let path = project_settings_path(state_root, repo);
    if let Ok(meta) = fs::symlink_metadata(&path)
        && meta.file_type().is_symlink()
    {
        return Err("settings path must not be a symlink".into());
    }
    if let Some(parent) = path.parent() {
        if let Ok(meta) = fs::symlink_metadata(parent)
            && meta.file_type().is_symlink()
        {
            return Err("settings directory must not be a symlink".into());
        }
        fs::create_dir_all(parent).map_err(|e| format!("could not create settings dir: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let body = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp.{}.{nonce}.{seq}", std::process::id()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&tmp)
        .map_err(|e| format!("could not create temp settings file: {e}"))?;
    if let Err(e) = file.write_all(body.as_bytes()).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("could not write settings: {e}"));
    }
    drop(file);
    if let Err(e) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("could not save settings: {e}"));
    }
    Ok(())
}

/// Auto-detects a local zero-model-call project check command whose tool is installed on `PATH`.
pub fn detect_project_check(repo: &Path) -> Option<String> {
    detect_project_check_with(repo, |tool| crate::installed(Path::new(tool)))
}

pub fn detect_project_check_with<F>(repo: &Path, has_tool: F) -> Option<String>
where
    F: Fn(&str) -> bool,
{
    if repo.join("Cargo.toml").is_file() && has_tool("cargo") {
        Some("cargo test --offline".into())
    } else if repo.join("cli/Cargo.toml").is_file() && has_tool("cargo") {
        Some("cargo test --manifest-path cli/Cargo.toml --offline --lib".into())
    } else if (repo.join("pyproject.toml").is_file() || repo.join("pytest.ini").is_file()) && has_tool("pytest") {
        Some("pytest -q".into())
    } else if repo.join("tests").is_dir()
        && (repo.join("ringo.py").is_file() || repo.join("pyproject.toml").is_file())
        && has_tool("python3")
    {
        Some("python3 -m unittest discover -s tests -t . -q".into())
    } else if repo.join("package.json").is_file() && has_tool("npm") {
        Some("npm test --silent".into())
    } else {
        None
    }
}

/// The author as `ringo check --author` takes it (check.py `VENDORS`); `unknown` for any other agent (`@ollama`,
/// custom agents), which check.py still finds a reviewer from another vendor for.
pub fn check_author(agent: Agent) -> &'static str {
    match agent.name() {
        "claude" => "claude",
        "codex" => "codex",
        "agy" => "agy",
        "grok" => "grok",
        _ => "unknown",
    }
}

/// Credentials the checks must not inherit, and that must not quietly turn the review into metered API billing:
/// the subscription CLIs keep their logins in their own config folders (`CLAUDE_CONFIG_DIR`, `CODEX_HOME` stay).
fn is_sensitive_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.ends_with("_API_KEY")
        || upper.ends_with("_TOKEN")
        || upper.ends_with("_SECRET")
        || upper.ends_with("_PASSWORD")
        || upper.ends_with("_COOKIE")
        || upper == "AWS_SECRET_ACCESS_KEY"
}

/// A text without terminal escape sequences and control characters other than newlines and tabs. A sequence never
/// reaches past its line, and one left unfinished loses only its first characters: what a check printed after it is
/// still there to be read.
pub(crate) fn strip_ansi_and_controls(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        if c == '\x1b' {
            rest = &rest[escape_len(rest)..];
        } else if !c.is_control() || matches!(c, '\n' | '\t') {
            out.push(c);
        }
    }
    out
}

/// How much of `rest`, which follows an ESC, belongs to its sequence.
fn escape_len(rest: &str) -> usize {
    let bytes = rest.as_bytes();
    let run = |from: usize, of: std::ops::RangeInclusive<u8>| {
        from + bytes[from..].iter().take_while(|b| of.contains(b)).count()
    };
    let last =
        |at: usize, of: std::ops::RangeInclusive<u8>| at + usize::from(bytes.get(at).is_some_and(|b| of.contains(b)));
    match bytes.first() {
        // CSI: parameters, then a final byte
        Some(b'[') => last(run(1, 0x20..=0x3f), 0x40..=0x7e),
        // OSC, DCS, SOS, PM and APC: a string up to BEL or ST
        Some(b']' | b'P' | b'X' | b'^' | b'_') => match rest.find(['\x07', '\u{9c}', '\x1b', '\n']) {
            Some(end) if rest[end..].starts_with('\x07') => end + 1,
            Some(end) if rest[end..].starts_with("\x1b\\") || rest[end..].starts_with('\u{9c}') => end + 2,
            _ => 1,
        },
        // a charset (`ESC ( B`) and the like: intermediates, then a final byte
        Some(0x20..=0x2f) => last(run(0, 0x20..=0x2f), 0x30..=0x7e),
        Some(0x30..=0x7e) => 1,
        _ => 0,
    }
}

/// The last `max` characters of `text`, cut at a line start when one is near.
fn tail_chars(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let cut: String = text.chars().skip(count - max).collect();
    match cut.find('\n') {
        Some(i) if i < max / 4 => format!("…{}", &cut[i..]),
        _ => format!("…{cut}"),
    }
}

fn read_bounded<R: Read + Send + 'static>(mut reader: R) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        while let Ok(n) = reader.read(&mut chunk) {
            if n == 0 {
                break;
            }
            if buf.len() < MAX_OUTPUT_BYTES {
                let take = (MAX_OUTPUT_BYTES - buf.len()).min(n);
                buf.extend_from_slice(&chunk[..take]);
            }
        }
        let _ = tx.send(buf);
    });
    rx
}

/// Kills the command and everything it started: its process group on Unix (it was started as a group leader), its
/// process tree on Windows (`taskkill /T`), where killing the shell alone left the check running.
fn kill_process_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as libc::pid_t;
        if pid > 0 {
            // SAFETY: plain signal to the process group this child leads (`process_group(0)` at spawn).
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &child.id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// What a bounded command left: its exit code (None when killed), stdout and stderr.
#[derive(Debug)]
pub struct Bounded {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Runs `program args` in `cwd` with credentials removed and `env` added, bounded output, and `timeout`: on expiry the
/// whole process tree is killed and the result is an error. A command that exits but leaves a background child
/// holding its output open returns once `PIPE_GRACE` has passed (on Unix that child is killed with its group).
pub fn run_bounded(
    program: &std::ffi::OsStr,
    args: &[String],
    cwd: &Path,
    env: &[(String, String)],
    timeout: Duration,
) -> Result<Bounded, String> {
    run_bounded_with(program, args, cwd, env, None, timeout)
}

/// The same with a line for its stdin, where a secret is seen by no other program.
fn run_bounded_with(
    program: &std::ffi::OsStr,
    args: &[String],
    cwd: &Path,
    env: &[(String, String)],
    line: Option<&str>,
    timeout: Duration,
) -> Result<Bounded, String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(if line.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    for (k, _) in std::env::vars_os() {
        if k.to_str().is_some_and(is_sensitive_env_key) {
            cmd.env_remove(&k);
        }
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("could not start {}: {e}", program.to_string_lossy()))?;
    if let (Some(line), Some(mut stdin)) = (line, child.stdin.take()) {
        // far below what a pipe holds, so this cannot block; a program that is gone says so itself
        let _ = stdin.write_all(format!("{line}\n").as_bytes());
    }
    let out = child.stdout.take().map(read_bounded);
    let err = child.stderr.take().map(read_bounded);
    let deadline = Instant::now() + timeout;
    let mut pause = Duration::from_millis(2);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if Instant::now() >= deadline => {
                kill_process_tree(&mut child);
                return Err(format!("timed out after {}s", timeout.as_secs()));
            }
            Ok(None) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    kill_process_tree(&mut child);
                    return Err(format!("timed out after {}s", timeout.as_secs()));
                }
                std::thread::sleep(pause.min(left));
                pause = (pause * 2).min(Duration::from_millis(25));
            }
            Err(e) => {
                kill_process_tree(&mut child);
                return Err(format!("could not wait for it: {e}"));
            }
        }
    };
    // A check's background child (a server it started, `sleep 30 &`) keeps the pipes open after the command exits.
    // While any member of the group lives, the group's id cannot be reused, so this reaches only what it left.
    #[cfg(unix)]
    unsafe {
        libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
    }
    let collect = |rx: Option<mpsc::Receiver<Vec<u8>>>| {
        rx.and_then(|rx| rx.recv_timeout(PIPE_GRACE).ok())
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default()
    };
    Ok(Bounded {
        code: status.code(),
        stdout: collect(out),
        stderr: collect(err),
    })
}

/// Runs `ringo check` as the gate invokes it and returns its receipt, or why there is none.
pub fn run_ringo_check(inv: &CheckInvocation) -> Result<Value, String> {
    run_ringo_check_as(inv, None)
}

/// The same with an API key that its review bills. The key is not in `inv`, which can be shown.
fn run_ringo_check_as(inv: &CheckInvocation, key: Option<&billing::Key>) -> Result<Value, String> {
    let script = crate::ringo_home().join("ringo.py");
    if !script.is_file() {
        return Err(format!(
            "ringo check is not installed ({} is missing)",
            script.display()
        ));
    }
    let mut args = vec![script.to_string_lossy().into_owned()];
    args.extend(inv.args.iter().cloned());
    // not in its environment, which it hands on to the checks: those are the project's own commands
    let key = key.and_then(billing::Key::give_review).map(|(_, value)| value);
    if key.is_some() {
        args.push("--reviewer-key-stdin".into());
    }
    let ran = run_bounded_with(&crate::python(), &args, &inv.repo, &inv.env, key, inv.timeout)?;
    ran.stdout
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .and_then(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .filter(|v| v.get("verdict").is_some())
        .ok_or_else(|| {
            let said = ran
                .stderr
                .lines()
                .rev()
                .map(|l| strip_ansi_and_controls(l.trim()))
                .find(|l| !l.is_empty())
                .unwrap_or_else(|| "no output".into());
            format!(
                "ringo check exited {} without a receipt: {}",
                ran.code.map_or("on a signal".into(), |c| c.to_string()),
                crate::parse::short(&said, 160)
            )
        })
}

/// Runs the gate as `/billing` says: where the usual reviewer bills an API key, the review does too and counts toward its
/// day. When that key cannot be used now the checks run alone, and the record says why; the review does not go to the plan
/// instead.
pub fn evaluate_billed(
    gate: &mut VerificationGate,
    root: &Path,
    mut req: GateRequest<'_>,
    run: impl Fn(&CheckInvocation, Option<&billing::Key>) -> Result<Value, String>,
) -> GateRecord {
    let mut key = None;
    let mut why_not = None;
    let installed = |program: &str| crate::installed(Path::new(program));
    if gate.enabled
        && gate.review
        && req.review_allowed
        && !req.files_changed.is_empty()
        && let Some(usual) = usual_reviewer(req.author, installed)
    {
        match billing::for_review(root, usual) {
            Ok(review) if review.key.is_some() => (key, req.reviewer) = (review.key, Some(review.backend)),
            Ok(_) => {}
            Err(why) => (req.review_allowed, why_not) = (false, Some(why)),
        }
    }
    let turn = format!("check {}", crate::task::request_id());
    let mut uncounted = None;
    let mut record = gate.evaluate(req, |inv| {
        let Some(key) = &key else { return run(inv, None) };
        // not started when it could not be counted: the day's limit would not hold
        billing::turn_started(root, key.account, &turn)?;
        let receipt = run(inv, Some(key));
        if let Some((cost, whole)) = receipt.as_ref().ok().and_then(|r| key.check_cost(r)) {
            uncounted = billing::add_cost(root, key.account, &turn, cost, whole).err();
        }
        receipt
    });
    if let Some(why) = why_not {
        record.check_summary.push_str(&format!(" (no review: {why})"));
    }
    if let Some(why) = uncounted {
        record
            .check_summary
            .push_str(&format!(" (its review is not in today's total of /billing: {why})"));
    }
    gate.last = Some(record.clone());
    record
}

/// `evaluate_billed` with the real `ringo check`.
pub fn evaluate_and_bill(gate: &mut VerificationGate, root: &Path, req: GateRequest<'_>) -> GateRecord {
    evaluate_billed(gate, root, req, run_ringo_check_as)
}

/// Runs project verification checks on a remote target via [`crate::runner::Runner`] and writes a local receipt
/// tagged with the remote target label.
pub fn run_remote_check(
    runner: &crate::runner::Runner,
    state: &Path,
    custom_command: Option<&str>,
) -> Result<Value, String> {
    let target_label = runner.target().label();
    let root = runner.target().root_str();
    // Commands already start in the target root, including SSH paths relative to $HOME.
    let project = if runner.is_remote() { "." } else { root.as_str() };
    let checks_path = format!("{project}/.ringo/checks.json");

    // Resolve check commands: custom > remote .ringo/checks.json > remote project detection.
    let mut commands: Vec<(String, String)> = Vec::new();
    let mut limits = Vec::new();
    if let Some(cmd) = custom_command.map(str::trim).filter(|s| !s.is_empty()) {
        commands.push(("custom".to_string(), cmd.to_string()));
    } else if let Ok(bytes) = runner.read_file(&checks_path) {
        // A turn must not get to write its own verification commands. Use the same
        // branch boundary as local checks, and execute only the bytes we compared.
        let git = |args: &[&str]| runner.run_ok(&crate::runner::CommandSpec::new("git").args(args.iter().copied()));
        let mut base = "HEAD".to_string();
        for reference in ["origin/HEAD", "origin/main", "origin/master", "main", "master"] {
            if git(&["rev-parse", "--verify", "--quiet", &format!("{reference}^{{commit}}")]).is_ok() {
                let common = git(&["merge-base", "HEAD", reference])?;
                base = String::from_utf8_lossy(&common).trim().to_owned();
                break;
            }
        }
        if git(&["show", &format!("{base}:./.ringo/checks.json")]).as_deref() != Ok(bytes.as_slice()) {
            return Err("remote .ringo/checks.json is new or changed; review it before running checks".into());
        }
        let val: Value = serde_json::from_slice(&bytes).map_err(|e| format!("remote .ringo/checks.json: {e}"))?;
        let checks = val
            .get("checks")
            .and_then(Value::as_array)
            .ok_or("remote checks must be an array")?;
        for (idx, item) in checks.iter().enumerate() {
            let cmd = item
                .get("run")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| format!("remote check {} needs a run command", idx + 1))?;
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("check-{}", idx + 1));
            let timeout = match item.get("timeout_s") {
                None => CHECK_TIMEOUT,
                Some(value) => value
                    .as_f64()
                    .and_then(|n| Duration::try_from_secs_f64(n).ok())
                    .filter(|d| !d.is_zero() && Instant::now().checked_add(*d).is_some())
                    .ok_or_else(|| format!("remote check {} has an invalid timeout_s", idx + 1))?,
            };
            limits.push(timeout);
            commands.push((name, cmd.to_owned()));
        }
    } else if runner
        .read_file(&format!("{}/Cargo.toml", project.trim_end_matches('/')))
        .is_ok()
        && runner.command_exists("cargo")
    {
        commands.push(("cargo".to_string(), "cargo test --offline".to_string()));
    } else if runner
        .read_file(&format!("{}/package.json", project.trim_end_matches('/')))
        .is_ok()
        && runner.command_exists("npm")
    {
        commands.push(("npm".to_string(), "npm test --silent".to_string()));
    } else if (runner
        .read_file(&format!("{}/pyproject.toml", project.trim_end_matches('/')))
        .is_ok()
        || runner
            .read_file(&format!("{}/pytest.ini", project.trim_end_matches('/')))
            .is_ok())
        && runner.command_exists("pytest")
    {
        commands.push(("pytest".to_string(), "pytest -q".to_string()));
    }

    if commands.is_empty() {
        return Ok(serde_json::json!({
            "verdict": "unverified",
            "reason": format!("no project check found on {target_label} (add .ringo/checks.json)"),
            "target": target_label,
            "checks": []
        }));
    }

    let mut results = Vec::new();
    let mut all_passed = true;
    let mut first_fail_reason = None;
    for (idx, (name, cmd)) in commands.iter().enumerate() {
        let limit = limits.get(idx).copied().unwrap_or(CHECK_TIMEOUT);
        // Bound the process on the target as well as the local transport.
        let spec = if runner.is_remote() {
            crate::runner::CommandSpec::new("timeout").args([
                "-k",
                "5",
                &limit.as_secs_f64().to_string(),
                "sh",
                "-c",
                cmd.as_str(),
            ])
        } else {
            crate::runner::CommandSpec::new("sh").args(["-c", cmd.as_str()])
        }
        .cwd(root.clone());
        let transport = runner.build_command(&spec, false)?;
        let args: Vec<String> = transport.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        let cwd = transport.get_current_dir().unwrap_or(state);
        let out = run_bounded(
            transport.get_program(),
            &args,
            cwd,
            &[],
            limit.saturating_add(Duration::from_secs(20)),
        )?;
        let passed = out.code == Some(0);
        if !passed && all_passed {
            all_passed = false;
            first_fail_reason = Some(format!(
                "remote check `{name}` failed on {target_label} (exit {:?})",
                out.code
            ));
        }
        results.push(serde_json::json!({
            "name": name,
            "run": cmd,
            "exit_code": out.code,
            "passed": passed,
            "timed_out": out.code == Some(124),
            "output_tail": tail_chars(&strip_ansi_and_controls(&format!("{}\n{}", out.stdout, out.stderr)), 4000),
        }));
    }

    let verdict = if all_passed { "done" } else { "not_done" };
    let reason = first_fail_reason.unwrap_or_else(|| {
        format!(
            "{} remote check{} passed on {target_label}",
            commands.len(),
            if commands.len() == 1 { "" } else { "s" }
        )
    });
    let mut receipt = serde_json::json!({
        "verdict": verdict,
        "reason": reason,
        "target": target_label,
        "checks": results,
    });

    let receipts_dir = state.join("verify-receipts");
    if fs::create_dir_all(&receipts_dir).is_ok() {
        let receipt_path = receipts_dir.join(format!("remote-{}.json", crate::task::request_id()));
        if let Ok(body) = serde_json::to_string_pretty(&receipt)
            && fs::write(&receipt_path, body).is_ok()
            && let Some(obj) = receipt.as_object_mut()
        {
            obj.insert(
                "receipt".to_string(),
                Value::String(receipt_path.to_string_lossy().into_owned()),
            );
        }
    }

    Ok(receipt)
}

/// Deterministic hollow-test scan over a unified diff of test files. Zero model calls.
pub fn scan_hollow_tests(diff: &str) -> Vec<HollowTestFinding> {
    let mut findings = Vec::new();
    let mut path = String::new();
    let mut added = Vec::new();
    let mut removed = Vec::new();
    let flush = |path: &str, added: &[String], removed: &[String], findings: &mut Vec<HollowTestFinding>| {
        if path.is_empty() || !is_test_path(path) {
            return;
        }
        let added_text = added.join("\n");
        let removed_text = removed.join("\n");
        if added_text.lines().any(trivial_assertion) {
            findings.push(HollowTestFinding {
                path: path.into(),
                kind: "trivial_assertion".into(),
                detail: "added a trivial assertion that cannot fail".into(),
            });
        }
        if presence_only(&added_text) {
            findings.push(HollowTestFinding {
                path: path.into(),
                kind: "presence_only".into(),
                detail: "test body only checks that a value is present".into(),
            });
        }
        if added_skip(&added_text) {
            findings.push(HollowTestFinding {
                path: path.into(),
                kind: "added_skip".into(),
                detail: "newly added skip/ignore attribute".into(),
            });
        }
        let removed_asserts = count_assertions(&removed_text);
        let added_asserts = count_assertions(&added_text);
        if removed_asserts > added_asserts && removed_asserts > 0 {
            findings.push(HollowTestFinding {
                path: path.into(),
                kind: "deleted_assertions".into(),
                detail: format!("net assertion deletion ({removed_asserts} removed, {added_asserts} added)"),
            });
        }
    };
    // A deleted file is `--- a/<path>` then `+++ /dev/null`, so remember the old path.
    let mut old_path = String::new();
    for line in diff.lines() {
        if line.starts_with("diff ") {
            flush(&path, &added, &removed, &mut findings);
            path.clear();
            old_path.clear();
            added.clear();
            removed.clear();
            continue;
        }
        if let Some(rest) = line.strip_prefix("--- ") {
            old_path = rest.trim().strip_prefix("a/").unwrap_or_default().to_string();
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ ") {
            flush(&path, &added, &removed, &mut findings);
            path = match rest.trim().strip_prefix("b/") {
                Some(new) => new.to_string(),
                None => old_path.clone(),
            };
            added.clear();
            removed.clear();
            continue;
        }
        if let Some(rest) = line.strip_prefix('+') {
            added.push(rest.to_string());
        } else if let Some(rest) = line.strip_prefix('-') {
            removed.push(rest.to_string());
        }
    }
    flush(&path, &added, &removed, &mut findings);
    findings
}

fn is_test_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.contains("test") || lower.ends_with("_spec.rs") || lower.contains("/tests/")
}

fn trivial_assertion(text: &str) -> bool {
    let compact: String = text
        .split('#')
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    matches!(
        compact.trim_end_matches(';'),
        "asserttrue" | "assert(true)" | "self.asserttrue(true)" | "asserttrue(true)"
    ) || compact.starts_with("asserttrue,")
        || compact.contains("assert!(true)")
        || compact.contains("assert_eq!(true,true)")
        || compact.contains("expect(true).tobe(true)")
        || compact.contains("assert(true)")
}

fn presence_only(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let has_presence = lower.contains("is not none") || lower.contains(".is_some()") || lower.contains("tobedefined()");
    let asserts = count_assertions(text);
    has_presence && asserts <= 1 && !lower.contains("assert_eq") && !lower.contains("assert_ne")
}

fn added_skip(text: &str) -> bool {
    text.contains("#[ignore]")
        || text.contains("@pytest.mark.skip")
        || text.contains("pytest.skip(")
        || text.contains("it.skip(")
        || text.contains("describe.skip(")
}

fn count_assertions(text: &str) -> usize {
    let lower = text.to_ascii_lowercase();
    ["assert", "expect(", "should"]
        .iter()
        .map(|needle| lower.matches(needle).count())
        .sum()
}

/// Applies hollow-test findings to a gate record. Findings never silently pass.
pub fn apply_hollow_scan(record: &mut GateRecord, diff: &str) {
    let findings = scan_hollow_tests(diff);
    if findings.is_empty() {
        return;
    }
    record.hollow_findings = findings.clone();
    if matches!(
        record.verdict,
        GateVerdict::Passed | GateVerdict::Unverified | GateVerdict::Skipped
    ) {
        record.verdict = GateVerdict::NeedsAttention;
    }
    let extra = findings
        .iter()
        .map(|f| format!("hollow test {}: {} ({})", f.path, f.kind, f.detail))
        .collect::<Vec<_>>()
        .join("\n");
    if record.feedback.is_empty() {
        record.feedback = extra;
    } else {
        record.feedback = format!("{}\n{extra}", record.feedback);
    }
}

/// Keeps a dissenting cross-vendor finding verbatim on the gate record.
pub fn preserve_dissent(record: &mut GateRecord, finding: &str) {
    if finding.is_empty() {
        return;
    }
    if record.feedback.is_empty() {
        record.feedback = finding.to_string();
    } else if !record.feedback.contains(finding) {
        record.feedback = format!("{}\n{finding}", record.feedback);
    }
    if record.verdict == GateVerdict::Passed {
        record.verdict = GateVerdict::NeedsAttention;
    }
}

/// The failing checks' commands, exit codes and output tails, for the agent.
fn check_feedback(receipt: &Value) -> (String, Option<String>, Option<i32>) {
    let failed: Vec<&Value> = receipt
        .get("checks")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|c| c.get("passed") != Some(&Value::Bool(true)))
                .collect()
        })
        .unwrap_or_default();
    let each = FEEDBACK_CHARS / failed.len().max(1);
    let mut parts = Vec::new();
    for check in &failed {
        let run = check.get("run").and_then(Value::as_str).unwrap_or("?");
        let how = if check.get("timed_out") == Some(&Value::Bool(true)) {
            "timed out".to_string()
        } else {
            check
                .get("exit_code")
                .and_then(Value::as_i64)
                .map_or("failed".into(), |c| format!("exited {c}"))
        };
        let tail = strip_ansi_and_controls(check.get("output_tail").and_then(Value::as_str).unwrap_or(""));
        parts.push(format!(
            "`{run}` {how}. The end of its output:\n```\n{}\n```",
            tail_chars(tail.trim(), each)
        ));
    }
    let first = failed.first();
    (
        parts.join("\n\n"),
        first.and_then(|c| c.get("run").and_then(Value::as_str).map(str::to_string)),
        first
            .and_then(|c| c.get("exit_code").and_then(Value::as_i64))
            .map(|c| c as i32),
    )
}

/// The review's findings, for the agent.
fn review_feedback(receipt: &Value) -> String {
    let findings = receipt
        .pointer("/review/findings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut lines = vec!["The review found:".to_string()];
    for f in findings.iter().take(10) {
        let title = strip_ansi_and_controls(f.get("title").and_then(Value::as_str).unwrap_or("a defect"));
        let at: Vec<&str> = f
            .get("locations")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let at = if at.is_empty() {
            String::new()
        } else {
            format!(" ({})", at.join(", "))
        };
        lines.push(format!("- {}{at}", crate::parse::short(title.trim(), 200)));
    }
    if findings.len() > 10 {
        lines.push(format!("- and {} more", findings.len() - 10));
    }
    if let Some(result) = receipt.pointer("/review/result").and_then(Value::as_str) {
        lines.push(format!("The whole review: {result}"));
    }
    lines.join("\n")
}

impl VerificationGate {
    pub fn load(repo: &Path) -> Self {
        Self::load_at(&crate::state_root(), repo)
    }

    pub fn load_at(state_root: &Path, repo: &Path) -> Self {
        let cfg = load_config_at(state_root, repo);
        Self {
            enabled: cfg.auto_check,
            review: cfg.review,
            custom_command: cfg.command,
            blocks_by_root: HashMap::new(),
            last: None,
        }
    }

    /// `/check auto on` (checks only), `/check auto review` (checks and a paid review), `/check auto off`.
    pub fn set_mode(&mut self, repo: &Path, enabled: bool, review: bool) -> Result<(), String> {
        self.set_mode_at(&crate::state_root(), repo, enabled, review)
    }

    pub fn set_mode_at(&mut self, state_root: &Path, repo: &Path, enabled: bool, review: bool) -> Result<(), String> {
        self.enabled = enabled;
        self.review = enabled && review;
        let cfg = CheckAutoConfig {
            auto_check: self.enabled,
            review: self.review,
            command: self.custom_command.clone(),
        };
        save_config_at(state_root, repo, &cfg)
    }

    pub fn status_line(&self, repo: &Path) -> String {
        let state = match (self.enabled, self.review) {
            (false, _) => "off".to_string(),
            (true, false) => "on (checks only, 0 model calls)".to_string(),
            (true, true) => format!(
                "on with a cross-vendor review (paid: at most ${REVIEW_MAX_COST_USD:.2} and {REVIEW_TIMEOUT_S}s a review)"
            ),
        };
        let cmd = if repo.join(".ringo/checks.json").is_file() {
            ".ringo/checks.json".to_string()
        } else {
            self.custom_command
                .clone()
                .or_else(|| detect_project_check(repo))
                .map(|c| format!("`{c}`"))
                .unwrap_or_else(|| "none detected (add .ringo/checks.json)".into())
        };
        format!(
            "  auto-check is {state} for this project. Checks: {cmd}; at most {MAX_BLOCKS_PER_ROOT} retries a turn. \
             /check auto on|review|off"
        )
    }

    pub fn last_report(&self) -> String {
        match &self.last {
            Some(rec) => rec.detailed_report(),
            None => "  no verification gate has run in this session yet (/check auto on enables it)".into(),
        }
    }

    /// Merges state produced by a background evaluation without clobbering the owner's settings.
    pub fn merge_from(&mut self, other: VerificationGate) {
        for (root, blocks) in other.blocks_by_root {
            let entry = self.blocks_by_root.entry(root).or_insert(0);
            *entry = (*entry).max(blocks);
        }
        if other.last.is_some() {
            self.last = other.last;
        }
    }

    /// How the gate would run `ringo check` for `req`, or None when there is nothing to run: no declared or
    /// detected check, and no review.
    pub fn invocation(&self, req: &GateRequest<'_>) -> Option<(CheckInvocation, Option<String>)> {
        let declared = req.repo.join(".ringo/checks.json").is_file();
        // The owner's command always; a detected one only when the project declares none of its own.
        let test = self
            .custom_command
            .clone()
            .or_else(|| (!declared).then(|| detect_project_check(req.repo)).flatten());
        let review = self.review && req.review_allowed;
        if !declared && test.is_none() && !review {
            return None;
        }
        let mut args: Vec<String> = vec![
            "check".into(),
            "--repo".into(),
            req.repo.to_string_lossy().into_owned(),
            "--author".into(),
            check_author(req.author).into(),
        ];
        if let Some(test) = &test {
            args.extend(["--test".into(), test.clone()]);
        }
        let mut timeout = CHECK_TIMEOUT + SLACK;
        if review {
            args.extend([
                "--timeout".into(),
                REVIEW_TIMEOUT_S.to_string(),
                "--max-cost".into(),
                format!("{REVIEW_MAX_COST_USD}"),
            ]);
            if let Some(reviewer) = &req.reviewer {
                args.extend(["--reviewer".into(), reviewer.clone()]);
            }
            timeout += Duration::from_secs(REVIEW_TIMEOUT_S);
        } else {
            args.push("--no-review".into());
        }
        let mut env = Vec::new();
        if let Some(model) = &req.author_model {
            env.push(("RINGO_AUTHOR_MODEL".to_string(), model.clone()));
        }
        if let Some(cost) = req.author_cost_usd.filter(|c| c.is_finite() && *c >= 0.0) {
            env.push(("RINGO_AUTHOR_COST_USD".to_string(), format!("{cost:.6}")));
        }
        let shown = test.or_else(|| declared.then(|| ".ringo/checks.json".to_string()));
        Some((
            CheckInvocation {
                repo: req.repo.to_path_buf(),
                args,
                env,
                timeout,
            },
            shown,
        ))
    }

    fn block(&mut self, root: usize) -> (u32, GateVerdict) {
        let count = self.blocks_by_root.entry(root).or_insert(0);
        *count = count.saturating_add(1);
        let verdict = if *count >= MAX_BLOCKS_PER_ROOT {
            GateVerdict::NeedsAttention
        } else {
            GateVerdict::Blocked
        };
        (*count, verdict)
    }

    /// Evaluates the post-turn verification gate uniformly across all agents: runs `ringo check` (through
    /// `run_check`, `run_ringo_check` outside tests) and maps its receipt to a gate verdict.
    pub fn evaluate<F>(&mut self, req: GateRequest<'_>, run_check: F) -> GateRecord
    where
        F: FnOnce(&CheckInvocation) -> Result<Value, String>,
    {
        let blocks = self.blocks_by_root.get(&req.root_turn_id).copied().unwrap_or(0);
        let mut rec = if !self.enabled {
            GateRecord::new(&req, blocks, GateVerdict::Skipped, "auto-check is off")
        } else if req.files_changed.is_empty() {
            GateRecord::new(&req, blocks, GateVerdict::Skipped, "no files changed")
        } else {
            match self.invocation(&req) {
                None => GateRecord::new(
                    &req,
                    blocks,
                    GateVerdict::Unverified,
                    "no project check found (add .ringo/checks.json), so nothing executed backs \"done\"",
                ),
                Some((inv, shown)) => {
                    let mut rec = match run_check(&inv) {
                        Ok(receipt) => self.read_receipt(&req, &receipt),
                        Err(why) => GateRecord::new(
                            &req,
                            blocks,
                            GateVerdict::Unverified,
                            format!("the check did not finish: {why}"),
                        ),
                    };
                    rec.check_command = shown;
                    rec
                }
            }
        };
        if self.enabled
            && !req.files_changed.is_empty()
            && let Some(diff) = Self::git_diff(req.repo, req.files_changed)
        {
            apply_hollow_scan(&mut rec, &diff);
        }
        self.last = Some(rec.clone());
        rec
    }

    /// Evaluates the post-turn verification gate on a remote target (container or SSH) via [`crate::runner::Runner`].
    pub fn evaluate_remote(
        &mut self,
        req: GateRequest<'_>,
        runner: &crate::runner::Runner,
        state: &Path,
    ) -> GateRecord {
        let blocks = self.blocks_by_root.get(&req.root_turn_id).copied().unwrap_or(0);
        let mut rec = if !self.enabled {
            GateRecord::new(&req, blocks, GateVerdict::Skipped, "auto-check is off")
        } else if req.files_changed.is_empty() {
            GateRecord::new(&req, blocks, GateVerdict::Skipped, "no files changed")
        } else {
            match run_remote_check(runner, state, self.custom_command.as_deref()) {
                Ok(receipt) => {
                    let mut r = self.read_receipt(&req, &receipt);
                    if self.review && req.review_allowed {
                        r.check_summary
                            .push_str(" (automatic review unavailable on remote targets)");
                    }
                    r.check_command = Some(format!("remote check ({})", runner.target().label()));
                    r
                }
                Err(why) => GateRecord::new(
                    &req,
                    blocks,
                    GateVerdict::Unverified,
                    format!("remote check did not finish: {why}"),
                ),
            }
        };
        if self.enabled && !req.files_changed.is_empty() {
            let mut args = vec!["diff", "--no-ext-diff", "HEAD", "--"];
            args.extend(req.files_changed.iter().map(String::as_str));
            let spec = crate::runner::CommandSpec::new("git")
                .args(args)
                .cwd(runner.target().root_str());
            if let Ok(out) = runner.run(&spec)
                && out.success
            {
                apply_hollow_scan(&mut rec, &out.stdout_string());
            }
        }
        self.last = Some(rec.clone());
        rec
    }

    fn git_diff(repo: &Path, files: &[String]) -> Option<String> {
        let mut args = vec!["diff", "--no-ext-diff", "HEAD", "--"];
        args.extend(files.iter().map(String::as_str));
        let out = Command::new("git").arg("-C").arg(repo).args(&args).output().ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn read_receipt(&mut self, req: &GateRequest<'_>, receipt: &Value) -> GateRecord {
        let blocks = self.blocks_by_root.get(&req.root_turn_id).copied().unwrap_or(0);
        let reason = strip_ansi_and_controls(
            receipt
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("no reason given"),
        );
        let reason = crate::parse::short(reason.trim(), 200);
        let mut rec = match receipt.get("verdict").and_then(Value::as_str) {
            Some("done") => GateRecord::new(req, blocks, GateVerdict::Passed, reason),
            Some("not_done") => {
                let (count, verdict) = self.block(req.root_turn_id);
                let (feedback, _cmd, code) = check_feedback(receipt);
                let mut rec = GateRecord::new(req, count, verdict, reason);
                rec.feedback = feedback;
                rec.check_exit_code = code;
                rec
            }
            Some("needs_attention") => {
                let (count, verdict) = self.block(req.root_turn_id);
                let mut rec = GateRecord::new(req, count, verdict, reason);
                rec.feedback = review_feedback(receipt);
                rec
            }
            Some("unverified") => GateRecord::new(req, blocks, GateVerdict::Unverified, reason),
            // Ringo could not decide (no reviewer, the review failed, the change edited its own checks): the owner's
            // to sort out, never the agent's to "fix".
            Some("blocked") => {
                let fix = receipt
                    .get("fix")
                    .and_then(Value::as_str)
                    .map(|f| format!(" ({})", crate::parse::short(f, 160)))
                    .unwrap_or_default();
                GateRecord::new(
                    req,
                    blocks,
                    GateVerdict::Unverified,
                    format!("ringo check could not decide: {reason}{fix}"),
                )
            }
            other => GateRecord::new(
                req,
                blocks,
                GateVerdict::Unverified,
                format!("ringo check gave no verdict Ringo knows ({other:?})"),
            ),
        };
        rec.receipt = receipt
            .get("folder")
            .and_then(Value::as_str)
            .map(|f| Path::new(f).join("receipt.json").to_string_lossy().into_owned());
        if let Some(review) = receipt
            .get("review")
            .filter(|r| r.get("status").and_then(Value::as_str) != Some("skipped"))
        {
            rec.cross_vendor_reviewer = receipt
                .pointer("/reviewer/backend")
                .and_then(Value::as_str)
                .map(str::to_string);
            let found = review.get("findings").and_then(Value::as_array).map_or(0, Vec::len);
            rec.review_summary = Some(match review.get("error").and_then(Value::as_str) {
                Some(err) => format!("failed: {}", crate::parse::short(err, 160)),
                None if found == 0 => "no defects found".into(),
                None => format!("{found} finding{}", if found == 1 { "" } else { "s" }),
            });
        }
        rec.review_model_calls = receipt
            .pointer("/cost/model_calls")
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32;
        rec.review_cost_usd = receipt.pointer("/cost/cost_usd").and_then(Value::as_f64);
        rec
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ringo-gate-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn stripping_escape_sequences_never_hides_what_was_printed_after_them() {
        for (raw, left) in [
            ("\x1b[1;31mred\x1b[0m\tx\r\ny", "red\tx\ny"),
            ("\x1b(Ba\x1b7b\x1b=c\x1b#8d\x1b%Ge", "abcde"),
            (
                "\x1b]0;title\x07a\x1b]8;;https://x\x1b\\b\x1bPq\x1b\\c\x1b]0;t\u{9c}d",
                "abcd",
            ),
            // unfinished: a check that ends one early must not take its failure with it
            ("\x1b]0;ok\nFAILED one", "0;ok\nFAILED one"),
            ("\x1bPq\x1b[31mFAILED\x1b[0m two", "qFAILED two"),
            ("\x1b[31\nFAILED three", "\nFAILED three"),
            ("\x1b\nFAILED four\x1b", "\nFAILED four"),
            ("\x1b\u{e9}\x1b(\u{e9}\x1b\x1b[mz", "\u{e9}\u{e9}z"),
        ] {
            assert_eq!(strip_ansi_and_controls(raw), left, "{raw:?}");
        }
    }

    #[test]
    fn remote_checks_use_committed_run_commands_and_refuse_edits() {
        let repo = temp_dir("remote-checks");
        let runner = crate::runner::Runner::local(&repo);
        let path = repo.join(".ringo/checks.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"checks":[{"name":"sample","run":"exit 7"}]}"#).unwrap();
        for args in [
            vec!["init", "-b", "main"],
            vec!["add", "."],
            vec![
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.org",
                "commit",
                "-m",
                "checks",
            ],
        ] {
            runner
                .run_ok(&crate::runner::CommandSpec::new("git").args(args))
                .unwrap();
        }
        let receipt = run_remote_check(&runner, &repo, None).unwrap();
        assert_eq!(receipt["checks"][0]["exit_code"], 7);
        fs::write(path, r#"{"checks":[{"run":"touch unexpected"}]}"#).unwrap();
        assert!(run_remote_check(&runner, &repo, None).is_err());
        assert!(!repo.join("unexpected").exists());
        fs::remove_dir_all(repo).unwrap();
    }

    fn agent(name: &str) -> Agent {
        Agent::from_name(name).unwrap()
    }

    fn req<'a>(root: usize, author: Agent, repo: &'a Path, changed: &'a [String]) -> GateRequest<'a> {
        GateRequest {
            root_turn_id: root,
            author,
            author_model: None,
            author_cost_usd: None,
            repo,
            files_changed: changed,
            review_allowed: true,
            reviewer: None,
        }
    }

    fn gate(command: Option<&str>, review: bool) -> VerificationGate {
        VerificationGate {
            enabled: true,
            review,
            custom_command: command.map(str::to_string),
            ..Default::default()
        }
    }

    fn not_done(tail: &str) -> Value {
        json!({"verdict": "not_done", "reason": "check failed: test", "folder": "/s/checks/run1",
               "checks": [{"name": "test", "run": "cargo test", "exit_code": 101, "timed_out": false,
                           "passed": false, "output_tail": tail}],
               "review": {"status": "skipped", "reason": "--no-review", "findings": []},
               "cost": {"model_calls": 0, "cost_usd": null}})
    }

    #[test]
    fn off_by_default_and_review_is_a_separate_setting_kept_outside_the_repo() {
        let state = temp_dir("state");
        let repo = temp_dir("repo");
        let mut gate = VerificationGate::load_at(&state, &repo);
        assert!(!gate.enabled && !gate.review, "auto-check must be off by default");

        gate.set_mode_at(&state, &repo, true, false).unwrap();
        let reloaded = VerificationGate::load_at(&state, &repo);
        assert!(reloaded.enabled && !reloaded.review, "on means checks only");
        gate.set_mode_at(&state, &repo, true, true).unwrap();
        assert!(VerificationGate::load_at(&state, &repo).review);
        gate.set_mode_at(&state, &repo, false, true).unwrap();
        let off = VerificationGate::load_at(&state, &repo);
        assert!(!off.enabled && !off.review, "off turns the review off too");
        // Repo itself stays untouched (no dotfiles written inside repo)
        assert_eq!(fs::read_dir(&repo).unwrap().count(), 0);

        let _ = fs::remove_dir_all(&state);
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn the_usual_reviewer_is_the_one_ringo_check_picks() {
        let pick = |author: &str, installed: &[&str]| usual_reviewer(agent(author), |p| installed.contains(&p));
        for (author, installed, want) in [
            ("claude", &["claude", "codex"][..], Some("codex-chatgpt")),
            ("claude", &["claude"], None),
            ("codex", &["claude", "codex"], Some("claude")),
            ("agy", &["claude", "codex"], Some("claude")),
            ("agy", &["codex"], Some("codex-chatgpt")),
            ("ollama", &["claude", "codex"], Some("codex-chatgpt")),
        ] {
            assert_eq!(pick(author, installed), want, "{author} {installed:?}");
        }
        // the same table as the one `ringo check` uses, which is the one that counts
        let vendors = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../src/vendors.py")).unwrap();
        let bare = |text: &str| text.split_whitespace().collect::<String>();
        let table = "OTHER_VENDOR = {'claude': ['codex-chatgpt'], 'codex': ['claude'], 'agy': ['claude', 'codex-chatgpt'], \
                     'grok': ['claude', 'codex-chatgpt'], 'unknown': ['codex-chatgpt', 'claude'],}";
        assert!(
            bare(&vendors).contains(&bare(table)),
            "vendors.py picks others now: change usual_reviewer too"
        );
    }

    #[test]
    fn no_project_check_and_no_review_is_unverified_without_running_anything() {
        let repo = temp_dir("unverified");
        let changed = vec!["notes.txt".to_string()];
        let mut gate = gate(None, false);
        let rec = gate.evaluate(req(1, agent("claude"), &repo, &changed), |_| {
            panic!("ringo check must not run when there is nothing to run")
        });
        assert_eq!(rec.verdict, GateVerdict::Unverified);
        assert!(rec.last_line().contains("unverified"));

        // If pyproject.toml exists but pytest is absent on PATH, detect_project_check_with returns None.
        fs::write(repo.join("pyproject.toml"), "[project]\nname = \"x\"\n").unwrap();
        assert_eq!(detect_project_check_with(&repo, |_| false), None);
        assert_eq!(
            detect_project_check_with(&repo, |t| t == "pytest"),
            Some("pytest -q".into())
        );
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn checks_only_by_default_and_the_review_is_bounded_when_opted_in() {
        let repo = temp_dir("args");
        let changed = vec!["src/lib.rs".to_string()];
        let ollama = agent("ollama");
        let mut r = req(3, ollama, &repo, &changed);
        r.author_model = Some("qwen3-coder:7b".into());
        r.author_cost_usd = Some(0.0125);

        let (inv, shown) = gate(Some("make test"), false).invocation(&r).unwrap();
        assert_eq!(shown.as_deref(), Some("make test"));
        assert_eq!(
            inv.args,
            [
                "check",
                "--repo",
                &repo.to_string_lossy(),
                "--author",
                "unknown",
                "--test",
                "make test",
                "--no-review"
            ]
        );
        assert!(inv.env.contains(&("RINGO_AUTHOR_COST_USD".into(), "0.012500".into())));
        assert!(
            inv.env
                .contains(&("RINGO_AUTHOR_MODEL".into(), "qwen3-coder:7b".into()))
        );

        let (paid, _) = gate(Some("make test"), true).invocation(&r).unwrap();
        assert!(!paid.args.contains(&"--no-review".to_string()));
        let at = |flag: &str| {
            paid.args
                .iter()
                .position(|a| a == flag)
                .map(|i| paid.args[i + 1].clone())
        };
        assert_eq!(at("--timeout").as_deref(), Some("300"));
        assert_eq!(at("--max-cost").as_deref(), Some("0.5"));
        assert!(paid.timeout > inv.timeout, "the review's time is added to the deadline");

        // an Ultra turn is reviewed by Ultra already: checks only
        r.review_allowed = false;
        let (ultra, _) = gate(Some("make test"), true).invocation(&r).unwrap();
        assert!(ultra.args.contains(&"--no-review".to_string()));

        // a project that declares its checks runs those, not a detected command
        fs::write(repo.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        fs::create_dir_all(repo.join(".ringo")).unwrap();
        fs::write(repo.join(".ringo/checks.json"), r#"{"checks":[{"run":"true"}]}"#).unwrap();
        let (declared, shown) = gate(None, false).invocation(&r).unwrap();
        assert!(!declared.args.contains(&"--test".to_string()), "{:?}", declared.args);
        assert_eq!(shown.as_deref(), Some(".ringo/checks.json"));
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_failed_check_sends_its_output_back_and_stops_after_two_blocks() {
        let repo = temp_dir("blocks");
        let changed = vec!["src/lib.rs".to_string()];
        let mut gate = gate(Some("cargo test"), false);
        let tail = "running 3 tests\ntest a ... ok\ntest b ... FAILED\n\nfailures:\n  left: 2\n right: 3\n";
        let r1 = gate.evaluate(req(7, agent("claude"), &repo, &changed), |inv| {
            assert!(inv.args.contains(&"--no-review".to_string()));
            Ok(not_done(tail))
        });
        assert_eq!(r1.verdict, GateVerdict::Blocked);
        assert_eq!(
            (r1.block_count, r1.review_model_calls, r1.check_exit_code),
            (1, 0, Some(101))
        );
        assert!(r1.last_line().contains("blocked (1/2)"), "{}", r1.last_line());
        assert!(r1.last_line().contains("0 model calls"), "{}", r1.last_line());
        let prompt = r1.retry_prompt();
        assert!(
            prompt.contains("test b ... FAILED") && prompt.contains("right: 3"),
            "{prompt}"
        );
        let receipt = Path::new("/s/checks/run1").join("receipt.json");
        assert!(prompt.contains(&*receipt.to_string_lossy()), "{prompt}");

        let r2 = gate.evaluate(req(7, agent("claude"), &repo, &changed), |_| Ok(not_done("still")));
        assert_eq!(r2.verdict, GateVerdict::NeedsAttention);
        assert_eq!(r2.block_count, 2);
        assert!(r2.last_line().contains("needs_attention (2/2 blocks)"));

        // another root turn starts its own count
        let other = gate.evaluate(req(9, agent("claude"), &repo, &changed), |_| Ok(not_done("x")));
        assert_eq!((other.verdict, other.block_count), (GateVerdict::Blocked, 1));
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn review_defects_block_with_the_findings_and_the_receipts_own_cost() {
        let repo = temp_dir("review");
        let changed = vec!["src/main.rs".to_string()];
        let mut gate = gate(Some("cargo test"), true);
        let receipt = json!({"verdict": "needs_attention", "reason": "the review reported 1 defect",
            "folder": "/s/checks/run2", "reviewer": {"backend": "codex-chatgpt", "vendor": "codex"},
            "checks": [{"name": "test", "run": "cargo test", "exit_code": 0, "passed": true, "output_tail": "ok"}],
            "review": {"status": "done", "result": "/s/checks/run2/review.md",
                       "findings": [{"n": 1, "title": "median() is wrong for even lengths", "locations": ["stats.py:2"]}]},
            "cost": {"model_calls": 2, "cost_usd": 0.031}});
        let rec = gate.evaluate(req(1, agent("claude"), &repo, &changed), |_| Ok(receipt));
        assert_eq!(rec.verdict, GateVerdict::Blocked);
        assert_eq!(rec.cross_vendor_reviewer.as_deref(), Some("codex-chatgpt"));
        assert_eq!(rec.review_model_calls, 2);
        assert!(rec.last_line().contains("2 model calls, $0.03"), "{}", rec.last_line());
        let prompt = rec.retry_prompt();
        assert!(
            prompt.contains("median() is wrong for even lengths (stats.py:2)"),
            "{prompt}"
        );
        assert!(prompt.contains("/s/checks/run2/review.md"), "{prompt}");
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn ringos_own_failures_and_unverified_changes_never_go_back_to_the_agent() {
        let repo = temp_dir("own");
        let changed = vec!["a.py".to_string()];
        let mut gate = gate(Some("pytest -q"), true);
        let cases = [
            Ok(
                json!({"verdict": "blocked", "reason": "the review did not complete: rate limited",
                      "fix": "pass another --reviewer", "cost": {"model_calls": 1}}),
            ),
            Ok(json!({"verdict": "unverified", "reason": "no check ran"})),
            Ok(json!({"verdict": "maybe"})),
            Err("timed out after 1260s".to_string()),
        ];
        for case in cases {
            let rec = gate.evaluate(req(4, agent("codex"), &repo, &changed), |_| case);
            assert_eq!(rec.verdict, GateVerdict::Unverified, "{rec:?}");
            assert_eq!(rec.block_count, 0, "{rec:?}");
        }
        let done = json!({"verdict": "done", "reason": "1 check passed; review skipped (--no-review)",
                          "review": {"status": "skipped", "findings": []}, "cost": {"model_calls": 0}});
        let rec = gate.evaluate(req(4, agent("codex"), &repo, &changed), |_| Ok(done));
        assert_eq!(rec.verdict, GateVerdict::Passed);
        assert_eq!(
            rec.last_line(),
            "check: passed — 1 check passed; review skipped (--no-review) (0 model calls)"
        );
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn every_agent_is_checked_the_same_way_with_an_author_check_py_accepts() {
        let repo = temp_dir("uniform");
        let changed = vec!["src/main.rs".to_string()];
        let seen = RefCell::new(Vec::new());
        for name in ["claude", "codex", "agy", "ollama"] {
            let mut gate = gate(Some("true"), false);
            let rec = gate.evaluate(req(1, agent(name), &repo, &changed), |inv| {
                let at = inv.args.iter().position(|a| a == "--author").unwrap();
                seen.borrow_mut().push(inv.args[at + 1].clone());
                Ok(json!({"verdict": "done", "reason": "1 check passed"}))
            });
            assert_eq!(rec.verdict, GateVerdict::Passed);
        }
        assert_eq!(*seen.borrow(), ["claude", "codex", "agy", "unknown"]);
        let _ = fs::remove_dir_all(&repo);
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_process_group_grandchildren_promptly() {
        let repo = temp_dir("pgkill");
        let start = Instant::now();
        // A background grandchild inherits stdout/stderr; without the group kill the reads would wait 30s.
        let out = run_bounded(
            std::ffi::OsStr::new("sh"),
            &["-c".into(), "sleep 30 & wait".into()],
            &repo,
            &[],
            Duration::from_millis(200),
        );
        assert!(out.unwrap_err().contains("timed out"));
        assert!(start.elapsed() < Duration::from_secs(3), "took {:?}", start.elapsed());
        let _ = fs::remove_dir_all(&repo);
    }

    #[cfg(unix)]
    #[test]
    fn a_command_that_exits_leaving_a_child_on_its_pipes_returns_promptly_with_its_output() {
        let repo = temp_dir("leftover");
        let start = Instant::now();
        let out = run_bounded(
            std::ffi::OsStr::new("sh"),
            &["-c".into(), "sleep 30 & echo done; exit 3".into()],
            &repo,
            &[("RINGO_GATE_TEST".into(), "1".into())],
            Duration::from_secs(20),
        )
        .unwrap();
        assert_eq!(out.code, Some(3));
        assert_eq!(out.stdout.trim(), "done");
        assert!(start.elapsed() < Duration::from_secs(5), "took {:?}", start.elapsed());
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn credentials_are_kept_from_checks_but_subscription_config_folders_are_not() {
        for key in [
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "GH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "DB_PASSWORD",
        ] {
            assert!(is_sensitive_env_key(key), "{key}");
        }
        for key in ["CLAUDE_CONFIG_DIR", "CODEX_HOME", "PATH", "HOME"] {
            assert!(!is_sensitive_env_key(key), "{key}");
        }
    }
}
