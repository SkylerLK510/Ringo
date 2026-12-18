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
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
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

/// Every row of a usage file, each line read on its own: the bytes are split on `\n` and a line that is not UTF-8
/// is read lossily, so one bad byte costs that line alone and never the whole record (`read_to_string` failed the
/// whole file). The rows that are JSON objects, and how many non-blank lines were not. One reader for the totals,
/// the limits, a job's row and the unreadable-row count. Cached by `(path, len, mtime)` so `/usage` and `/dev log`
/// do not re-read and re-parse the entire file multiple times in a row.
pub(crate) fn read_usage_rows(path: &Path) -> Arc<(Vec<serde_json::Value>, usize)> {
    type UsageCacheKey = (PathBuf, u64, Option<SystemTime>);
    type UsageCacheEntry = (UsageCacheKey, Arc<(Vec<serde_json::Value>, usize)>);
    static CACHE: OnceLock<Mutex<Vec<UsageCacheEntry>>> = OnceLock::new();

    let key = fs::metadata(path)
        .ok()
        .map(|m| (path.to_path_buf(), m.len(), m.modified().ok()));
    if let Some(ref k) = key {
        let cache = CACHE.get_or_init(|| Mutex::new(Vec::new()));
        if let Ok(guard) = cache.lock()
            && let Some((_, cached)) = guard.iter().rev().find(|(ck, _)| ck == k)
        {
            return Arc::clone(cached);
        }
    }
    let bytes = fs::read(path).unwrap_or_default();
    let (mut rows, mut bad) = (Vec::new(), 0);
    for line in bytes.split(|b| *b == b'\n') {
        let text = String::from_utf8_lossy(line);
        if text.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(v) if v.is_object() => rows.push(v),
            _ => bad += 1,
        }
    }
    let parsed = Arc::new((rows, bad));
    if let Some(k) = key {
        let cache = CACHE.get_or_init(|| Mutex::new(Vec::new()));
        if let Ok(mut guard) = cache.lock() {
            guard.retain(|((p, ..), _)| p != path);
            if guard.len() >= 8 {
                guard.remove(0);
            }
            guard.push((k, Arc::clone(&parsed)));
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
                let t: &mut Tokens = window
                    .entry(r["agent"].as_str().unwrap_or("?").to_string())
                    .or_default();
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
}
