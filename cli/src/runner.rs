//! Uniform command runner for local, container (Docker/Podman), and SSH targets.
//!
//! All execution goes through [`Runner`] so the same command logic works locally,
//! inside containers, and over SSH without shell-interpolating arguments or leaking
//! host credentials/environment variables onto remote targets.

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::workspace::{TargetKind, WorkspaceTarget, valid_remote_token};

/// Marker line emitted by the remote wrapper before `exec "$@"` so Ringo can
/// track the remote process / process-group ID for `/kill` and reconnect checks.
pub const PGID_PREFIX: &str = "__RINGO_PGID__";

/// Explicit environment variable allowlist permitted to cross onto a remote target.
/// Secrets, API keys, tokens, and auth sockets are NEVER included.
pub const REMOTE_ENV_ALLOWLIST: &[&str] = &[
    "TERM",
    "NO_COLOR",
    "CLICOLOR",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "COLORTERM",
];

/// Where a [`Runner`] executes commands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecutionTarget {
    Local {
        root: PathBuf,
    },
    Docker {
        name: String,
        container: String,
        root: String,
        user: Option<String>,
    },
    Podman {
        name: String,
        container: String,
        root: String,
        user: Option<String>,
    },
    Ssh {
        name: String,
        host: String,
        user: Option<String>,
        port: Option<u16>,
        root: String,
    },
    Cloud {
        name: String,
        provider: String,
        endpoint: String,
        root: String,
    },
}

impl ExecutionTarget {
    /// Builds an [`ExecutionTarget`] from the local repo path and optional active `/env use` target.
    pub fn from_workspace(local_repo: &Path, ws: Option<&WorkspaceTarget>) -> Self {
        match ws {
            None => Self::Local {
                root: local_repo.to_path_buf(),
            },
            Some(target) => match &target.kind {
                TargetKind::Local { path } => Self::Local {
                    root: PathBuf::from(path),
                },
                TargetKind::Docker {
                    container, path, user, ..
                } => Self::Docker {
                    name: target.name.clone(),
                    container: container.clone(),
                    root: path.clone(),
                    user: user.clone(),
                },
                TargetKind::Podman {
                    container, path, user, ..
                } => Self::Podman {
                    name: target.name.clone(),
                    container: container.clone(),
                    root: path.clone(),
                    user: user.clone(),
                },
                TargetKind::Ssh {
                    host, user, port, path, ..
                } => Self::Ssh {
                    name: target.name.clone(),
                    host: host.clone(),
                    user: user.clone(),
                    port: *port,
                    root: path.clone(),
                },
                TargetKind::Cloud {
                    provider,
                    endpoint,
                    path,
                    ..
                } => Self::Cloud {
                    name: target.name.clone(),
                    provider: provider.clone(),
                    endpoint: endpoint.clone(),
                    root: path.clone(),
                },
            },
        }
    }

    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local { .. })
    }

    pub fn is_remote(&self) -> bool {
        !self.is_local()
    }

    pub fn is_container(&self) -> bool {
        matches!(self, Self::Docker { .. } | Self::Podman { .. })
    }

    pub fn is_ssh(&self) -> bool {
        matches!(self, Self::Ssh { .. })
    }

    /// Name of the active non-local target, or `None` when running locally.
    pub fn target_name(&self) -> Option<&str> {
        match self {
            Self::Local { .. } => None,
            Self::Docker { name, .. }
            | Self::Podman { name, .. }
            | Self::Ssh { name, .. }
            | Self::Cloud { name, .. } => Some(name.as_str()),
        }
    }

    /// Compact display label for headers, logs, and verification receipts.
    pub fn label(&self) -> String {
        match self {
            Self::Local { .. } => "local".to_string(),
            Self::Docker { name, .. } => format!("docker:{name}"),
            Self::Podman { name, .. } => format!("podman:{name}"),
            Self::Ssh { name, .. } => format!("ssh:{name}"),
            Self::Cloud { name, .. } => format!("cloud:{name}"),
        }
    }

    /// Target working directory root as a UTF-8 string.
    pub fn root_str(&self) -> String {
        match self {
            Self::Local { root } => root.to_string_lossy().into_owned(),
            Self::Docker { root, .. }
            | Self::Podman { root, .. }
            | Self::Ssh { root, .. }
            | Self::Cloud { root, .. } => root.clone(),
        }
    }

    /// Validates remote tokens (rejects leading `-`, empty strings, whitespace, and control chars).
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Local { .. } => Ok(()),
            Self::Docker {
                container, user, root, ..
            }
            | Self::Podman {
                container, user, root, ..
            } => {
                valid_remote_token(container, "container name")?;
                if let Some(u) = user {
                    valid_remote_token(u, "container user")?;
                }
                if root.trim().is_empty() || root.chars().any(|c| c.is_control()) {
                    return Err(format!("invalid container path `{root}`"));
                }
                Ok(())
            }
            Self::Ssh { host, user, root, .. } => {
                valid_remote_token(host, "SSH host")?;
                if let Some(u) = user {
                    valid_remote_token(u, "SSH user")?;
                }
                if root.trim().is_empty() || root.chars().any(|c| c.is_control()) {
                    return Err(format!("invalid remote path `{root}`"));
                }
                Ok(())
            }
            Self::Cloud { name, .. } => Err(format!(
                "target `{name}` is a cloud endpoint, which does not support direct command execution yet; use an SSH, Docker, or Podman target"
            )),
        }
    }
}

/// A command to execute through a [`Runner`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: OsString,
    pub args: Vec<OsString>,
    /// Working directory on the target. Defaults to the target's root when `None`.
    pub cwd: Option<String>,
    /// Explicit environment variables to pass. On remote targets, only allowlisted
    /// or explicitly safe non-secret variables are forwarded.
    pub env: Vec<(String, String)>,
    /// Optional bytes to write to the child's stdin.
    pub stdin: Option<Vec<u8>>,
}

impl CommandSpec {
    pub fn new<S: AsRef<OsStr>>(program: S) -> Self {
        Self {
            program: program.as_ref().to_os_string(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            stdin: None,
        }
    }

    pub fn arg<S: AsRef<OsStr>>(mut self, arg: S) -> Self {
        self.args.push(arg.as_ref().to_os_string());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        for arg in args {
            self.args.push(arg.as_ref().to_os_string());
        }
        self
    }

    pub fn cwd<S: Into<String>>(mut self, cwd: S) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn env<K: Into<String>, V: Into<String>>(mut self, key: K, value: V) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn stdin<B: Into<Vec<u8>>>(mut self, bytes: B) -> Self {
        self.stdin = Some(bytes.into());
        self
    }

    /// Converts an already-assembled `std::process::Command` into a [`CommandSpec`].
    /// When `filter_env_allowlist` is true, only variables in [`REMOTE_ENV_ALLOWLIST`]
    /// are kept (guaranteeing no host secrets or API keys cross to a remote target).
    pub fn from_std_command(cmd: &Command, cwd_override: Option<String>, filter_env_allowlist: bool) -> Self {
        let program = cmd.get_program().to_os_string();
        let args = cmd.get_args().map(|a| a.to_os_string()).collect();
        let cwd = cwd_override.or_else(|| cmd.get_current_dir().map(|p| p.to_string_lossy().into_owned()));
        let mut env = Vec::new();
        for (k, v) in cmd.get_envs() {
            let Some(v) = v else { continue };
            let key = k.to_string_lossy().into_owned();
            if filter_env_allowlist && !is_remote_env_allowed(&key) {
                continue;
            }
            env.push((key, v.to_string_lossy().into_owned()));
        }
        Self {
            program,
            args,
            cwd,
            env,
            stdin: None,
        }
    }
}

/// Returns true if `key` is a valid POSIX environment variable identifier.
pub fn is_valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_') && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Returns true if `key` is on the explicit remote env allowlist.
pub fn is_remote_env_allowed(key: &str) -> bool {
    REMOTE_ENV_ALLOWLIST.contains(&key)
}

/// POSIX single-quote escaping: wraps `s` in `'...'` and escapes any embedded `'` as `'\''`.
/// Safe for every POSIX shell (`sh`, `dash`, `ash`, `bash`, `zsh`) with zero expansion of
/// `$`, `` ` ``, `\`, `"`, `*`, `?`, newlines, or spaces.
pub fn posix_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Parses a `__RINGO_PGID__<digits>` marker line emitted by the remote wrapper.
pub fn parse_pgid_line(line: &str) -> Option<u32> {
    let trimmed = line.trim();
    trimmed
        .strip_prefix(PGID_PREFIX)?
        .parse::<u32>()
        .ok()
        .filter(|id| (2..=i32::MAX as u32).contains(id))
}

/// A recorded command invocation for 6.1 parity testing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedCommand {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: Vec<(String, String)>,
}

/// Captured result of running a [`CommandSpec`] to completion.
#[derive(Clone, Debug)]
pub struct RunOutput {
    pub status_code: Option<i32>,
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl RunOutput {
    pub fn stdout_string(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_string(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

/// Executes commands against a local directory, container, or SSH host.
#[derive(Clone, Debug)]
pub struct Runner {
    target: ExecutionTarget,
    recorder: Option<Arc<Mutex<Vec<RecordedCommand>>>>,
}

impl Runner {
    pub fn new(target: ExecutionTarget) -> Self {
        Self { target, recorder: None }
    }

    pub fn local(root: impl Into<PathBuf>) -> Self {
        Self::new(ExecutionTarget::Local { root: root.into() })
    }

    pub fn from_workspace(local_repo: &Path, ws: Option<&WorkspaceTarget>) -> Self {
        Self::new(ExecutionTarget::from_workspace(local_repo, ws))
    }

    /// Attaches a command recorder (used in parity tests to verify identical local invocations).
    pub fn with_recorder(mut self, recorder: Arc<Mutex<Vec<RecordedCommand>>>) -> Self {
        self.recorder = Some(recorder);
        self
    }

    pub fn target(&self) -> &ExecutionTarget {
        &self.target
    }

    pub fn is_local(&self) -> bool {
        self.target.is_local()
    }

    pub fn is_remote(&self) -> bool {
        self.target.is_remote()
    }

    /// Builds a `std::process::Command` ready to spawn for `spec`.
    ///
    /// When `track_pgid` is true on a remote target, the wrapper prints `__RINGO_PGID__$$`
    /// as its first stdout line before `exec`ing the requested program.
    pub fn build_command(&self, spec: &CommandSpec, track_pgid: bool) -> Result<Command, String> {
        self.target.validate()?;

        if let Some(rec) = &self.recorder
            && let Ok(mut list) = rec.lock()
        {
            list.push(RecordedCommand {
                program: spec.program.to_string_lossy().into_owned(),
                args: spec.args.iter().map(|a| a.to_string_lossy().into_owned()).collect(),
                cwd: spec.cwd.clone(),
                env: spec.env.clone(),
            });
        }

        match &self.target {
            ExecutionTarget::Local { root } => {
                let mut cmd = Command::new(&spec.program);
                cmd.args(&spec.args);
                if let Some(cwd) = &spec.cwd {
                    cmd.current_dir(cwd);
                } else {
                    cmd.current_dir(root);
                }
                for (k, v) in &spec.env {
                    cmd.env(k, v);
                }
                Ok(cmd)
            }
            ExecutionTarget::Docker {
                container, root, user, ..
            }
            | ExecutionTarget::Podman {
                container, root, user, ..
            } => {
                let runtime = if matches!(self.target, ExecutionTarget::Docker { .. }) {
                    "docker"
                } else {
                    "podman"
                };
                let cwd = spec.cwd.as_deref().unwrap_or(root.as_str());
                let mut cmd = Command::new(runtime);
                cmd.arg("exec").arg("-i");
                if let Some(u) = user {
                    cmd.arg("-u").arg(u);
                }
                cmd.arg("-w").arg(cwd);
                for (k, v) in &spec.env {
                    if !is_valid_env_key(k) {
                        return Err(format!("invalid environment variable name `{k}`"));
                    }
                    if is_remote_env_allowed(k) {
                        cmd.arg("-e").arg(format!("{k}={v}"));
                    }
                }
                cmd.arg(container);
                if track_pgid {
                    // Positional argv avoids any shell interpolation of program or arguments.
                    cmd.arg("setsid")
                        .arg("sh")
                        .arg("-c")
                        .arg(format!("echo \"{PGID_PREFIX}$$\"; exec \"$@\""))
                        .arg("--")
                        .arg(&spec.program)
                        .args(&spec.args);
                } else {
                    // Direct exec: zero shell layer at all.
                    cmd.arg(&spec.program).args(&spec.args);
                }
                Ok(cmd)
            }
            ExecutionTarget::Ssh {
                host, user, port, root, ..
            } => {
                let cwd = spec.cwd.as_deref().unwrap_or(root.as_str());
                let dest = match user {
                    Some(u) => format!("{u}@{host}"),
                    None => host.clone(),
                };
                let mut cmd = Command::new("ssh");
                // Non-interactive, bounded timeout, and strict host-key checking NEVER disabled.
                cmd.args([
                    "-o",
                    "BatchMode=yes",
                    "-o",
                    "ConnectTimeout=10",
                    "-o",
                    "ServerAliveInterval=15",
                    "-o",
                    "ServerAliveCountMax=3",
                ]);
                if let Some(p) = port {
                    cmd.arg("-p").arg(p.to_string());
                }
                cmd.arg("--").arg(&dest);

                let remote_cmd = build_ssh_remote_command(cwd, spec, track_pgid)?;
                cmd.arg(remote_cmd);
                Ok(cmd)
            }
            ExecutionTarget::Cloud { name, .. } => Err(format!(
                "target `{name}` is a cloud endpoint, which does not support direct command execution yet"
            )),
        }
    }

    /// Runs `spec` to completion and returns its status, stdout, and stderr.
    pub fn run(&self, spec: &CommandSpec) -> Result<RunOutput, String> {
        let mut cmd = self.build_command(spec, false)?;
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        if spec.stdin.is_some() {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("{}: {e}", cmd.get_program().to_string_lossy()))?;
        if let (Some(bytes), Some(mut pipe)) = (&spec.stdin, child.stdin.take()) {
            let data = bytes.clone();
            thread::spawn(move || {
                let _ = pipe.write_all(&data);
            });
        }
        let out = child
            .wait_with_output()
            .map_err(|e| format!("{}: {e}", cmd.get_program().to_string_lossy()))?;
        Ok(RunOutput {
            status_code: out.status.code(),
            success: out.status.success(),
            stdout: out.stdout,
            stderr: out.stderr,
        })
    }

    /// Runs `spec` and returns stdout bytes on exit 0, or a formatted error on non-zero exit.
    pub fn run_ok(&self, spec: &CommandSpec) -> Result<Vec<u8>, String> {
        let out = self.run(spec)?;
        if out.success {
            Ok(out.stdout)
        } else {
            let err = out.stderr_string();
            let trimmed = err.trim();
            if trimmed.is_empty() {
                Err(format!(
                    "`{}` exited with {}",
                    spec.program.to_string_lossy(),
                    out.status_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "signal".to_string())
                ))
            } else {
                Err(trimmed.to_string())
            }
        }
    }

    /// Checks whether a program is available on PATH on the target.
    pub fn command_exists(&self, program: &str) -> bool {
        if self.is_local() {
            return crate::installed(Path::new(program));
        }
        let spec = CommandSpec::new("sh")
            .arg("-c")
            .arg("command -v \"$1\" >/dev/null 2>&1")
            .arg("--")
            .arg(program);
        self.run(&spec).is_ok_and(|o| o.success)
    }

    /// Checks whether `path` is a directory on the target.
    pub fn is_dir(&self, path: &str) -> bool {
        if self.is_local() {
            return Path::new(path).is_dir();
        }
        let spec = CommandSpec::new("test").arg("-d").arg(path);
        self.run(&spec).is_ok_and(|o| o.success)
    }

    /// Reads a file from the target as raw bytes.
    pub fn read_file(&self, path: &str) -> Result<Vec<u8>, String> {
        if self.is_local() {
            return std::fs::read(path).map_err(|e| format!("{path}: {e}"));
        }
        self.run_ok(&CommandSpec::new("cat").arg("--").arg(path))
    }

    /// Checks whether the target root is inside a git repository.
    pub fn is_git_repo(&self) -> bool {
        let spec = CommandSpec::new("git").args(["rev-parse", "--is-inside-work-tree"]);
        self.run(&spec)
            .is_ok_and(|o| o.success && o.stdout_string().trim() == "true")
    }

    /// Stops a remote process / process group by PGID (`TERM`, wait up to `grace`, then `KILL`)
    /// and verifies with `kill -0` that it actually exited.
    ///
    /// Returns `Ok(true)` if the process is confirmed gone, `Ok(false)` if still alive after `KILL`.
    pub fn kill_remote_pgid(&self, pgid: u32, grace: Duration) -> Result<bool, String> {
        if self.is_local() || !(2..=i32::MAX as u32).contains(&pgid) {
            return Err("invalid remote process ID or target".into());
        }
        // Send TERM to process group first, falling back to single PID if not a group leader.
        let term_script = format!("kill -TERM -{pgid} 2>/dev/null || true; kill -TERM {pgid} 2>/dev/null || true");
        let _ = self.run(&CommandSpec::new("sh").args(["-c", &term_script]));

        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            if !self.is_remote_pgid_alive(pgid)? {
                return Ok(true);
            }
            thread::sleep(Duration::from_millis(150));
        }

        // Escalate to KILL.
        let kill_script = format!("kill -KILL -{pgid} 2>/dev/null || true; kill -KILL {pgid} 2>/dev/null || true");
        let _ = self.run(&CommandSpec::new("sh").args(["-c", &kill_script]));
        thread::sleep(Duration::from_millis(100));
        Ok(!self.is_remote_pgid_alive(pgid)?)
    }

    /// Checks whether `pgid` is still alive on the remote target.
    pub fn is_remote_pgid_alive(&self, pgid: u32) -> Result<bool, String> {
        if self.is_local() {
            return Ok(false);
        }
        let check_script = format!(
            "if kill -0 -{pgid} 2>/dev/null || kill -0 {pgid} 2>/dev/null; then echo alive; else echo gone; fi"
        );
        let out = self.run_ok(&CommandSpec::new("sh").args(["-c", &check_script]))?;
        match out.as_slice() {
            b"alive\n" => Ok(true),
            b"gone\n" => Ok(false),
            _ => Err("remote process probe returned no reliable status".into()),
        }
    }
}

fn ssh_path(path: &str) -> String {
    if path == "~" {
        "\"$HOME\"".into()
    } else if let Some(rest) = path.strip_prefix("~/") {
        format!("\"$HOME\"/{}", posix_quote(rest))
    } else {
        posix_quote(path)
    }
}

/// Builds the POSIX-quoted remote command string passed as the final argument to `ssh`.
pub fn build_ssh_remote_command(cwd: &str, spec: &CommandSpec, track_pgid: bool) -> Result<String, String> {
    let mut parts = Vec::new();
    parts.push(format!("cd {}", ssh_path(cwd)));

    let mut exec_part = String::new();
    if track_pgid {
        exec_part.push_str(&format!("echo {PGID_PREFIX}$$ && "));
    }
    for (k, v) in &spec.env {
        if !is_valid_env_key(k) {
            return Err(format!("invalid environment variable name `{k}`"));
        }
        if is_remote_env_allowed(k) {
            exec_part.push_str(k);
            exec_part.push('=');
            exec_part.push_str(&posix_quote(v));
            exec_part.push(' ');
        }
    }
    exec_part.push_str("exec ");
    exec_part.push_str(&posix_quote(&spec.program.to_string_lossy()));
    for arg in &spec.args {
        exec_part.push(' ');
        exec_part.push_str(&posix_quote(&arg.to_string_lossy()));
    }
    parts.push(exec_part);
    Ok(parts.join(" && "))
}

/// Structured result of probing an SSH target with `/env probe`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SshProbeResult {
    pub reached: bool,
    pub folder_found: bool,
    pub is_git: bool,
    pub git_version: Option<String>,
    pub agents_installed: Vec<String>,
    pub agents_signed_in: Vec<String>,
    pub detail: String,
}

/// Probes an SSH target in a single non-interactive SSH round-trip.
/// Never disables strict host-key checking and never runs a model call.
pub fn probe_ssh(name: &str, host: &str, user: Option<&str>, port: Option<u16>, path: &str) -> SshProbeResult {
    let target = ExecutionTarget::Ssh {
        name: name.to_string(),
        host: host.to_string(),
        user: user.map(str::to_string),
        port,
        root: path.to_string(),
    };
    if let Err(e) = target.validate() {
        return SshProbeResult {
            detail: e,
            ..Default::default()
        };
    }

    let dest = match user {
        Some(u) => format!("{u}@{host}"),
        None => host.to_string(),
    };

    // Single probe command: runs from remote $HOME so it still succeeds even if `path` is missing.
    let probe_script = format!(
        "echo RINGO_PROBE=ok; \
         if [ -d {p} ]; then echo RINGO_DIR=yes; else echo RINGO_DIR=no; fi; \
         if command -v git >/dev/null 2>&1; then echo RINGO_GIT=\"$(git --version 2>/dev/null)\"; fi; \
         if [ -d {p} ] && git -C {p} rev-parse --is-inside-work-tree >/dev/null 2>&1; then echo RINGO_IS_GIT=yes; else echo RINGO_IS_GIT=no; fi; \
         for a in claude codex; do if command -v \"$a\" >/dev/null 2>&1; then echo RINGO_AGENT=\"$a\"; fi; done; \
         if [ -f \"$HOME/.claude.json\" ] || [ -d \"$HOME/.claude\" ]; then echo RINGO_AUTH=claude; fi; \
         if [ -f \"$HOME/.codex/auth.json\" ]; then echo RINGO_AUTH=codex; fi",
        p = ssh_path(path),
    );

    let mut cmd = Command::new("ssh");
    cmd.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10"]);
    if let Some(p) = port {
        cmd.arg("-p").arg(p.to_string());
    }
    cmd.arg("--").arg(&dest).arg(&probe_script);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());

    let out = match cmd.output() {
        Ok(o) => o,
        Err(e) => {
            return SshProbeResult {
                detail: format!("ssh unavailable: {e}"),
                ..Default::default()
            };
        }
    };

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);

    if !out.status.success() && !stdout.contains("RINGO_PROBE=ok") {
        let lower = stderr.to_ascii_lowercase();
        let detail = if lower.contains("host key verification failed") || lower.contains("authenticity of host") {
            format!("host key not trusted; run `ssh {dest}` once in your terminal to verify and add it to known_hosts")
        } else if lower.contains("permission denied") {
            format!("SSH authentication failed for {dest} (BatchMode=yes; check your ssh-agent or key)")
        } else if lower.contains("timed out") || lower.contains("could not resolve") {
            format!("could not reach {dest}: {}", stderr.trim())
        } else {
            let msg = stderr.trim();
            if msg.is_empty() {
                format!("ssh exited with {:?}", out.status.code())
            } else {
                msg.lines().next().unwrap_or(msg).to_string()
            }
        };
        return SshProbeResult {
            detail,
            ..Default::default()
        };
    }

    let mut res = SshProbeResult {
        reached: true,
        ..Default::default()
    };
    for line in stdout.lines() {
        if let Some(v) = line.strip_prefix("RINGO_DIR=") {
            res.folder_found = v.trim() == "yes";
        } else if let Some(v) = line.strip_prefix("RINGO_IS_GIT=") {
            res.is_git = v.trim() == "yes";
        } else if let Some(v) = line.strip_prefix("RINGO_GIT=") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                res.git_version = Some(trimmed.to_string());
            }
        } else if let Some(v) = line.strip_prefix("RINGO_AGENT=") {
            let a = v.trim();
            if !a.is_empty() {
                res.agents_installed.push(a.to_string());
            }
        } else if let Some(v) = line.strip_prefix("RINGO_AUTH=") {
            let a = v.trim();
            if !a.is_empty() {
                res.agents_signed_in.push(a.to_string());
            }
        }
    }

    let mut parts = Vec::new();
    if res.folder_found {
        parts.push(format!("folder `{path}` ok"));
    } else {
        parts.push(format!("folder `{path}` not found"));
    }
    if let Some(gv) = &res.git_version {
        parts.push(if res.is_git {
            format!("{gv} (git repo)")
        } else {
            format!("{gv} (not a git repo)")
        });
    } else {
        parts.push("git not found".to_string());
    }
    if res.agents_installed.is_empty() {
        parts.push("no claude/codex on PATH".to_string());
    } else {
        parts.push(format!("agents: {}", res.agents_installed.join(", ")));
    }
    res.detail = parts.join("; ");
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posix_quote_handles_spaces_quotes_and_shell_metacharacters() {
        assert_eq!(posix_quote(""), "''");
        assert_eq!(posix_quote("hello"), "'hello'");
        assert_eq!(posix_quote("hello world"), "'hello world'");
        assert_eq!(
            posix_quote("it's $HOME `id` $(rm -rf /)"),
            "'it'\\''s $HOME `id` $(rm -rf /)'"
        );
        assert_eq!(posix_quote("a\nb"), "'a\nb'");
    }

    #[test]
    fn parse_pgid_line_extracts_digits_only() {
        assert_eq!(parse_pgid_line("__RINGO_PGID__12345"), Some(12345));
        assert_eq!(parse_pgid_line("__RINGO_PGID__42\r\n"), Some(42));
        assert_eq!(parse_pgid_line("{\"type\":\"system\"}"), None);
        assert_eq!(parse_pgid_line("__RINGO_PGID__abc"), None);
        for id in ["0", "1", "4294967295"] {
            assert_eq!(parse_pgid_line(&format!("{PGID_PREFIX}{id}")), None);
        }
    }

    #[test]
    fn local_runner_records_identical_command_and_args() {
        let rec = Arc::new(Mutex::new(Vec::new()));
        let runner = Runner::local("/tmp").with_recorder(rec.clone());
        let spec = CommandSpec::new("echo")
            .args(["hello", "world"])
            .env("TERM", "xterm-256color");
        let cmd = runner.build_command(&spec, false).unwrap();
        assert_eq!(cmd.get_program(), "echo");
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args, vec!["hello", "world"]);

        let recorded = rec.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].program, "echo");
        assert_eq!(recorded[0].args, vec!["hello", "world"]);
    }

    #[test]
    fn docker_runner_passes_args_without_shell_interpolation_and_filters_secrets() {
        let runner = Runner::new(ExecutionTarget::Docker {
            name: "devbox".into(),
            container: "ringo-dev".into(),
            root: "/workspace".into(),
            user: Some("dev".into()),
        });
        let spec = CommandSpec::new("claude")
            .args(["-p", "fix $(rm -rf /) && echo 'hi'"])
            .env("TERM", "xterm")
            .env("ANTHROPIC_API_KEY", "sk-secret-must-not-leak")
            .env("OPENAI_API_KEY", "sk-openai-secret");

        // Non-tracked: direct exec, zero shell.
        let cmd = runner.build_command(&spec, false).unwrap();
        assert_eq!(cmd.get_program(), "docker");
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(args.contains(&"exec".to_string()));
        assert!(args.contains(&"-u".to_string()));
        assert!(args.contains(&"dev".to_string()));
        assert!(args.contains(&"-w".to_string()));
        assert!(args.contains(&"/workspace".to_string()));
        assert!(args.contains(&"TERM=xterm".to_string()));
        assert!(!args.iter().any(|a| a.contains("ANTHROPIC_API_KEY")));
        assert!(!args.iter().any(|a| a.contains("OPENAI_API_KEY")));
        assert!(!args.iter().any(|a| a.contains("sk-secret")));
        assert_eq!(args[args.len() - 3], "claude");
        assert_eq!(args[args.len() - 2], "-p");
        assert_eq!(args[args.len() - 1], "fix $(rm -rf /) && echo 'hi'");

        // PGID-tracked: uses `sh -c 'echo ...; exec "$@"' -- <prog> <args...>` (no interpolation).
        let tracked = runner.build_command(&spec, true).unwrap();
        let t_args: Vec<_> = tracked.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        let dash_dash = t_args.iter().position(|a| a == "--").unwrap();
        assert!(t_args.iter().any(|a| a == "setsid"));
        assert_eq!(t_args[dash_dash + 1], "claude");
        assert_eq!(t_args[dash_dash + 2], "-p");
        assert_eq!(t_args[dash_dash + 3], "fix $(rm -rf /) && echo 'hi'");
    }

    #[test]
    fn ssh_runner_enforces_strict_host_keys_and_rejects_leading_dash_host() {
        let bad = Runner::new(ExecutionTarget::Ssh {
            name: "evil".into(),
            host: "-oProxyCommand=evil".into(),
            user: None,
            port: None,
            root: "/srv/app".into(),
        });
        assert!(bad.build_command(&CommandSpec::new("git"), false).is_err());

        let good = Runner::new(ExecutionTarget::Ssh {
            name: "staging".into(),
            host: "10.0.0.5".into(),
            user: Some("deploy".into()),
            port: Some(2222),
            root: "/srv/my app".into(),
        });
        let spec = CommandSpec::new("git")
            .args(["commit", "-m", "don't expand $HOME"])
            .env("TERM", "xterm")
            .env("ANTHROPIC_API_KEY", "sk-must-not-leak");
        let cmd = good.build_command(&spec, true).unwrap();
        assert_eq!(cmd.get_program(), "ssh");
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(args.contains(&"BatchMode=yes".to_string()));
        assert!(args.contains(&"ConnectTimeout=10".to_string()));
        assert!(args.contains(&"-p".to_string()));
        assert!(args.contains(&"2222".to_string()));
        assert!(args.contains(&"--".to_string()));
        assert!(args.contains(&"deploy@10.0.0.5".to_string()));
        // Strict host key checking must NEVER be disabled.
        assert!(!args.iter().any(|a| a.contains("StrictHostKeyChecking=no")));
        assert!(!args.iter().any(|a| a.contains("UserKnownHostsFile=/dev/null")));
        // Secrets must NEVER appear in the remote command.
        let remote = args.last().unwrap();
        assert!(!remote.contains("ANTHROPIC_API_KEY"));
        assert!(!remote.contains("sk-must-not-leak"));
        assert!(remote.contains("cd '/srv/my app'"));
        assert!(remote.contains("echo __RINGO_PGID__$$ &&"));
        assert!(remote.contains("TERM='xterm'"));
        assert!(remote.contains("exec 'git' 'commit' '-m' 'don'\\''t expand $HOME'"));
    }

    #[cfg(unix)]
    #[test]
    fn tracked_ssh_command_stops_when_cd_fails() {
        assert_eq!(ssh_path("~/my app"), "\"$HOME\"/'my app'");
        let script = build_ssh_remote_command("/dev/null/missing", &CommandSpec::new("echo").arg("ran"), true).unwrap();
        let out = Command::new("sh").args(["-c", &script]).output().unwrap();
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
    }

    #[test]
    fn from_std_command_filters_secrets_when_allowlist_enabled() {
        let mut raw = Command::new("claude");
        raw.arg("-p")
            .env("TERM", "xterm")
            .env("ANTHROPIC_API_KEY", "sk-secret")
            .env("GH_TOKEN", "ghp-secret");
        let spec = CommandSpec::from_std_command(&raw, Some("/work".into()), true);
        assert_eq!(spec.cwd.as_deref(), Some("/work"));
        assert_eq!(spec.env, vec![("TERM".to_string(), "xterm".to_string())]);
    }

    #[test]
    #[cfg(unix)]
    fn local_runner_executes_real_command_with_stdin() {
        let runner = Runner::local("/tmp");
        let out = runner
            .run(&CommandSpec::new("cat").stdin(b"hello remote runner\n".to_vec()))
            .unwrap();
        assert!(out.success);
        assert_eq!(out.stdout_string(), "hello remote runner\n");
    }

    /// Integration test against a real Docker container when `RINGO_TEST_DOCKER_CONTAINER` is set.
    /// Skips cleanly in environments without Docker.
    #[test]
    fn integration_docker_if_available() {
        let Ok(container) = std::env::var("RINGO_TEST_DOCKER_CONTAINER") else {
            return;
        };
        let runner = Runner::new(ExecutionTarget::Docker {
            name: "test".into(),
            container,
            root: "/tmp".into(),
            user: None,
        });
        let out = runner.run(&CommandSpec::new("echo").arg("ringo-ok")).unwrap();
        assert!(out.success);
        assert_eq!(out.stdout_string().trim(), "ringo-ok");
    }

    /// Integration test against a real SSH host when `RINGO_TEST_SSH_HOST` is set.
    /// Skips cleanly in environments without an SSH test target.
    #[test]
    fn integration_ssh_if_available() {
        let Ok(host) = std::env::var("RINGO_TEST_SSH_HOST") else {
            return;
        };
        let user = std::env::var("RINGO_TEST_SSH_USER").ok();
        let res = probe_ssh("test", &host, user.as_deref(), None, "/tmp");
        assert!(res.reached, "SSH probe failed: {}", res.detail);
        assert!(res.folder_found);
    }
}
