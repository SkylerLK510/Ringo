//! Secrets for one command at a time: Ringo runs the command itself and never hands the value, variable, or file to
//! an agent or to disk. Supports direct hidden input (5.1) and password manager references `op://vault/item/field` and
//! `keychain:SERVICE/ACCOUNT` (5.2).

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering, compiler_fence};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Values shorter than this are refused: hiding them would spoil ordinary text.
pub const MIN_SECRET_CHARS: usize = 6;
/// Replacement emitted in place of any secret occurrence (never reveals length).
pub const REDACTED: &[u8] = b"[redacted]";
/// Maximum redacted output captured from a secret command.
const MAX_OUTPUT: usize = 4 << 20;

/// Overwrite bytes in memory so dropped secret buffers do not linger.
pub fn zeroize_bytes(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        // SAFETY: `b` is a valid mutable byte reference owned exclusively by the caller.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

/// A secret held in memory only for one command. Never logged, never serialized, never displays its value or length.
pub struct SecretValue(Vec<u8>);

impl SecretValue {
    pub fn new(raw: &str) -> Result<Self, String> {
        if raw.chars().count() < MIN_SECRET_CHARS {
            return Err(format!(
                "refused: secret must be at least {MIN_SECRET_CHARS} characters (shorter values would spoil ordinary text)"
            ));
        }
        Ok(Self(raw.as_bytes().to_vec()))
    }

    pub fn from_bytes(mut bytes: Vec<u8>) -> Result<Self, String> {
        let Ok(text) = std::str::from_utf8(&bytes) else {
            zeroize_bytes(&mut bytes);
            return Err("refused: secret is not valid UTF-8".into());
        };
        if text.chars().count() < MIN_SECRET_CHARS {
            zeroize_bytes(&mut bytes);
            return Err(format!(
                "refused: secret must be at least {MIN_SECRET_CHARS} characters (shorter values would spoil ordinary text)"
            ));
        }
        Ok(Self(bytes))
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub(crate) fn as_str(&self) -> &str {
        // Construction guarantees valid UTF-8.
        std::str::from_utf8(&self.0).unwrap_or("")
    }
}

impl Drop for SecretValue {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

impl std::fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[secret]")
    }
}

/// What the owner enters in the hidden box: a raw value (5.1) or a password manager reference (5.2).
pub enum SecretInput {
    Raw(SecretValue),
    Ref(SecretRef),
}

/// A password manager reference (5.2). Ringo stores the reference only, never the resolved value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecretRef {
    OnePassword(String),
    Keychain { service: String, account: String },
}

impl SecretRef {
    pub fn display_ref(&self) -> String {
        match self {
            Self::OnePassword(r) => r.clone(),
            Self::Keychain { service, account } => format!("keychain:{service}/{account}"),
        }
    }
}

/// Returns `Some(...)` if `input` starts with a supported reference scheme (`op://` or `keychain:`).
pub fn parse_ref(input: &str) -> Option<Result<SecretRef, String>> {
    if let Some(rest) = input.strip_prefix("op://") {
        if input.chars().any(char::is_control) {
            return Some(Err("1Password reference cannot contain control characters".into()));
        }
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() < 3 || parts.iter().any(|p| p.is_empty()) || parts[0].starts_with('-') {
            return Some(Err("1Password reference must look like op://vault/item/field".into()));
        }
        return Some(Ok(SecretRef::OnePassword(input.to_string())));
    }
    if let Some(rest) = input.strip_prefix("keychain:") {
        if input.chars().any(char::is_control) {
            return Some(Err("keychain reference cannot contain control characters".into()));
        }
        let Some((service, account)) = rest.split_once('/') else {
            return Some(Err("keychain reference must look like keychain:SERVICE/ACCOUNT".into()));
        };
        if service.is_empty() || account.is_empty() || service.starts_with('-') || account.starts_with('-') {
            return Some(Err("keychain reference must look like keychain:SERVICE/ACCOUNT".into()));
        }
        return Some(Ok(SecretRef::Keychain {
            service: service.to_string(),
            account: account.to_string(),
        }));
    }
    None
}

pub fn is_ref(input: &str) -> bool {
    input.starts_with("op://") || input.starts_with("keychain:")
}

/// Parse hidden-box text as either a 5.2 reference or a 5.1 raw secret value.
pub fn parse_input(input: &str) -> Result<SecretInput, String> {
    if let Some(parsed) = parse_ref(input) {
        return parsed.map(SecretInput::Ref);
    }
    SecretValue::new(input).map(SecretInput::Raw)
}

/// Resolve a 5.2 reference using the real `op` or macOS `security` tool. Never uses a shell.
pub fn resolve_ref(secret_ref: &SecretRef, cancel: &AtomicBool, timeout: Duration) -> Result<SecretValue, String> {
    resolve_ref_with(secret_ref, Path::new("op"), Path::new("security"), cancel, timeout)
}

/// Resolve a 5.2 reference using explicit binary paths (used by tests with stand-in programs).
/// Uses `Stdio::null()` so it never competes with the TUI's stdin, and enforces cancellation and timeout.
pub fn resolve_ref_with(
    secret_ref: &SecretRef,
    op_bin: &Path,
    security_bin: &Path,
    cancel: &AtomicBool,
    timeout: Duration,
) -> Result<SecretValue, String> {
    if cancel.load(Ordering::SeqCst) {
        return Err("cancelled".into());
    }
    let mut cmd = match secret_ref {
        SecretRef::OnePassword(reference) => {
            let mut c = Command::new(op_bin);
            c.args(["read", "--no-newline", "--", reference]);
            c
        }
        SecretRef::Keychain { service, account } => {
            if !cfg!(target_os = "macos") && security_bin == Path::new("security") {
                return Err("macOS Keychain references are only supported on macOS".into());
            }
            let mut c = Command::new(security_bin);
            c.args(["find-generic-password", "-s", service, "-a", account, "-w"]);
            c
        }
    };
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let (mut child, group) = crate::workbench::os::spawn(&mut cmd).map_err(|e| match (secret_ref, e.kind()) {
        (SecretRef::OnePassword(_), std::io::ErrorKind::NotFound) => "1Password CLI (`op`) is not installed".into(),
        (SecretRef::Keychain { .. }, std::io::ErrorKind::NotFound) => "macOS `security` tool is not available".into(),
        _ => format!("could not run password manager tool: {e}"),
    })?;
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let err_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let out_sink = out_buf.clone();
    let err_sink = err_buf.clone();
    let out_reader = thread::spawn(move || {
        if let Some(mut r) = out_pipe.take() {
            let mut tmp = [0u8; 4096];
            while let Ok(n) = r.read(&mut tmp) {
                if n == 0 {
                    break;
                }
                out_sink
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend_from_slice(&tmp[..n]);
                zeroize_bytes(&mut tmp[..n]);
            }
        }
    });
    let err_reader = thread::spawn(move || {
        if let Some(mut r) = err_pipe.take() {
            let mut tmp = [0u8; 4096];
            while let Ok(n) = r.read(&mut tmp) {
                if n == 0 {
                    break;
                }
                let mut g = err_sink.lock().unwrap_or_else(|e| e.into_inner());
                if g.len() < 4096 {
                    let take = (4096 - g.len()).min(n);
                    g.extend_from_slice(&tmp[..take]);
                }
            }
        }
    });
    let started = Instant::now();
    let mut nap = Duration::from_millis(10);
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| format!("wait failed: {e}"))? {
            break status;
        }
        if cancel.load(Ordering::SeqCst) {
            group.kill();
            let _ = child.kill();
            let _ = child.wait();
            let mut stdout = std::mem::take(&mut *out_buf.lock().unwrap_or_else(|e| e.into_inner()));
            zeroize_bytes(&mut stdout);
            return Err("cancelled".into());
        }
        if started.elapsed() >= timeout {
            group.kill();
            let _ = child.kill();
            let _ = child.wait();
            let mut stdout = std::mem::take(&mut *out_buf.lock().unwrap_or_else(|e| e.into_inner()));
            zeroize_bytes(&mut stdout);
            return Err(format!(
                "password manager lookup timed out after {}s",
                timeout.as_secs()
            ));
        }
        thread::sleep(nap);
        nap = (nap * 2).min(Duration::from_millis(40));
    };
    let _ = out_reader.join();
    let _ = err_reader.join();
    let mut stdout = std::mem::take(&mut *out_buf.lock().unwrap_or_else(|e| e.into_inner()));
    let stderr_bytes = std::mem::take(&mut *err_buf.lock().unwrap_or_else(|e| e.into_inner()));
    if !status.success() {
        zeroize_bytes(&mut stdout);
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        let first = stderr.lines().next().unwrap_or("unlock or lookup failed").trim();
        let tool = match secret_ref {
            SecretRef::OnePassword(_) => "op read",
            SecretRef::Keychain { .. } => "security",
        };
        return Err(format!("{tool} failed: {}", crate::parse::short(first, 160)));
    }
    // Strip a single trailing line ending added by `security -w` or older `op read`.
    if stdout.ends_with(b"\r\n") {
        stdout.truncate(stdout.len() - 2);
    } else if stdout.ends_with(b"\n") {
        stdout.truncate(stdout.len() - 1);
    }
    SecretValue::from_bytes(stdout)
}

/// A `run --secret NAME [--why TEXT]: COMMAND` request parsed from a `do` script.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretAsk {
    pub name: String,
    pub command: String,
    pub why: Option<String>,
}

/// Whether a secret variable name is valid (`[A-Za-z_][A-Za-z0-9_]*`).
pub fn valid_secret_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    name.len() <= 128
        && (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// How the secret value reaches the one child process (never as a command-line argument).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    Stdin,
    Env,
}

/// True when `command` reads its secret from stdin (`sudo -S`, `--password-stdin`, `--stdin`) and does NOT reference
/// `$NAME` or `${NAME}` (otherwise `echo "$TOK" | docker login --password-stdin` would see an empty `$TOK`).
pub fn delivery_for(command: &str, name: &str) -> Delivery {
    if references_env_var(command, name) {
        return Delivery::Env;
    }
    let normalized = crate::permissions::without_command_paths(command);
    for segment in split_segments(&normalized) {
        let words: Vec<&str> = segment.split_whitespace().collect();
        let Some((program, args)) = strip_env_prefix(&words) else {
            continue;
        };
        if args.iter().any(|w| {
            let w = trim_quotes(w);
            matches!(w, "--stdin" | "--password-stdin" | "--with-token")
        }) {
            return Delivery::Stdin;
        }
        if program == "sudo" {
            let mut iter = args.iter();
            while let Some(w) = iter.next() {
                let w = trim_quotes(w);
                if w == "--" {
                    break;
                }
                if !w.starts_with('-') {
                    break;
                }
                if matches!(w, "-u" | "-g" | "-p" | "-h" | "-C" | "-D" | "-r" | "-t" | "-U") {
                    iter.next();
                    continue;
                }
                if w == "--stdin" || (!w.starts_with("--") && w[1..].contains('S')) {
                    return Delivery::Stdin;
                }
            }
        }
    }
    Delivery::Env
}

fn references_env_var(command: &str, name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    for pattern in [format!("${{{name}}}"), format!("${name}")] {
        for (idx, _) in command.match_indices(&pattern) {
            if pattern.starts_with("${") {
                return true;
            }
            let after = command[idx + pattern.len()..].chars().next();
            if !after.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
                return true;
            }
        }
    }
    false
}

/// Refuse commands that would sign in to a provider (including through wrappers like `sudo`, `sh -c`, `npx`, `timeout`,
/// `nohup`, or `nice`). Ringo never holds a provider login; use `/setup`.
pub fn is_provider_login(command: &str) -> bool {
    is_provider_login_depth(command, 0)
}

fn is_provider_login_depth(command: &str, depth: usize) -> bool {
    if depth > 4 {
        return false;
    }
    let normalized = crate::permissions::without_command_paths(command);
    for segment in split_segments(&normalized) {
        let words: Vec<&str> = segment.split_whitespace().collect();
        let Some((program, args)) = strip_env_prefix(&words) else {
            continue;
        };
        if matches!(program, "sh" | "bash" | "zsh" | "dash")
            && let Some(pos) = args.iter().position(|w| trim_quotes(w) == "-c")
            && pos + 1 < args.len()
        {
            let rest = args[pos + 1..].join(" ");
            let inner = trim_quotes(&rest);
            if is_provider_login_depth(inner, depth + 1) {
                return true;
            }
        }
        let sub = args
            .iter()
            .map(|w| trim_quotes(w))
            .find(|w| !w.starts_with('-'))
            .unwrap_or("");
        let denied = match program {
            "claude" => matches!(sub, "auth" | "login" | "setup-token"),
            "codex" | "agy" | "grok" | "opencode" | "openai" | "gemini" => matches!(sub, "auth" | "login"),
            "anthropic" => matches!(sub, "auth" | "login"),
            _ => false,
        };
        if denied {
            return true;
        }
    }
    false
}

fn trim_quotes(w: &str) -> &str {
    w.trim_matches(|c| c == '"' || c == '\'')
}

fn split_segments(command: &str) -> impl Iterator<Item = &str> {
    command.split(|c: char| c == '\n' || ";&|()`$".contains(c))
}

/// Skip leading `VAR=val` assignments and common wrappers (`env`, `sudo`, `nohup`, `nice`, `timeout`, `npx`, etc.)
/// to find the executable name and args.
fn strip_env_prefix<'a>(words: &'a [&'a str]) -> Option<(&'a str, &'a [&'a str])> {
    let mut i = 0;
    while i < words.len() {
        let w = trim_quotes(words[i]);
        if w == "env" {
            i += 1;
            while i < words.len() {
                let next = trim_quotes(words[i]);
                if next == "-u" {
                    i += 2;
                    continue;
                }
                if next.starts_with('-') || next.contains('=') {
                    i += 1;
                    continue;
                }
                break;
            }
            continue;
        }
        if matches!(
            w,
            "command" | "exec" | "nohup" | "nice" | "npx" | "bunx" | "pnpx" | "uvx"
        ) {
            i += 1;
            while i < words.len() {
                let next = trim_quotes(words[i]);
                if next == "-n" && w == "nice" {
                    i += 2;
                    continue;
                }
                if next.starts_with('-') {
                    i += 1;
                    continue;
                }
                break;
            }
            continue;
        }
        if w == "timeout" {
            i += 1;
            while i < words.len() && trim_quotes(words[i]).starts_with('-') {
                let next = trim_quotes(words[i]);
                i += if matches!(next, "-s" | "-k") { 2 } else { 1 };
            }
            if i < words.len() {
                i += 1;
            }
            continue;
        }
        if w == "sudo" {
            let mut j = i + 1;
            while j < words.len() {
                let next = trim_quotes(words[j]);
                if next == "--" {
                    j += 1;
                    break;
                }
                if matches!(next, "-u" | "-g" | "-p" | "-h" | "-C" | "-D" | "-r" | "-t" | "-U") {
                    j += 2;
                    continue;
                }
                if next.starts_with('-') {
                    j += 1;
                    continue;
                }
                break;
            }
            if j < words.len()
                && matches!(
                    trim_quotes(words[j]),
                    "claude"
                        | "codex"
                        | "agy"
                        | "grok"
                        | "opencode"
                        | "openai"
                        | "gemini"
                        | "anthropic"
                        | "sh"
                        | "bash"
                        | "zsh"
                )
            {
                i = j;
                continue;
            }
            return Some((w, &words[i + 1..]));
        }
        if let Some((k, _)) = w.split_once('=')
            && valid_secret_name(k)
        {
            i += 1;
            continue;
        }
        return Some((w, &words[i + 1..]));
    }
    None
}

/// Streaming redactor that removes a secret in raw, base64, and URL-encoded forms, including across read boundaries.
pub struct Redactor {
    /// Deduplicated needles sorted longest-first.
    needles: Vec<Vec<u8>>,
    max_len: usize,
    buf: Vec<u8>,
}

impl Redactor {
    pub fn new(secret: &SecretValue) -> Self {
        Self::from_bytes(secret.as_bytes())
    }

    pub fn from_bytes(raw: &[u8]) -> Self {
        let mut needles: Vec<Vec<u8>> = Vec::new();
        let mut add = |candidate: Vec<u8>| {
            if candidate.len() >= MIN_SECRET_CHARS && !needles.contains(&candidate) {
                needles.push(candidate);
            }
        };

        add(raw.to_vec());
        let mut trimmed = raw;
        while trimmed.ends_with(b"\n") || trimmed.ends_with(b"\r") {
            trimmed = &trimmed[..trimmed.len() - 1];
        }
        if trimmed.len() >= MIN_SECRET_CHARS {
            add(trimmed.to_vec());
        }

        // Base64 forms: standard, URL-safe, with and without padding, with and without trailing newline, and wrapped.
        let mut with_nl = raw.to_vec();
        with_nl.push(b'\n');
        let mut with_crlf = raw.to_vec();
        with_crlf.extend_from_slice(b"\r\n");
        for sample in [raw, trimmed, &with_nl, &with_crlf] {
            if sample.is_empty() {
                continue;
            }
            let std_pad = STANDARD.encode(sample);
            add(std_pad.as_bytes().to_vec());
            add(STANDARD_NO_PAD.encode(sample).into_bytes());
            add(URL_SAFE.encode(sample).into_bytes());
            add(URL_SAFE_NO_PAD.encode(sample).into_bytes());
            for width in [64usize, 76usize] {
                if std_pad.len() > width {
                    add(wrap_lines(&std_pad, width, "\n").into_bytes());
                    add(wrap_lines(&std_pad, width, "\r\n").into_bytes());
                }
            }
        }
        zeroize_bytes(&mut with_nl);
        zeroize_bytes(&mut with_crlf);

        // URL-encoded forms: uppercase & lowercase percent encoding, and form-urlencoded (`+` for space).
        for sample in [raw, trimmed] {
            if sample.is_empty() {
                continue;
            }
            add(percent_encode(sample, true, false).into_bytes());
            add(percent_encode(sample, false, false).into_bytes());
            add(percent_encode(sample, true, true).into_bytes());
            add(percent_encode(sample, false, true).into_bytes());
        }

        needles.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        let max_len = needles.first().map_or(0, Vec::len);
        Self {
            needles,
            max_len,
            buf: Vec::new(),
        }
    }

    /// Feed the next chunk from stdout/stderr and return bytes safe to emit now.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        if self.needles.is_empty() {
            return chunk.to_vec();
        }
        self.buf.extend_from_slice(chunk);
        self.drain(false)
    }

    /// Flush remaining buffered bytes once the stream ends.
    pub fn finish(mut self) -> Vec<u8> {
        if self.needles.is_empty() {
            return std::mem::take(&mut self.buf);
        }
        self.drain(true)
    }

    fn drain(&mut self, eof: bool) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.buf.len());
        let mut i = 0;
        let len = self.buf.len();
        while i < len {
            let rest = &self.buf[i..];
            if let Some(needle_len) = self.match_prefix_needle(rest) {
                out.extend_from_slice(REDACTED);
                i += needle_len;
                continue;
            }
            if !eof && rest.len() < self.max_len && self.is_proper_prefix_of_any(rest) {
                break;
            }
            out.push(self.buf[i]);
            i += 1;
        }
        if i > 0 {
            zeroize_bytes(&mut self.buf[..i]);
            self.buf.drain(..i);
        }
        out
    }

    fn match_prefix_needle(&self, haystack: &[u8]) -> Option<usize> {
        self.needles.iter().find(|n| haystack.starts_with(n)).map(Vec::len)
    }

    fn is_proper_prefix_of_any(&self, candidate: &[u8]) -> bool {
        self.needles
            .iter()
            .any(|n| n.len() > candidate.len() && n.starts_with(candidate))
    }
}

impl Drop for Redactor {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.buf);
        for n in &mut self.needles {
            zeroize_bytes(n);
        }
    }
}

fn wrap_lines(s: &str, width: usize, sep: &str) -> String {
    let mut out = String::with_capacity(s.len() + (s.len() / width) * sep.len());
    for (idx, chunk) in s.as_bytes().chunks(width).enumerate() {
        if idx > 0 {
            out.push_str(sep);
        }
        out.push_str(std::str::from_utf8(chunk).unwrap_or(""));
    }
    out
}

fn percent_encode(bytes: &[u8], upper: bool, space_as_plus: bool) -> String {
    let hex: &[u8; 16] = if upper {
        b"0123456789ABCDEF"
    } else {
        b"0123456789abcdef"
    };
    let mut out = String::with_capacity(bytes.len() * 3);
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else if space_as_plus && b == b' ' {
            out.push('+');
        } else {
            out.push('%');
            out.push(hex[(b >> 4) as usize] as char);
            out.push(hex[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// Output of running a secret command (always already redacted).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SecretResult {
    pub ok: bool,
    pub code: Option<i32>,
    pub timed_out: bool,
    pub output: String,
    pub took_ms: u64,
    #[serde(default)]
    pub error: Option<String>,
}

/// Runs one command with `secret` passed via stdin (for `sudo -S` and friends) or as env var `name` (never argv).
/// Streams stdout and stderr through `Redactor` as bytes arrive so raw secret bytes never sit in the reply or log.
pub fn run_secret_command(
    name: &str,
    command: &str,
    secret: &SecretValue,
    cwd: &Path,
    wrap: &[String],
    limit: Duration,
    cancel: &AtomicBool,
) -> Result<SecretResult, String> {
    if !valid_secret_name(name) {
        return Err(format!("invalid secret variable name `{name}`"));
    }
    if is_provider_login(command) {
        return Err("refused: Ringo never handles provider logins with --secret; use /setup instead".into());
    }
    if cancel.load(Ordering::SeqCst) {
        return Err("cancelled".into());
    }
    let delivery = delivery_for(command, name);
    let (mut reader, writer) = std::io::pipe().map_err(|e| format!("could not create pipe: {e}"))?;
    let mut cmd = crate::workbench::exec::shell(command, cwd, wrap, None);
    for (key, _) in std::env::vars_os() {
        if crate::withheld(&key.to_string_lossy()) {
            cmd.env_remove(&key);
        }
    }
    cmd.env("RINGO_CHILD", "1");
    match delivery {
        Delivery::Stdin => {
            cmd.env_remove(name);
            cmd.stdin(Stdio::piped());
        }
        Delivery::Env => {
            cmd.env(name, secret.as_str());
            cmd.stdin(Stdio::null());
        }
    }
    cmd.stdout(writer.try_clone().map_err(|e| format!("could not clone pipe: {e}"))?)
        .stderr(writer);
    let started = Instant::now();
    let (mut child, group) =
        crate::workbench::os::spawn(&mut cmd).map_err(|e| format!("could not start command: {e}"))?;
    drop(cmd);

    if delivery == Delivery::Stdin
        && let Some(mut stdin) = child.stdin.take()
    {
        let mut payload = Vec::with_capacity(secret.as_bytes().len() + 1);
        payload.extend_from_slice(secret.as_bytes());
        if !payload.ends_with(b"\n") {
            payload.push(b'\n');
        }
        thread::spawn(move || {
            let _ = stdin.write_all(&payload);
            let _ = stdin.flush();
            zeroize_bytes(&mut payload);
        });
    }

    let mut redactor = Redactor::new(secret);
    let captured = Arc::new(Mutex::new((Vec::<u8>::new(), false)));
    let sink = captured.clone();
    let pump = thread::spawn(move || {
        let mut chunk = [0u8; 8 << 10];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let clean = redactor.push(&chunk[..n]);
                    zeroize_bytes(&mut chunk[..n]);
                    let mut buf = sink.lock().unwrap_or_else(|e| e.into_inner());
                    if !clean.is_empty() {
                        let (out, trunc) = &mut *buf;
                        append_bounded(out, trunc, &clean);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let tail = redactor.finish();
        if !tail.is_empty() {
            let mut buf = sink.lock().unwrap_or_else(|e| e.into_inner());
            let (out, trunc) = &mut *buf;
            append_bounded(out, trunc, &tail);
        }
    });

    let mut timed_out = false;
    let mut cancelled = false;
    let mut nap = Duration::from_millis(5);
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| format!("wait failed: {e}"))? {
            break status;
        }
        if cancel.load(Ordering::SeqCst) {
            cancelled = true;
            group.kill();
            let _ = child.kill();
            break child.wait().map_err(|e| format!("wait failed: {e}"))?;
        }
        if started.elapsed() >= limit {
            timed_out = true;
            group.kill();
            let _ = child.kill();
            break child.wait().map_err(|e| format!("wait failed: {e}"))?;
        }
        thread::sleep(nap);
        nap = (nap * 2).min(Duration::from_millis(40));
    };
    // Ensure no background child spawned by the secret command survives holding the secret in its environment.
    group.kill();
    let grace = Instant::now();
    while !pump.is_finished() && grace.elapsed() < Duration::from_millis(400) {
        thread::sleep(Duration::from_millis(5));
    }
    let (bytes, truncated) = std::mem::take(&mut *captured.lock().unwrap_or_else(|e| e.into_inner()));
    let mut output = String::from_utf8_lossy(&bytes).into_owned();
    if truncated {
        output.push_str("\n[output truncated]\n");
    }
    let ok = !timed_out && !cancelled && status.success();
    let error = if cancelled {
        Some("cancelled".into())
    } else if timed_out {
        Some(format!("timed out after {}s", limit.as_secs()))
    } else {
        None
    };
    Ok(SecretResult {
        ok,
        code: status.code(),
        timed_out,
        output,
        took_ms: started.elapsed().as_millis() as u64,
        error,
    })
}

fn append_bounded(buf: &mut Vec<u8>, truncated: &mut bool, data: &[u8]) {
    if buf.len() >= MAX_OUTPUT {
        *truncated = true;
        return;
    }
    let room = MAX_OUTPUT - buf.len();
    if data.len() > room {
        buf.extend_from_slice(&data[..room]);
        *truncated = true;
    } else {
        buf.extend_from_slice(data);
    }
}

/// Request sent from `ringo do --mcp` to `Session`'s in-memory `SecretBroker` over a private socket.
/// Contains no secret value.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BrokerRequest {
    pub steps_hash: String,
    pub name: String,
    pub command: String,
}

/// An approved single-use secret execution held strictly in `Session`'s memory.
pub struct ApprovedSecret {
    pub steps_hash: String,
    pub name: String,
    pub command: String,
    pub input: SecretInput,
    pub cwd: PathBuf,
    pub wrap: Vec<String>,
    pub limit: Duration,
}

impl std::fmt::Debug for ApprovedSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApprovedSecret")
            .field("name", &self.name)
            .field("command", &self.command)
            .field("input", &"[secret]")
            .finish()
    }
}

/// Client helper called by `ringo do --mcp` to ask the shell to execute an approved secret command.
#[cfg(unix)]
pub fn request_via_socket(socket: &Path, req: &BrokerRequest) -> Result<SecretResult, String> {
    use std::os::unix::net::UnixStream;
    let mut stream = UnixStream::connect(socket).map_err(|e| format!("could not reach Ringo's secret runner: {e}"))?;
    let line = serde_json::to_string(req).map_err(|e| e.to_string())?;
    writeln!(stream, "{line}").map_err(|e| format!("could not send secret request: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("could not flush secret request: {e}"))?;
    let mut reply = String::new();
    BufReader::new(stream)
        .read_line(&mut reply)
        .map_err(|e| format!("could not read secret runner reply: {e}"))?;
    serde_json::from_str(&reply).map_err(|e| format!("bad secret runner reply: {e}"))
}

#[cfg(not(unix))]
pub fn request_via_socket(_socket: &Path, _req: &BrokerRequest) -> Result<SecretResult, String> {
    Err("run --secret requires a Unix domain socket in this build".into())
}

/// Holds a single-use approved secret in memory inside the shell process and serves one request over a mode-0600
/// Unix domain socket. Zeroizes and drops everything on cancel, finish, or `Drop`.
#[cfg(unix)]
pub struct SecretBroker {
    socket: PathBuf,
    temp_dir: Option<PathBuf>,
    approved: Arc<Mutex<Option<ApprovedSecret>>>,
    cancel: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
}

#[cfg(unix)]
impl SecretBroker {
    pub fn start(state_dir: &Path) -> Result<Self, String> {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        let candidate = state_dir.join("secret.sock");
        let (socket, temp_dir) = if candidate.as_os_str().len() < 96 {
            let _ = std::fs::remove_file(&candidate);
            (candidate, None)
        } else {
            let dir = std::env::temp_dir().join(format!("ringo-sec-{}", crate::task::request_id()));
            std::fs::create_dir_all(&dir).map_err(|e| format!("could not create secret socket dir: {e}"))?;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
            (dir.join("s"), Some(dir))
        };
        let listener = UnixListener::bind(&socket).map_err(|e| format!("could not bind secret socket: {e}"))?;
        let _ = std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600));
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("could not configure secret socket: {e}"))?;

        let approved: Arc<Mutex<Option<ApprovedSecret>>> = Arc::new(Mutex::new(None));
        let cancel = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));

        let slot = approved.clone();
        let stop = cancel.clone();
        let quit = done.clone();
        thread::spawn(move || {
            while !quit.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        handle_broker_client(stream, &slot, &stop);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(15));
                    }
                    Err(_) => break,
                }
            }
            if let Ok(mut guard) = slot.lock() {
                *guard = None;
            }
        });

        Ok(Self {
            socket,
            temp_dir,
            approved,
            cancel,
            done,
        })
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Stage one approved secret execution in memory. Overwrites and zeroizes any previous value.
    pub fn approve(&self, secret: ApprovedSecret) {
        self.cancel.store(false, Ordering::SeqCst);
        let mut guard = self.approved.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(secret);
    }

    /// Drop any staged secret and stop any running secret command immediately.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        let mut guard = self.approved.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }
}

#[cfg(unix)]
impl Drop for SecretBroker {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
        self.cancel();
        let _ = std::fs::remove_file(&self.socket);
        if let Some(dir) = &self.temp_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

#[cfg(unix)]
fn handle_broker_client(
    mut stream: std::os::unix::net::UnixStream,
    slot: &Arc<Mutex<Option<ApprovedSecret>>>,
    cancel: &Arc<AtomicBool>,
) {
    let fail = |s: &mut std::os::unix::net::UnixStream, msg: &str| {
        let reply = SecretResult {
            ok: false,
            code: None,
            timed_out: false,
            output: String::new(),
            took_ms: 0,
            error: Some(msg.to_string()),
        };
        if let Ok(line) = serde_json::to_string(&reply) {
            let _ = writeln!(s, "{line}");
            let _ = s.flush();
        }
    };
    let mut line = String::new();
    if BufReader::new(&stream).read_line(&mut line).is_err() {
        return;
    }
    let Ok(req) = serde_json::from_str::<BrokerRequest>(&line) else {
        fail(&mut stream, "invalid secret request");
        return;
    };
    let approved = {
        let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(a) if a.steps_hash == req.steps_hash && a.name == req.name && a.command == req.command => guard.take(),
            Some(_) => {
                fail(
                    &mut stream,
                    "refused: the command or secret name changed since the owner approved it",
                );
                return;
            }
            None => {
                fail(&mut stream, "refused: no approved secret is waiting for this command");
                return;
            }
        }
    };
    let Some(approved) = approved else { return };
    let secret = match approved.input {
        SecretInput::Raw(value) => Ok(value),
        SecretInput::Ref(reference) => resolve_ref(&reference, cancel, Duration::from_secs(120)),
    };
    if cancel.load(Ordering::SeqCst) {
        fail(&mut stream, "cancelled");
        return;
    }
    let result = match secret {
        Ok(value) => run_secret_command(
            &approved.name,
            &approved.command,
            &value,
            &approved.cwd,
            &approved.wrap,
            approved.limit,
            cancel,
        ),
        Err(why) => Err(why),
    };
    match result {
        Ok(res) => {
            if let Ok(json) = serde_json::to_string(&res) {
                let _ = writeln!(stream, "{json}");
                let _ = stream.flush();
            }
        }
        Err(why) => fail(&mut stream, &why),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redactor_hides_raw_base64_url_and_split_across_chunks() {
        let raw = "p@ss'word\n$100 café!";
        let secret = SecretValue::new(raw).unwrap();
        let b64 = STANDARD.encode(raw.as_bytes());
        let b64_nl = STANDARD.encode(format!("{raw}\n").as_bytes());
        let b64_url = URL_SAFE_NO_PAD.encode(raw.as_bytes());
        let url_up = percent_encode(raw.as_bytes(), true, false);
        let url_lo = percent_encode(raw.as_bytes(), false, false);
        let text = format!("before {raw} mid {b64} nl {b64_nl} urlb64 {b64_url} pct {url_up} low {url_lo} after");
        // Feed 1 byte at a time to verify every possible chunk split boundary.
        let mut r = Redactor::new(&secret);
        let mut out = Vec::new();
        for b in text.as_bytes() {
            out.extend(r.push(std::slice::from_ref(b)));
        }
        out.extend(r.finish());
        let result = String::from_utf8(out).unwrap();
        for leaked in [raw, &b64, &b64_nl, &b64_url, &url_up, &url_lo] {
            assert!(!result.contains(leaked), "leaked {leaked:?} in {result:?}");
        }
        assert!(result.starts_with("before [redacted] mid [redacted]"));
        assert!(result.ends_with("after"));
    }

    #[test]
    fn short_values_and_provider_logins_are_refused() {
        assert!(SecretValue::new("12345").is_err());
        assert!(SecretValue::new("123456").is_ok());
        assert!(SecretValue::new("ééééé").is_err());
        assert!(SecretValue::new("éééééé").is_ok());
        assert!(is_provider_login("claude auth login"));
        assert!(is_provider_login("/usr/local/bin/codex login --with-api-key"));
        assert!(is_provider_login("FOO=bar env agy auth"));
        assert!(is_provider_login("echo ok && claude setup-token"));
        assert!(is_provider_login("sudo codex login"));
        assert!(is_provider_login("sh -c 'claude auth login'"));
        assert!(is_provider_login("npx codex login"));
        assert!(!is_provider_login(
            "curl -H 'Authorization: Bearer $TOK' https://example.com"
        ));
        assert!(!is_provider_login("echo claude auth"));
    }

    #[test]
    fn delivery_chooses_stdin_for_sudo_s_and_env_otherwise() {
        assert_eq!(delivery_for("sudo -S ls", "PW"), Delivery::Stdin);
        assert_eq!(delivery_for("/usr/bin/sudo -kS -p '' id", "PW"), Delivery::Stdin);
        assert_eq!(
            delivery_for("docker login --password-stdin -u me", "TOK"),
            Delivery::Stdin
        );
        assert_eq!(
            delivery_for("echo \"$TOK\" | docker login --password-stdin -u me", "TOK"),
            Delivery::Env
        );
        assert_eq!(
            delivery_for("curl -H \"X-Key: $API_TOKEN\" https://example.com", "API_TOKEN"),
            Delivery::Env
        );
        assert_eq!(delivery_for("sudo ls", "PW"), Delivery::Env);
    }

    #[test]
    fn debug_never_prints_value_or_length() {
        let s = SecretValue::new("super-secret-value-12345").unwrap();
        let dbg = format!("{s:?}");
        assert_eq!(dbg, "[secret]");
        assert!(!dbg.contains("super"));
        assert!(!dbg.contains("24"));
    }

    #[test]
    fn ref_parsing_validates_op_and_keychain() {
        assert_eq!(
            parse_ref("op://Work/API/token").unwrap().unwrap(),
            SecretRef::OnePassword("op://Work/API/token".into())
        );
        assert!(parse_ref("op://Work/API").unwrap().is_err());
        assert_eq!(
            parse_ref("keychain:my-svc/my-acct").unwrap().unwrap(),
            SecretRef::Keychain {
                service: "my-svc".into(),
                account: "my-acct".into(),
            }
        );
        assert!(parse_ref("keychain:only-service").unwrap().is_err());
        assert!(parse_ref("plain-secret-value").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn run_secret_command_passes_env_or_stdin_redacts_and_supports_cancel() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ringo-sec-test-{}", crate::task::request_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let secret = SecretValue::new("q'\"$\ncafé-secret!").unwrap();
        let cancel = AtomicBool::new(false);
        let res = run_secret_command(
            "MY_TOK",
            "printf 'raw=%s\\n' \"$MY_TOK\"; printf '%s' \"$MY_TOK\" | base64; printf '%s' \"$MY_TOK\" | head -c 8; sleep 0.05; printf '%s' \"$MY_TOK\" | tail -c +9",
            &secret,
            &dir,
            &[],
            Duration::from_secs(10),
            &cancel,
        )
        .unwrap();
        assert!(res.ok, "{res:?}");
        assert!(!res.output.contains("café-secret"));
        assert!(!res.output.contains("q'\"$"));
        assert!(res.output.contains("[redacted]"));

        // Timeout test
        let timed = run_secret_command(
            "MY_TOK",
            "sleep 5",
            &secret,
            &dir,
            &[],
            Duration::from_millis(120),
            &cancel,
        )
        .unwrap();
        assert!(timed.timed_out && !timed.ok);

        // Stand-in password manager test
        let fake_op = dir.join("op");
        std::fs::write(&fake_op, "#!/bin/sh\necho 'from-fake-op-987654'\n").unwrap();
        std::fs::set_permissions(&fake_op, std::fs::Permissions::from_mode(0o755)).unwrap();
        let resolved = resolve_ref_with(
            &SecretRef::OnePassword("op://Vault/Item/field".into()),
            &fake_op,
            Path::new("/nonexistent"),
            &cancel,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(resolved.as_str(), "from-fake-op-987654");

        // Pre-cancelled lookup refuses without running the tool or command.
        let stopped = AtomicBool::new(true);
        assert!(
            resolve_ref_with(
                &SecretRef::OnePassword("op://Vault/Item/field".into()),
                &fake_op,
                Path::new("/nonexistent"),
                &stopped,
                Duration::from_secs(5),
            )
            .is_err()
        );

        // Broker refuses mismatched command and allows exact match once.
        let broker = SecretBroker::start(&dir).unwrap();
        broker.approve(ApprovedSecret {
            steps_hash: "abc".into(),
            name: "TOK".into(),
            command: "echo ok $TOK".into(),
            input: SecretInput::Raw(SecretValue::new("broker-secret-value").unwrap()),
            cwd: dir.clone(),
            wrap: Vec::new(),
            limit: Duration::from_secs(5),
        });
        let wrong = request_via_socket(
            broker.socket(),
            &BrokerRequest {
                steps_hash: "abc".into(),
                name: "TOK".into(),
                command: "echo changed $TOK".into(),
            },
        )
        .unwrap();
        assert!(!wrong.ok);
        let right = request_via_socket(
            broker.socket(),
            &BrokerRequest {
                steps_hash: "abc".into(),
                name: "TOK".into(),
                command: "echo ok $TOK".into(),
            },
        )
        .unwrap();
        assert!(right.ok && !right.output.contains("broker-secret-value"), "{right:?}");
        let second = request_via_socket(
            broker.socket(),
            &BrokerRequest {
                steps_hash: "abc".into(),
                name: "TOK".into(),
                command: "echo ok $TOK".into(),
            },
        )
        .unwrap();
        assert!(!second.ok);
        drop(broker);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
