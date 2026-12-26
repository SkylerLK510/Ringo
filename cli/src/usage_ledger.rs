//! Usage ledger storage and query abstractions (SRP + ISP + DIP + LSP).
//!
//! Previously, `usage.jsonl` I/O, locking, `(path, len, mtime)` caching, and aggregation queries
//! (`used_windows`, `limits_hit_since`, `job_usage`, `ttft_summary`, `unreadable_usage_rows`) were
//! embedded directly inside `Session` in `lib.rs`.
//!
//! This module separates:
//! - [`UsageWriter`]: narrow write-only interface (ISP)
//! - [`UsageReader`]: narrow read-only interface (ISP)
//! - [`UsageLedger`]: combined trait for dependency injection into `Session` (DIP)
//! - [`JsonlUsageLedger`]: production lock-protected JSONL file backend
//! - [`InMemoryUsageLedger`]: deterministic in-memory implementation for tests (LSP)

use crate::limits;
use crate::parse::Tokens;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// What a finished job's usage record says, found by its durable private folder. No record is unknown, never zero: a
/// turn whose adapter reported no counts, or one from a shell that did not reach `usage.jsonl`, stays unaccounted.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct JobUsage {
    pub recorded: bool,
    pub unknown: bool,
    pub uncounted_calls: u64,
    pub tokens: Tokens,
}

/// Write-only interface for appending usage records (ISP).
pub trait UsageWriter: Send + Sync {
    /// Appends one JSON object record to the ledger. Returns whether the write succeeded.
    fn append(&self, record: &serde_json::Value) -> bool;
}

/// Read-only interface for reading parsed usage records (ISP).
pub trait UsageReader: Send + Sync {
    /// Returns `(valid_object_rows, unreadable_non_blank_line_count)`.
    fn read_rows(&self) -> Arc<(Vec<serde_json::Value>, usize)>;
}

/// Combined read/write usage ledger abstraction injected into `Session` (DIP).
pub trait UsageLedger: UsageWriter + UsageReader {}

impl<T: UsageWriter + UsageReader + ?Sized> UsageLedger for T {}

/// Add one row to a JSON-lines file as a single locked write. Several shells (and a shell and its detached
/// pipelines) share one `usage.jsonl`; `writeln!` on an unbuffered file is two writes (the text, then the newline) and
/// a long row can be split by the OS, so two writers could interleave and leave one unreadable line that every
/// reader then skips. The row is formatted whole (newline included), written with one `write_all` under an exclusive
/// advisory lock (`File::lock`: flock on Unix, LockFileEx on Windows) and unlocked. A failed write is dropped: a
/// usage row is a record, never a reason to fail a job. Whether it was written.
pub(crate) fn append_row(path: &Path, record: &serde_json::Value) -> bool {
    let line = format!("{record}\n");
    // Read and append together: on Windows LockFileEx needs read or write access, which an append-only handle may
    // not give `File::lock`. If the lock still cannot be had, the row is written unlocked rather than dropped: a
    // row that might interleave with another is better kept than lost (readers count and skip an unreadable one).
    let Ok(mut f) = fs::OpenOptions::new().create(true).read(true).append(true).open(path) else {
        return false;
    };
    let locked = f.lock().is_ok();
    let written = f.write_all(line.as_bytes()).is_ok();
    if locked {
        let _ = f.unlock();
    }
    written
}

#[derive(Clone, PartialEq, Eq)]
struct UsageCacheEntry {
    path: PathBuf,
    len: u64,
    mtime: Option<SystemTime>,
    file_id: Option<(u64, u64)>,
    /// Byte offset immediately after the last `\n` that was completely parsed into `committed_rows`/`committed_bad`.
    parsed_end: u64,
    /// SHA-256 of the file's first `parsed_end` bytes, so any change to what was already parsed (a hand edit of the
    /// same length included) sends the next read back through a full parse.
    prefix_hash: [u8; 32],
    committed_rows: usize,
    committed_bad: usize,
    parsed: Arc<(Vec<serde_json::Value>, usize)>,
}

#[cfg(unix)]
fn file_identity(meta: &fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn file_identity(_meta: &fs::Metadata) -> Option<(u64, u64)> {
    None
}

fn parse_usage_lines(bytes: &[u8], rows: &mut Vec<serde_json::Value>, bad: &mut usize) {
    for line in bytes.split(|b| *b == b'\n') {
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() {
            continue;
        }
        let parsed = match std::str::from_utf8(trimmed) {
            Ok(text) => {
                if !trimmed.is_ascii() && text.trim().is_empty() {
                    continue;
                }
                serde_json::from_str::<serde_json::Value>(text)
            }
            Err(_) => {
                let text = String::from_utf8_lossy(trimmed);
                if text.trim().is_empty() {
                    continue;
                }
                serde_json::from_str::<serde_json::Value>(&text)
            }
        };
        match parsed {
            Ok(v) if v.is_object() => rows.push(v),
            _ => *bad += 1,
        }
    }
}

/// Every row of a usage file, each line read on its own: the bytes are split on `\n` and a line that is not UTF-8
/// is read lossily, so one bad byte costs that line alone and never the whole record (`read_to_string` failed the
/// whole file). The rows that are JSON objects, and how many non-blank lines were not. One reader for the totals,
/// the limits, a job's row and the unreadable-row count.
///
/// Cached by `(path, len, mtime)`. When the file has changed, it is read again, but the rows already parsed are kept
/// when the bytes they came from are unchanged (same file, and the same SHA-256 of everything up to the last newline
/// parsed): only what was appended after them is parsed. Hashing is far cheaper than parsing JSON, and checking every
/// byte rather than a sample means an edit anywhere in the parsed part, even one that keeps the file's length, is
/// always seen and the whole file parsed again.
pub(crate) fn read_usage_rows(path: &Path) -> Arc<(Vec<serde_json::Value>, usize)> {
    use sha2::{Digest, Sha256};
    static CACHE: OnceLock<Mutex<Vec<UsageCacheEntry>>> = OnceLock::new();

    let meta = fs::metadata(path).ok();
    let (len, mtime, file_id) = match &meta {
        Some(m) => (Some(m.len()), m.modified().ok(), file_identity(m)),
        None => (None, None, None),
    };

    let prev: Option<UsageCacheEntry> = len.and_then(|_| {
        let cache = CACHE.get_or_init(|| Mutex::new(Vec::new()));
        let guard = cache.lock().ok()?;
        guard.iter().rev().find(|e| e.path == path).cloned()
    });
    if let (Some(entry), Some(new_len)) = (&prev, len)
        && entry.len == new_len
        && entry.mtime == mtime
        && entry.file_id == file_id
    {
        return Arc::clone(&entry.parsed);
    }

    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return Arc::new((Vec::new(), 0)),
    };
    // Stamp the cache with the metadata from before the read: a rewrite that lands during the read then leaves a
    // newer mtime than the cached one and forces a re-read, instead of a cache hit on stale rows.
    let meta = file.metadata().ok().or(meta);
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return Arc::new((Vec::new(), 0));
    }
    let (mtime, file_id) = match &meta {
        Some(m) => (m.modified().ok(), file_identity(m)),
        None => (None, None),
    };
    let complete_end = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    // Rows already parsed are reused only when every byte they came from is unchanged.
    let mut hasher = Sha256::new();
    let reuse = prev.filter(|p| {
        let end = p.parsed_end as usize;
        p.file_id == file_id && end > 0 && end <= complete_end && {
            hasher.update(&bytes[..end]);
            <[u8; 32]>::from(hasher.clone().finalize()) == p.prefix_hash
        }
    });
    let (mut rows, mut bad, start) = match &reuse {
        Some(p) => (
            p.parsed.0[..p.committed_rows].to_vec(),
            p.committed_bad,
            p.parsed_end as usize,
        ),
        None => {
            hasher = Sha256::new();
            (Vec::new(), 0, 0)
        }
    };
    parse_usage_lines(&bytes[start..complete_end], &mut rows, &mut bad);
    hasher.update(&bytes[start..complete_end]);
    let prefix_hash: [u8; 32] = hasher.finalize().into();
    let (committed_rows, committed_bad) = (rows.len(), bad);
    // A last line still being written counts as unreadable until its newline comes, and is parsed again then.
    if complete_end < bytes.len() {
        parse_usage_lines(&bytes[complete_end..], &mut rows, &mut bad);
    }
    let parsed = Arc::new((rows, bad));
    if meta.is_some() {
        let cache = CACHE.get_or_init(|| Mutex::new(Vec::new()));
        if let Ok(mut guard) = cache.lock() {
            guard.retain(|e| e.path != path);
            if guard.len() >= 8 {
                guard.remove(0);
            }
            guard.push(UsageCacheEntry {
                path: path.to_path_buf(),
                len: bytes.len() as u64,
                mtime,
                file_id,
                parsed_end: complete_end as u64,
                prefix_hash,
                committed_rows,
                committed_bad,
                parsed: Arc::clone(&parsed),
            });
        }
    }
    parsed
}

/// File-backed `usage.jsonl` ledger with advisory locking and `(path, len, mtime)` read caching.
#[derive(Debug, Clone)]
pub struct JsonlUsageLedger {
    path: PathBuf,
}

impl JsonlUsageLedger {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl UsageWriter for JsonlUsageLedger {
    fn append(&self, record: &serde_json::Value) -> bool {
        append_row(&self.path, record)
    }
}

impl UsageReader for JsonlUsageLedger {
    fn read_rows(&self) -> Arc<(Vec<serde_json::Value>, usize)> {
        read_usage_rows(&self.path)
    }
}

/// In-memory usage ledger for deterministic unit tests and LSP verification.
#[derive(Debug, Default)]
pub struct InMemoryUsageLedger {
    state: Mutex<(Vec<serde_json::Value>, usize)>,
}

impl InMemoryUsageLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_unreadable_lines(&self, count: usize) {
        if let Ok(mut guard) = self.state.lock() {
            guard.1 += count;
        }
    }
}

impl UsageWriter for InMemoryUsageLedger {
    fn append(&self, record: &serde_json::Value) -> bool {
        if !record.is_object() {
            if let Ok(mut guard) = self.state.lock() {
                guard.1 += 1;
            }
            return true;
        }
        if let Ok(mut guard) = self.state.lock() {
            guard.0.push(record.clone());
            true
        } else {
            false
        }
    }
}

impl UsageReader for InMemoryUsageLedger {
    fn read_rows(&self) -> Arc<(Vec<serde_json::Value>, usize)> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Arc::new(guard.clone())
    }
}

/// How many non-blank lines in the ledger are not readable JSON objects.
pub fn unreadable_rows(reader: &dyn UsageReader) -> usize {
    reader.read_rows().1
}

/// Token counts grouped by agent across several lookback windows (`secs`) in a single read.
pub fn used_windows(reader: &dyn UsageReader, secs: &[u64]) -> (Vec<BTreeMap<String, Tokens>>, Option<u64>) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut by: Vec<BTreeMap<String, Tokens>> = secs.iter().map(|_| BTreeMap::new()).collect();
    let mut first = None;
    let usage = reader.read_rows();
    for r in &usage.0 {
        let at = r["at"].as_u64().unwrap_or(0);
        first = first.or(Some(at));
        let age = now.saturating_sub(at);
        let n = |k: &str| r[k].as_u64().unwrap_or(0);
        for (window, &limit) in by.iter_mut().zip(secs) {
            if age <= limit {
                let t: &mut Tokens = window.entry(row_name(r)).or_default();
                t.add(Tokens {
                    input: n("input"),
                    cache_read: n("cache_read"),
                    cache_write: n("cache_write"),
                    output: n("output"),
                });
            }
        }
    }
    (by, first)
}

/// The name a row counts under: what an API key was billed stays apart from the plan's.
fn row_name(row: &serde_json::Value) -> String {
    let agent = row["agent"].as_str().unwrap_or("?");
    match row["billing"].as_str() {
        Some("api") => format!("{agent} API"),
        _ => agent.to_string(),
    }
}

/// The names, as `used_windows` has them, with a turn in the last `secs` seconds whose counts are unknown.
pub fn unknown_since(reader: &dyn UsageReader, secs: u64) -> BTreeSet<String> {
    let now = limits::unix_now();
    let rows = reader.read_rows();
    rows.0
        .iter()
        .filter(|r| r["unknown"] == true && now.saturating_sub(r["at"].as_u64().unwrap_or(0)) <= secs)
        .map(row_name)
        .collect()
}

/// Latest rate-limit events hit by each agent in the last `secs` seconds.
pub fn limits_hit_since(reader: &dyn UsageReader, secs: u64) -> Vec<(String, String, u64, Option<u64>)> {
    let now = limits::unix_now();
    let mut last: BTreeMap<String, (String, u64, Option<u64>)> = BTreeMap::new();
    let usage = reader.read_rows();
    for r in &usage.0 {
        let (Some(kind), at) = (
            r.pointer("/limit/kind").and_then(|k| k.as_str()),
            r["at"].as_u64().unwrap_or(0),
        ) else {
            continue;
        };
        if now.saturating_sub(at) <= secs
            && last
                .get(r["agent"].as_str().unwrap_or("?"))
                .is_none_or(|(_, before, _)| *before <= at)
        {
            last.insert(
                r["agent"].as_str().unwrap_or("?").to_string(),
                (
                    kind.to_string(),
                    at,
                    r.pointer("/limit/resets_at").and_then(|v| v.as_u64()),
                ),
            );
        }
    }
    last.into_iter()
        .map(|(agent, (kind, at, resets))| (agent, kind, at, resets))
        .collect()
}

/// Looks up a finished job's usage record by its durable folder path.
pub fn job_usage(reader: &dyn UsageReader, dir: &Path) -> JobUsage {
    let wanted = dir.to_string_lossy();
    let mut found = None;
    let usage = reader.read_rows();
    for r in &usage.0 {
        if r["job"].as_str() != Some(wanted.as_ref()) {
            continue;
        }
        let n = |key: &str| r[key].as_u64().unwrap_or(0);
        found = Some(JobUsage {
            recorded: true,
            unknown: r["unknown"].as_bool().unwrap_or(false)
                || ["input", "cache_read", "cache_write", "output"]
                    .iter()
                    .any(|key| r[*key].as_u64().is_none())
                || (r.get("uncounted_calls").is_some() && r["uncounted_calls"].as_u64().is_none()),
            uncounted_calls: n("uncounted_calls"),
            tokens: Tokens {
                input: n("input"),
                cache_read: n("cache_read"),
                cache_write: n("cache_write"),
                output: n("output"),
            },
        });
    }
    found.unwrap_or_default()
}

/// Per-agent Time to First Token `(p50_ms, p95_ms, sample_count)` over the last `secs` seconds.
pub fn ttft_summary(reader: &dyn UsageReader, secs: u64) -> BTreeMap<String, (u64, u64, usize)> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut by_agent: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let usage = reader.read_rows();
    for r in &usage.0 {
        let (Some(at), Some(agent), Some(ms)) = (r["at"].as_u64(), r["agent"].as_str(), r["ttft_ms"].as_u64()) else {
            continue;
        };
        if now.saturating_sub(at) <= secs {
            by_agent.entry(agent.to_string()).or_default().push(ms);
        }
    }
    by_agent
        .into_iter()
        .map(|(agent, mut samples)| {
            samples.sort_unstable();
            let n = samples.len();
            let p50 = samples[(n - 1) / 2];
            let p95 = samples[((n * 95).div_ceil(100)).saturating_sub(1).min(n - 1)];
            (agent, (p50, p95, n))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_usage_ledger_lsp_contract(ledger: &dyn UsageLedger) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let row = serde_json::json!({
            "at": now,
            "agent": "claude",
            "job": "/tmp/job-1",
            "input": 100,
            "cache_read": 50,
            "cache_write": 25,
            "output": 40,
            "ttft_ms": 250,
            "limit": { "kind": "5h", "resets_at": now + 3600 }
        });
        assert!(ledger.append(&row));

        let (windows, first) = used_windows(ledger, &[3600]);
        assert_eq!(first, Some(now));
        let claude = windows[0].get("claude").expect("claude tokens");
        assert_eq!(claude.input, 100);
        assert_eq!(claude.cache_read, 50);
        assert_eq!(claude.cache_write, 25);
        assert_eq!(claude.output, 40);

        let ju = job_usage(ledger, Path::new("/tmp/job-1"));
        assert!(ju.recorded);
        assert!(!ju.unknown);
        assert_eq!(ju.tokens.output, 40);

        let ttft = ttft_summary(ledger, 3600);
        assert_eq!(ttft.get("claude"), Some(&(250, 250, 1)));

        let lims = limits_hit_since(ledger, 3600);
        assert_eq!(lims.len(), 1);
        assert_eq!(lims[0].0, "claude");
        assert_eq!(lims[0].1, "5h");
        assert_eq!(unreadable_rows(ledger), 0);
    }

    #[test]
    fn lsp_in_memory_and_jsonl_ledgers_behave_identically() {
        let mem = InMemoryUsageLedger::new();
        assert_usage_ledger_lsp_contract(&mem);

        let dir = std::env::temp_dir().join(format!("ringo-usage-lsp-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("usage.jsonl");
        let _ = fs::remove_file(&path);
        let disk = JsonlUsageLedger::new(path);
        assert_usage_ledger_lsp_contract(&disk);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_same_length_edit_in_already_read_rows_is_seen() {
        let dir = std::env::temp_dir().join(format!("ringo-usage-same-len-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("usage.jsonl");
        // Long enough that the edited row is neither in the first nor in the last 64 bytes.
        let row = |agent: &str, input: u64| {
            format!(
                "{{\"agent\":\"{agent}\",\"input\":{input},\"pad\":\"{}\"}}\n",
                "x".repeat(80)
            )
        };
        let text = [row("claude", 10), row("codex", 20), row("agy", 30)].concat();
        fs::write(&path, &text).unwrap();
        assert_eq!(read_usage_rows(&path).0[1]["input"], 20);

        // A hand edit of the middle row that keeps the file's length (20 -> 99), with a new modification time.
        let edited = text.replacen("\"input\":20", "\"input\":99", 1);
        assert_eq!(edited.len(), text.len());
        fs::write(&path, &edited).unwrap();
        let later = SystemTime::now() + std::time::Duration::from_secs(5);
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(later)
            .unwrap();
        let rows = read_usage_rows(&path);
        assert_eq!(rows.0.len(), 3);
        assert_eq!(
            rows.0[1]["input"], 99,
            "the edited row is read again, not served from the cache"
        );

        // An append after the edit still parses only the new row and keeps the edited one.
        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(row("local", 40).as_bytes()).unwrap();
        drop(f);
        let rows = read_usage_rows(&path);
        assert_eq!(rows.0.len(), 4);
        assert_eq!(rows.0[1]["input"], 99);
        assert_eq!(rows.0[3]["input"], 40);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn incremental_tail_read_handles_appends_partial_lines_and_rewrites() {
        let dir = std::env::temp_dir().join(format!("ringo-usage-tail-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("usage.jsonl");

        // 1. Initial write with one complete line + one partial trailing line (no newline yet).
        fs::write(
            &path,
            "{\"agent\":\"claude\",\"input\":10}\n{\"agent\":\"codex\",\"input\":",
        )
        .unwrap();
        let r1 = read_usage_rows(&path);
        assert_eq!(r1.0.len(), 1);
        assert_eq!(r1.1, 1, "partial trailing line counts as unreadable until completed");

        // 2. Append completes the second line and adds a third.
        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(f, "20}}").unwrap();
        writeln!(f, "{{\"agent\":\"agy\",\"input\":30}}").unwrap();
        drop(f);

        let r2 = read_usage_rows(&path);
        assert_eq!(r2.0.len(), 3);
        assert_eq!(r2.1, 0, "completed partial line is re-parsed cleanly");
        assert_eq!(r2.0[1]["input"], 20);
        assert_eq!(r2.0[2]["input"], 30);

        // 3. In-place rewrite with larger size invalidates fingerprint and falls back to full read.
        fs::write(
            &path,
            "{\"agent\":\"local\",\"input\":999999999999999999}\n{\"agent\":\"local\",\"input\":888888888888888888}\n{\"agent\":\"local\",\"input\":777777777777777777}\n",
        )
        .unwrap();
        let r3 = read_usage_rows(&path);
        assert_eq!(r3.0.len(), 3);
        assert_eq!(r3.0[0]["agent"], "local");

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_file_does_not_poison_usage_cache() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("ringo-usage-unreadable-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("usage.jsonl");
        fs::write(&path, "{\"agent\":\"claude\",\"input\":42}\n").unwrap();

        // Revoke read permission so metadata() still succeeds while open()/read() fails.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::File::open(&path).is_ok() {
            // Root ignores the mode, so this run cannot make the read fail; the check below would prove nothing.
            eprintln!("skipped: the file stays readable to this user (running as root?)");
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        let r1 = read_usage_rows(&path);
        assert!(r1.0.is_empty());
        assert_eq!(r1.1, 0);

        // Restore read permission without changing file contents, length, or mtime.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let r2 = read_usage_rows(&path);
        assert_eq!(r2.0.len(), 1, "read error must not poison the process-wide cache");
        assert_eq!(r2.0[0]["input"], 42);
        let _ = fs::remove_dir_all(&dir);
    }
}
