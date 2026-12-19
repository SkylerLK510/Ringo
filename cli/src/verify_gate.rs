//! Ringo-owned post-turn verification gate ("done-by-default").
//!
//! Owned uniformly by Ringo's `Session` across all agents (Claude, Codex, `agy`, `@ollama`) rather
//! than relying on vendor-specific Stop hooks. Off by default per project (`/check auto on|off`).
//!
//! Invariants:
//! 1. Project checks run first off the UI thread with zero model calls and process-group timeout kills.
//! 2. At most one cross-vendor review runs on a passing turn (1 model call max).
//! 3. At most two blocks per root `turn_id` (carried across auto-retry turns); the second block
//!    transitions to `NeedsAttention` so an agent can never loop indefinitely.
//! 4. When no project check is configured or its tool is absent from `PATH`, the verdict is
//!    `Unverified` rather than `Passed`.

use crate::Agent;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const MAX_BLOCKS_PER_ROOT: u32 = 2;
pub const MAX_REVIEWS_PER_ROOT: u32 = 1;
const CHECK_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_CHECK_OUTPUT_BYTES: usize = 128 * 1024;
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckOutcome {
    pub passed: bool,
    pub exit_code: i32,
    pub summary: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewOutcome {
    pub passed: bool,
    pub summary: String,
}

#[derive(Clone, Debug)]
pub struct GateRequest<'a> {
    pub root_turn_id: usize,
    pub author: Agent,
    pub configured_agents: &'a [Agent],
    pub repo: &'a Path,
    pub files_changed: &'a [String],
    pub is_check_turn: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateRecord {
    pub root_turn_id: usize,
    pub agent: String,
    pub check_command: Option<String>,
    pub check_exit_code: Option<i32>,
    pub check_summary: String,
    pub cross_vendor_reviewer: Option<String>,
    pub review_summary: Option<String>,
    pub review_model_calls: u32,
    pub block_count: u32,
    pub verdict: GateVerdict,
}

impl GateRecord {
    /// Single-line verdict appended to the end of a turn's reply.
    pub fn last_line(&self) -> String {
        match self.verdict {
            GateVerdict::Passed => match &self.cross_vendor_reviewer {
                Some(rev) if self.review_model_calls > 0 => format!(
                    "check: passed (project checks ok · cross-vendor review by {rev}: {} model call)",
                    self.review_model_calls
                ),
                _ => "check: passed (0 model calls)".into(),
            },
            GateVerdict::Blocked => format!(
                "check: blocked ({}/{MAX_BLOCKS_PER_ROOT}) — {}",
                self.block_count,
                self.reason()
            ),
            GateVerdict::NeedsAttention => format!(
                "check: needs_attention ({}/{MAX_BLOCKS_PER_ROOT} blocks) — {}",
                self.block_count,
                self.reason()
            ),
            GateVerdict::Unverified => format!("check: unverified — {}", self.check_summary),
            GateVerdict::Skipped => format!("check: skipped — {}", self.check_summary),
        }
    }

    /// Concise feedback prompt sent back to the author agent when the gate returns `Blocked`.
    pub fn retry_prompt(&self) -> String {
        if let Some(rev) = &self.cross_vendor_reviewer
            && let Some(summary) = &self.review_summary
            && !summary.is_empty()
        {
            return format!(
                "Ringo's post-turn verification gate blocked this change ({}/{MAX_BLOCKS_PER_ROOT}) after cross-vendor review by {rev}: {summary}. Please fix the issue and re-verify.",
                self.block_count
            );
        }
        let cmd = self.check_command.as_deref().unwrap_or("project check");
        let code = self.check_exit_code.map(|c| format!(" (exit {c})")).unwrap_or_default();
        format!(
            "Ringo's post-turn verification gate blocked this change ({}/{MAX_BLOCKS_PER_ROOT}): `{cmd}` failed{code}: {}. Please fix the failure and re-verify.",
            self.block_count, self.check_summary
        )
    }

    fn reason(&self) -> &str {
        self.review_summary
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.check_summary)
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
                "    blocks: {}/{MAX_BLOCKS_PER_ROOT} · review model calls: {}",
                self.block_count, self.review_model_calls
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
        lines.join("\n")
    }
}

#[derive(Clone, Debug, Default)]
pub struct VerificationGate {
    pub enabled: bool,
    pub custom_command: Option<String>,
    blocks_by_root: HashMap<usize, u32>,
    reviewed_roots: HashSet<usize>,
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

/// Selects a cross-vendor reviewer (different vendor/company than `author`), if one is configured.
pub fn pick_cross_vendor_reviewer(author: Agent, configured: &[Agent]) -> Option<Agent> {
    let author_company = author.spec().company.as_str();
    configured
        .iter()
        .copied()
        .find(|&candidate| candidate != author && candidate.spec().company != author_company)
}

fn is_sensitive_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.ends_with("_API_KEY")
        || upper.ends_with("_TOKEN")
        || upper.ends_with("_SECRET")
        || upper.ends_with("_PASSWORD")
        || upper.ends_with("_COOKIE")
        || upper.starts_with("OPENAI_")
        || upper.starts_with("ANTHROPIC_")
        || upper.starts_with("CLAUDE_")
        || matches!(
            upper.as_str(),
            "AWS_SESSION_TOKEN" | "AWS_SECRET_ACCESS_KEY" | "GITHUB_TOKEN" | "GH_TOKEN"
        )
}

fn strip_ansi_and_controls(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        if !c.is_control() || c == ' ' {
            out.push(c);
        }
    }
    out
}

fn drain_bounded<R: Read>(mut reader: R, cap: usize) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    while let Ok(n) = reader.read(&mut chunk) {
        if n == 0 {
            break;
        }
        if buf.len() < cap {
            let take = (cap - buf.len()).min(n);
            buf.extend_from_slice(&chunk[..take]);
        }
    }
    buf
}

fn kill_process_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as libc::pid_t;
        if pid > 0 {
            // Child was spawned with process_group(0), so -pid signals the entire process group
            // (including grandchildren holding stdout/stderr pipes open).
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Executes a local project check command with zero model calls, stripped secrets, bounded output,
/// and a 120s timeout that kills the entire process group on expiry.
pub fn run_local_check(repo: &Path, command: &str) -> CheckOutcome {
    run_local_check_with_timeout(repo, command, CHECK_TIMEOUT)
}

fn run_local_check_with_timeout(repo: &Path, command: &str, timeout: Duration) -> CheckOutcome {
    let shell = if cfg!(windows) { "cmd" } else { "sh" };
    let flag = if cfg!(windows) { "/C" } else { "-c" };
    let mut cmd = Command::new(shell);
    cmd.args([flag, command])
        .current_dir(repo)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    for (k, _) in std::env::vars_os() {
        if let Some(s) = k.to_str()
            && is_sensitive_env_key(s)
        {
            cmd.env_remove(&k);
        }
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return CheckOutcome {
                passed: false,
                exit_code: -1,
                summary: format!("could not start check: {e}"),
            };
        }
    };
    let stdout_handle = child
        .stdout
        .take()
        .map(|out| std::thread::spawn(move || drain_bounded(out, MAX_CHECK_OUTPUT_BYTES)));
    let stderr_handle = child
        .stderr
        .take()
        .map(|err| std::thread::spawn(move || drain_bounded(err, MAX_CHECK_OUTPUT_BYTES)));

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    kill_process_tree(&mut child);
                    break None;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                kill_process_tree(&mut child);
                break None;
            }
        }
    };

    let stdout_bytes = stdout_handle.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr_bytes = stderr_handle.and_then(|h| h.join().ok()).unwrap_or_default();
    if timed_out {
        return CheckOutcome {
            passed: false,
            exit_code: -1,
            summary: format!("check timed out after {}s", timeout.as_secs()),
        };
    }
    let Some(status) = status else {
        return CheckOutcome {
            passed: false,
            exit_code: -1,
            summary: "check process failed to complete".into(),
        };
    };
    let code = status.code().unwrap_or(-1);
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&stdout_bytes),
        String::from_utf8_lossy(&stderr_bytes)
    );
    let tail = combined
        .lines()
        .rev()
        .map(|l| strip_ansi_and_controls(l.trim()))
        .find(|l| !l.is_empty())
        .unwrap_or_else(|| if status.success() { "ok" } else { "failed" }.into());
    CheckOutcome {
        passed: status.success(),
        exit_code: code,
        summary: crate::parse::short(&tail, 120),
    }
}

/// Runs a real cross-vendor review via `ringo check --reviewer <reviewer>` (1 model call max,
/// bounded by `CHECK_TIMEOUT` and process-group kill).
pub fn run_cross_vendor_review(repo: &Path, author: Agent, reviewer: Agent) -> ReviewOutcome {
    let script = crate::ringo_home().join("ringo.py");
    if !script.is_file() {
        return ReviewOutcome {
            passed: true,
            summary: "cross-vendor review skipped (ringo.py not found)".into(),
        };
    }
    let mut cmd = Command::new(crate::python());
    cmd.arg(&script)
        .args([
            "check",
            "--repo",
            &repo.to_string_lossy(),
            "--author",
            author.name(),
            "--reviewer",
            reviewer.name(),
        ])
        .current_dir(repo)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return ReviewOutcome {
                passed: false,
                summary: format!("could not start cross-vendor review: {e}"),
            };
        }
    };
    let stdout_handle = child
        .stdout
        .take()
        .map(|out| std::thread::spawn(move || drain_bounded(out, MAX_CHECK_OUTPUT_BYTES)));
    let stderr_handle = child
        .stderr
        .take()
        .map(|err| std::thread::spawn(move || drain_bounded(err, MAX_CHECK_OUTPUT_BYTES)));
    let deadline = Instant::now() + CHECK_TIMEOUT;
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    kill_process_tree(&mut child);
                    break None;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                kill_process_tree(&mut child);
                break None;
            }
        }
    };
    let stdout_bytes = stdout_handle.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr_bytes = stderr_handle.and_then(|h| h.join().ok()).unwrap_or_default();
    if timed_out {
        return ReviewOutcome {
            passed: false,
            summary: format!("cross-vendor review timed out after {}s", CHECK_TIMEOUT.as_secs()),
        };
    }
    let stdout_text = String::from_utf8_lossy(&stdout_bytes);
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(stdout_text.trim()) {
        let verdict = val.get("verdict").and_then(|v| v.as_str()).unwrap_or("");
        if verdict == "done" {
            return ReviewOutcome {
                passed: true,
                summary: "cross-vendor review passed".into(),
            };
        }
        let reason = val
            .get("reason")
            .and_then(|v| v.as_str())
            .or_else(|| {
                val.get("review")
                    .and_then(|r| r.get("findings"))
                    .and_then(|f| f.as_array())
                    .and_then(|arr| arr.first())
                    .and_then(|item| item.get("summary").or_else(|| item.get("title")))
                    .and_then(|v| v.as_str())
            })
            .unwrap_or("review reported findings");
        return ReviewOutcome {
            passed: false,
            summary: crate::parse::short(&strip_ansi_and_controls(reason), 120),
        };
    }
    let passed = status.is_some_and(|s| s.success());
    let stderr_tail = String::from_utf8_lossy(&stderr_bytes)
        .lines()
        .rev()
        .map(|l| strip_ansi_and_controls(l.trim()))
        .find(|l| !l.is_empty())
        .unwrap_or_else(|| if passed { "ok" } else { "cross-vendor review failed" }.into());
    ReviewOutcome {
        passed,
        summary: crate::parse::short(&stderr_tail, 120),
    }
}

impl VerificationGate {
    pub fn load(repo: &Path) -> Self {
        Self::load_at(&crate::state_root(), repo)
    }

    pub fn load_at(state_root: &Path, repo: &Path) -> Self {
        let cfg = load_config_at(state_root, repo);
        Self {
            enabled: cfg.auto_check,
            custom_command: cfg.command,
            blocks_by_root: HashMap::new(),
            reviewed_roots: HashSet::new(),
            last: None,
        }
    }

    pub fn set_enabled(&mut self, repo: &Path, enabled: bool) -> Result<(), String> {
        self.set_enabled_at(&crate::state_root(), repo, enabled)
    }

    pub fn set_enabled_at(&mut self, state_root: &Path, repo: &Path, enabled: bool) -> Result<(), String> {
        self.enabled = enabled;
        let cfg = CheckAutoConfig {
            auto_check: self.enabled,
            command: self.custom_command.clone(),
        };
        save_config_at(state_root, repo, &cfg)
    }

    pub fn status_line(&self, repo: &Path) -> String {
        let state = if self.enabled { "on" } else { "off" };
        let cmd = self
            .custom_command
            .clone()
            .or_else(|| detect_project_check(repo))
            .unwrap_or_else(|| "none detected".into());
        format!(
            "  auto-check is {state} for this project (check: `{cmd}`; max {MAX_BLOCKS_PER_ROOT} blocks/turn, max {MAX_REVIEWS_PER_ROOT} cross-vendor review)"
        )
    }

    pub fn last_report(&self) -> String {
        match &self.last {
            Some(rec) => rec.detailed_report(),
            None => "  no verification gate has run in this session yet (/check auto on enables it)".into(),
        }
    }

    /// Merges state produced by a background evaluation without clobbering `enabled` / `custom_command`.
    pub fn merge_from(&mut self, other: VerificationGate) {
        for (root, blocks) in other.blocks_by_root {
            let entry = self.blocks_by_root.entry(root).or_insert(0);
            *entry = (*entry).max(blocks);
        }
        self.reviewed_roots.extend(other.reviewed_roots);
        if other.last.is_some() {
            self.last = other.last;
        }
    }

    /// Evaluates the post-turn verification gate uniformly across all agents.
    ///
    /// Runs project checks first (0 model calls). When no project check is configured or its tool
    /// is missing from `PATH`, returns `Unverified` (not `Passed`). Only when checks pass and a
    /// distinct cross-vendor reviewer is configured (and not yet invoked for `root_turn_id`) does
    /// `run_review` execute.
    pub fn evaluate<FC, FR>(&mut self, req: GateRequest<'_>, run_check: FC, run_review: FR) -> GateRecord
    where
        FC: FnOnce(&Path, &str) -> CheckOutcome,
        FR: FnOnce(Agent, &str) -> ReviewOutcome,
    {
        let agent = req.author.name().to_string();
        if !self.enabled {
            let rec = GateRecord {
                root_turn_id: req.root_turn_id,
                agent,
                check_command: None,
                check_exit_code: None,
                check_summary: "auto-check is off".into(),
                cross_vendor_reviewer: None,
                review_summary: None,
                review_model_calls: 0,
                block_count: self.blocks_by_root.get(&req.root_turn_id).copied().unwrap_or(0),
                verdict: GateVerdict::Skipped,
            };
            self.last = Some(rec.clone());
            return rec;
        }
        if req.is_check_turn || req.files_changed.is_empty() {
            let rec = GateRecord {
                root_turn_id: req.root_turn_id,
                agent,
                check_command: None,
                check_exit_code: None,
                check_summary: if req.is_check_turn {
                    "check turn does not recurse".into()
                } else {
                    "no files changed".into()
                },
                cross_vendor_reviewer: None,
                review_summary: None,
                review_model_calls: 0,
                block_count: self.blocks_by_root.get(&req.root_turn_id).copied().unwrap_or(0),
                verdict: GateVerdict::Skipped,
            };
            self.last = Some(rec.clone());
            return rec;
        }

        let check_cmd = self.custom_command.clone().or_else(|| detect_project_check(req.repo));

        let Some(cmd) = check_cmd else {
            let rec = GateRecord {
                root_turn_id: req.root_turn_id,
                agent,
                check_command: None,
                check_exit_code: None,
                check_summary: "no project check configured or check tool not on PATH".into(),
                cross_vendor_reviewer: None,
                review_summary: None,
                review_model_calls: 0,
                block_count: self.blocks_by_root.get(&req.root_turn_id).copied().unwrap_or(0),
                verdict: GateVerdict::Unverified,
            };
            self.last = Some(rec.clone());
            return rec;
        };

        let outcome = run_check(req.repo, &cmd);
        let (check_exit, check_summary, check_passed) = (Some(outcome.exit_code), outcome.summary, outcome.passed);

        if !check_passed {
            let count = self.blocks_by_root.entry(req.root_turn_id).or_insert(0);
            *count = count.saturating_add(1);
            let blocks = *count;
            let verdict = if blocks >= MAX_BLOCKS_PER_ROOT {
                GateVerdict::NeedsAttention
            } else {
                GateVerdict::Blocked
            };
            let rec = GateRecord {
                root_turn_id: req.root_turn_id,
                agent,
                check_command: Some(cmd),
                check_exit_code: check_exit,
                check_summary,
                cross_vendor_reviewer: None,
                review_summary: None,
                review_model_calls: 0,
                block_count: blocks,
                verdict,
            };
            self.last = Some(rec.clone());
            return rec;
        }

        // Project checks passed with 0 model calls. Run at most 1 cross-vendor review per root turn.
        let mut reviewer_name = None;
        let mut review_summary = None;
        let mut review_calls = 0u32;
        let mut verdict = GateVerdict::Passed;
        let mut blocks = self.blocks_by_root.get(&req.root_turn_id).copied().unwrap_or(0);

        if !self.reviewed_roots.contains(&req.root_turn_id)
            && let Some(reviewer) = pick_cross_vendor_reviewer(req.author, req.configured_agents)
        {
            self.reviewed_roots.insert(req.root_turn_id);
            reviewer_name = Some(reviewer.name().to_string());
            review_calls = 1;
            let changed_list = req.files_changed.join(", ");
            let rev = run_review(reviewer, &changed_list);
            review_summary = Some(rev.summary);
            if !rev.passed {
                let count = self.blocks_by_root.entry(req.root_turn_id).or_insert(0);
                *count = count.saturating_add(1);
                blocks = *count;
                verdict = if blocks >= MAX_BLOCKS_PER_ROOT {
                    GateVerdict::NeedsAttention
                } else {
                    GateVerdict::Blocked
                };
            }
        }

        let rec = GateRecord {
            root_turn_id: req.root_turn_id,
            agent,
            check_command: Some(cmd),
            check_exit_code: check_exit,
            check_summary,
            cross_vendor_reviewer: reviewer_name,
            review_summary,
            review_model_calls: review_calls,
            block_count: blocks,
            verdict,
        };
        self.last = Some(rec.clone());
        rec
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ringo-gate-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn off_by_default_and_persists_per_project_outside_repo() {
        let state = temp_dir("state");
        let repo = temp_dir("repo");
        let mut gate = VerificationGate::load_at(&state, &repo);
        assert!(!gate.enabled, "auto-check must be off by default");

        gate.set_enabled_at(&state, &repo, true).unwrap();
        let reloaded = VerificationGate::load_at(&state, &repo);
        assert!(reloaded.enabled);
        // Repo itself stays untouched (no dotfiles written inside repo)
        assert_eq!(fs::read_dir(&repo).unwrap().count(), 0);

        let _ = fs::remove_dir_all(&state);
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn no_project_check_returns_unverified_not_passed_and_skips_missing_tools() {
        let repo = temp_dir("unverified");
        let claude = Agent::from_name("claude").unwrap();
        let codex = Agent::from_name("codex").unwrap();
        let configured = [claude, codex];
        let mut gate = VerificationGate {
            enabled: true,
            ..Default::default()
        };
        let changed = vec!["notes.txt".into()];
        let rec = gate.evaluate(
            GateRequest {
                root_turn_id: 1,
                author: claude,
                configured_agents: &configured,
                repo: &repo,
                files_changed: &changed,
                is_check_turn: false,
            },
            |_, _| panic!("check runner must not be called when no check is detected"),
            |_, _| panic!("reviewer must not be called when unverified"),
        );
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

    #[cfg(unix)]
    #[test]
    fn timeout_kills_process_group_grandchildren_promptly() {
        let repo = temp_dir("pgkill");
        let start = Instant::now();
        // Spawns a background grandchild that inherits stdout/stderr; without process-group SIGKILL,
        // stdout_handle.join() would block for 30s.
        let out = run_local_check_with_timeout(&repo, "sleep 30 & wait", Duration::from_millis(200));
        let elapsed = start.elapsed();
        assert!(!out.passed);
        assert!(out.summary.contains("timed out"), "summary: {}", out.summary);
        assert!(
            elapsed < Duration::from_secs(3),
            "timed-out grandchild must be killed promptly, took {elapsed:?}"
        );
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn failing_project_check_uses_zero_model_calls_and_caps_at_two_blocks() {
        let repo = temp_dir("blocks");
        fs::write(repo.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        let claude = Agent::from_name("claude").unwrap();
        let codex = Agent::from_name("codex").unwrap();
        let configured = [claude, codex];
        let mut gate = VerificationGate {
            enabled: true,
            custom_command: Some("cargo test --offline".into()),
            ..Default::default()
        };
        let model_calls = Cell::new(0u32);
        let changed = vec!["src/lib.rs".into()];

        let r1 = gate.evaluate(
            GateRequest {
                root_turn_id: 7,
                author: claude,
                configured_agents: &configured,
                repo: &repo,
                files_changed: &changed,
                is_check_turn: false,
            },
            |_, _| CheckOutcome {
                passed: false,
                exit_code: 101,
                summary: "1 test failed".into(),
            },
            |_, _| {
                model_calls.set(model_calls.get() + 1);
                ReviewOutcome {
                    passed: true,
                    summary: "ok".into(),
                }
            },
        );
        assert_eq!(r1.verdict, GateVerdict::Blocked);
        assert_eq!(r1.block_count, 1);
        assert_eq!(r1.review_model_calls, 0);
        assert_eq!(model_calls.get(), 0, "failing check must make 0 model calls");
        assert!(r1.last_line().contains("blocked (1/2)"));
        assert!(r1.retry_prompt().contains("1 test failed"));

        let r2 = gate.evaluate(
            GateRequest {
                root_turn_id: 7,
                author: claude,
                configured_agents: &configured,
                repo: &repo,
                files_changed: &changed,
                is_check_turn: false,
            },
            |_, _| CheckOutcome {
                passed: false,
                exit_code: 101,
                summary: "still failing".into(),
            },
            |_, _| {
                model_calls.set(model_calls.get() + 1);
                ReviewOutcome {
                    passed: true,
                    summary: "ok".into(),
                }
            },
        );
        assert_eq!(r2.verdict, GateVerdict::NeedsAttention);
        assert_eq!(r2.block_count, 2);
        assert_eq!(model_calls.get(), 0);
        assert!(r2.last_line().contains("needs_attention (2/2 blocks)"));
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn passing_turn_runs_at_most_one_cross_vendor_review_uniformly_across_agents() {
        let repo = temp_dir("uniform");
        fs::write(repo.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        let claude = Agent::from_name("claude").unwrap();
        let codex = Agent::from_name("codex").unwrap();
        let agy = Agent::from_name("agy").unwrap();
        let ollama = Agent::from_name("ollama").unwrap();
        let configured = [claude, codex, agy, ollama];
        let changed = vec!["src/main.rs".into()];

        for (idx, author) in configured.iter().enumerate() {
            let mut gate = VerificationGate {
                enabled: true,
                custom_command: Some("cargo test --offline".into()),
                ..Default::default()
            };
            let review_calls = Cell::new(0u32);
            let root = idx + 1;

            let first = gate.evaluate(
                GateRequest {
                    root_turn_id: root,
                    author: *author,
                    configured_agents: &configured,
                    repo: &repo,
                    files_changed: &changed,
                    is_check_turn: false,
                },
                |_, _| CheckOutcome {
                    passed: true,
                    exit_code: 0,
                    summary: "ok".into(),
                },
                |reviewer, _| {
                    assert_ne!(reviewer.spec().company, author.spec().company);
                    review_calls.set(review_calls.get() + 1);
                    ReviewOutcome {
                        passed: true,
                        summary: "looks good".into(),
                    }
                },
            );
            assert_eq!(first.verdict, GateVerdict::Passed);
            assert_eq!(first.review_model_calls, 1);
            assert_eq!(review_calls.get(), 1);

            // Second evaluation on the same root turn must NOT trigger a second review.
            let second = gate.evaluate(
                GateRequest {
                    root_turn_id: root,
                    author: *author,
                    configured_agents: &configured,
                    repo: &repo,
                    files_changed: &changed,
                    is_check_turn: false,
                },
                |_, _| CheckOutcome {
                    passed: true,
                    exit_code: 0,
                    summary: "ok".into(),
                },
                |_, _| {
                    review_calls.set(review_calls.get() + 1);
                    ReviewOutcome {
                        passed: true,
                        summary: "should not run".into(),
                    }
                },
            );
            assert_eq!(second.verdict, GateVerdict::Passed);
            assert_eq!(second.review_model_calls, 0);
            assert_eq!(review_calls.get(), 1, "max 1 cross-vendor review per root turn");
        }
        let _ = fs::remove_dir_all(&repo);
    }
}
