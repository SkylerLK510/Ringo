//! Fast, scalable session index, attention inbox, full-text search, and on-demand
//! context/trace/diff inspector for Ringo's GUI sidebar and command palette.
//!
//! Design invariants:
//! - **Zero busy polling & incremental caching**: `SessionIndexCache` tracks `(mtime, size)`
//!   of each `<session>/resume.json` and only re-parses modified sessions.
//! - **Honest accounting**: sessions with unknown token usage flag `has_unknown_usage = true`.
//! - **Atomic metadata persistence**: pin, archive, snooze, tags, and custom labels are stored
//!   in `<state_root>/session-meta.json` under `state_file::lock` + atomic replace.

use crate::limits;
use crate::state_file;
use crate::trace::{AuditSummary, TraceChain};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Sidecar file storing GUI session organization metadata (pin/archive/snooze/tags/label).
pub const SESSION_META_FILE: &str = "session-meta.json";

/// Where every session keeps its folder, as `Session::new` names it.
pub fn sessions_dir(root: &Path) -> PathBuf {
    crate::resolved(&root.join("shell"))
}

/// Triage bucket for the GUI Attention Inbox.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum AttentionBucket {
    Working,
    NeedsApproval,
    NeedsInput,
    Error,
    Done,
    Idle,
}

/// User-managed metadata for one session (persisted in `session-meta.json`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct SessionMeta {
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub archived: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snoozed_until_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_label: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct MetaStore {
    #[serde(default)]
    sessions: BTreeMap<String, SessionMeta>,
}

/// Summary of one kept worktree/copy inside a session.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CopySummary {
    pub old_id: u64,
    pub worktree: String,
    pub agent: String,
    pub title: String,
    pub status: String,
    pub applied: bool,
    pub unchanged: bool,
    pub touched_count: usize,
    pub review_note_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<String>,
}

/// Indexed summary of one Ringo session for fast sidebar rendering and inbox triage.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SessionRecord {
    pub id: String,
    pub dir: String,
    pub folder: String,
    pub name: String,
    pub about: String,
    pub saved_unix: u64,
    pub conversation_entries: usize,
    pub copy_count: usize,
    pub active_copy_count: usize,
    pub pr_count: usize,
    pub review_note_count: usize,
    pub agents: Vec<String>,
    pub branches: Vec<String>,
    pub known_tokens: u64,
    pub has_unknown_usage: bool,
    pub attention: AttentionBucket,
    pub snoozed: bool,
    pub meta: SessionMeta,
}

/// Query options for filtering and searching the session index.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SessionQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention: Option<AttentionBucket>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(default)]
    pub include_archived: bool,
    #[serde(default)]
    pub include_snoozed: bool,
    #[serde(default)]
    pub pinned_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// Complete session index snapshot with attention-bucket counts.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SessionIndexSnapshot {
    pub generated_at: u64,
    pub total_sessions: usize,
    pub archived_count: usize,
    pub pinned_count: usize,
    pub bucket_counts: BTreeMap<String, usize>,
    pub sessions: Vec<SessionRecord>,
}

/// Diff statistics parsed from a copy's `change.patch` without loading full file bodies.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct PatchStats {
    pub files_changed: usize,
    pub additions: usize,
    pub deletions: usize,
    pub bytes: u64,
}

/// On-demand deep inspection payload for a single session (trace audit + copies + patch stats).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SessionDetail {
    pub record: SessionRecord,
    pub copies: Vec<CopySummary>,
    pub trace_audit: AuditSummary,
    pub trace_event_count: usize,
    pub patch_stats: BTreeMap<u64, PatchStats>,
    pub recent_conversation: Vec<Value>,
}

#[derive(Clone)]
struct CachedSession {
    mtime_secs: u64,
    size_bytes: u64,
    record: SessionRecord,
    searchable_text: String,
}

/// Incremental in-memory cache for `<state_root>/shell/*/resume.json` so GPUI sidebar refreshes
/// avoid re-parsing unchanged session files.
#[derive(Default)]
pub struct SessionIndexCache {
    entries: BTreeMap<String, CachedSession>,
}

impl SessionIndexCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Scans `root`, re-parsing only sessions whose `resume.json` `(mtime, size)` changed,
    /// then applies `query` filters and sorting (pinned first, then newest `saved_unix`).
    pub fn query(&mut self, root: &Path, query: &SessionQuery) -> SessionIndexSnapshot {
        let now = limits::unix_now();
        let meta_store = load_meta_store(root).unwrap_or_default();
        let mut live_ids = BTreeSet::new();

        if let Ok(entries) = std::fs::read_dir(sessions_dir(root)) {
            for entry in entries.flatten() {
                let dir = entry.path();
                if !dir.is_dir() {
                    continue;
                }
                let resume = dir.join(crate::KEPT);
                let Ok(md) = std::fs::metadata(&resume) else {
                    continue;
                };
                if !md.is_file() {
                    continue;
                }
                let Some(id) = dir.file_name().and_then(|n| n.to_str()).map(str::to_string) else {
                    continue;
                };
                live_ids.insert(id.clone());

                let mtime_secs = md
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs());
                let size_bytes = md.len();

                let needs_parse = self
                    .entries
                    .get(&id)
                    .is_none_or(|c| c.mtime_secs != mtime_secs || c.size_bytes != size_bytes);

                if needs_parse
                    && let Ok(bytes) = std::fs::read(&resume)
                    && let Ok(val) = serde_json::from_slice::<Value>(&bytes)
                {
                    let (record, searchable_text) = parse_session_record(&id, &dir, &val, mtime_secs, now);
                    self.entries.insert(
                        id.clone(),
                        CachedSession {
                            mtime_secs,
                            size_bytes,
                            record,
                            searchable_text,
                        },
                    );
                }
            }
        }

        // Prune deleted sessions
        self.entries.retain(|id, _| live_ids.contains(id));

        let mut total_sessions = 0usize;
        let mut archived_count = 0usize;
        let mut pinned_count = 0usize;
        let mut bucket_counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut matched: Vec<SessionRecord> = Vec::new();

        let search_terms: Vec<String> = query
            .search
            .as_deref()
            .map(|s| {
                s.split_whitespace()
                    .map(|w| w.to_ascii_lowercase())
                    .filter(|w| !w.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        for (id, cached) in &self.entries {
            let mut rec = cached.record.clone();
            rec.meta = meta_store.sessions.get(id).cloned().unwrap_or_default();
            rec.snoozed = rec.meta.snoozed_until_unix.is_some_and(|until| until > now);

            total_sessions += 1;
            if rec.meta.archived {
                archived_count += 1;
            }
            if rec.meta.pinned {
                pinned_count += 1;
            }
            if !rec.meta.archived && !rec.snoozed {
                let bucket_key = attention_name(rec.attention).to_string();
                *bucket_counts.entry(bucket_key).or_insert(0) += 1;
            }

            if !query.include_archived && rec.meta.archived {
                continue;
            }
            if !query.include_snoozed && rec.snoozed {
                continue;
            }
            if query.pinned_only && !rec.meta.pinned {
                continue;
            }
            if let Some(bucket) = query.attention
                && rec.attention != bucket
            {
                continue;
            }
            if let Some(proj) = &query.project
                && !rec.folder.to_ascii_lowercase().contains(&proj.to_ascii_lowercase())
            {
                continue;
            }
            if let Some(tag) = &query.tag
                && !rec.meta.tags.iter().any(|t| t.eq_ignore_ascii_case(tag))
            {
                continue;
            }
            if !search_terms.is_empty() {
                let label_lc = rec.meta.custom_label.as_deref().unwrap_or("").to_ascii_lowercase();
                let tags_lc = rec.meta.tags.join(" ").to_ascii_lowercase();
                let ok = search_terms.iter().all(|term| {
                    cached.searchable_text.contains(term) || label_lc.contains(term) || tags_lc.contains(term)
                });
                if !ok {
                    continue;
                }
            }
            matched.push(rec);
        }

        matched.sort_by(|a, b| {
            b.meta
                .pinned
                .cmp(&a.meta.pinned)
                .then_with(|| b.saved_unix.cmp(&a.saved_unix))
                .then_with(|| a.id.cmp(&b.id))
        });

        if let Some(limit) = query.limit {
            matched.truncate(limit);
        }

        SessionIndexSnapshot {
            generated_at: now,
            total_sessions,
            archived_count,
            pinned_count,
            bucket_counts,
            sessions: matched,
        }
    }
}

/// Stateless one-shot query helper for CLI and single-call consumers.
pub fn list_sessions(root: &Path, query: &SessionQuery) -> SessionIndexSnapshot {
    let mut cache = SessionIndexCache::new();
    cache.query(root, query)
}

/// Loads full on-demand details for a single session (copies, trace audit, patch stats, recent turns).
pub fn inspect_session(root: &Path, session_id: &str) -> Result<SessionDetail, String> {
    if session_id.is_empty() || session_id.contains(['/', '\\']) || session_id == "." || session_id == ".." {
        return Err("invalid session id".into());
    }
    let dir = sessions_dir(root).join(session_id);
    let resume = dir.join(crate::KEPT);
    let bytes = std::fs::read(&resume).map_err(|e| format!("session `{session_id}` not found: {e}"))?;
    let val: Value = serde_json::from_slice(&bytes).map_err(|e| format!("invalid resume.json: {e}"))?;
    let now = limits::unix_now();
    let mtime_secs = std::fs::metadata(&resume)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());

    let (mut record, _) = parse_session_record(session_id, &dir, &val, mtime_secs, now);
    let meta_store = load_meta_store(root).unwrap_or_default();
    record.meta = meta_store.sessions.get(session_id).cloned().unwrap_or_default();
    record.snoozed = record.meta.snoozed_until_unix.is_some_and(|u| u > now);

    let copies = parse_copies(&val);
    let mut patch_stats = BTreeMap::new();
    for copy in &copies {
        let patch_path = crate::turn_patch::patch_path(&dir.join("jobs").join(copy.old_id.to_string()));
        if let Ok(stats) = compute_patch_stats(&patch_path) {
            patch_stats.insert(copy.old_id, stats);
        }
    }

    let (trace_audit, _) = TraceChain::audit(&dir);
    let trace_event_count = std::fs::read_to_string(dir.join(crate::trace::TRACE_FILE))
        .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0);

    let recent_conversation = val["conversation"]
        .as_array()
        .map(|arr| {
            let start = arr.len().saturating_sub(20);
            arr[start..].to_vec()
        })
        .unwrap_or_default();

    Ok(SessionDetail {
        record,
        copies,
        trace_audit,
        trace_event_count,
        patch_stats,
        recent_conversation,
    })
}

/// Updates pin/archive/snooze/tags/label metadata for a session atomically.
pub fn update_meta(root: &Path, session_id: &str, f: impl FnOnce(&mut SessionMeta)) -> Result<SessionMeta, String> {
    if session_id.is_empty() || session_id.contains(['/', '\\']) || session_id == "." || session_id == ".." {
        return Err("invalid session id".into());
    }
    let path = root.join(SESSION_META_FILE);
    let failed = |e: std::io::Error| format!("{}: {e}", path.display());
    std::fs::create_dir_all(root).map_err(failed)?;
    let _lock = state_file::lock(&path).map_err(failed)?;
    let mut store = load_meta_store(root)?;
    let entry = store.sessions.entry(session_id.to_string()).or_default();
    f(entry);
    let updated = entry.clone();
    let bytes = serde_json::to_vec_pretty(&store).map_err(|e| e.to_string())?;
    state_file::replace(&path, &bytes).map_err(failed)?;
    Ok(updated)
}

pub fn set_pinned(root: &Path, session_id: &str, pinned: bool) -> Result<SessionMeta, String> {
    update_meta(root, session_id, |m| m.pinned = pinned)
}

pub fn set_archived(root: &Path, session_id: &str, archived: bool) -> Result<SessionMeta, String> {
    update_meta(root, session_id, |m| m.archived = archived)
}

pub fn set_snoozed_until(root: &Path, session_id: &str, until_unix: Option<u64>) -> Result<SessionMeta, String> {
    update_meta(root, session_id, |m| m.snoozed_until_unix = until_unix)
}

pub fn set_tags(root: &Path, session_id: &str, tags: Vec<String>) -> Result<SessionMeta, String> {
    update_meta(root, session_id, |m| {
        m.tags = tags
            .into_iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty() && t.len() <= 40)
            .collect();
    })
}

pub fn set_label(root: &Path, session_id: &str, label: Option<String>) -> Result<SessionMeta, String> {
    update_meta(root, session_id, |m| {
        m.custom_label = label
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && s.len() <= 120);
    })
}

/// The kept pins, labels and tags. A file that cannot be read is an error, so a change never replaces it with an
/// empty one.
fn load_meta_store(root: &Path) -> Result<MetaStore, String> {
    let path = root.join(SESSION_META_FILE);
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(MetaStore::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn attention_name(b: AttentionBucket) -> &'static str {
    match b {
        AttentionBucket::Working => "working",
        AttentionBucket::NeedsApproval => "needs_approval",
        AttentionBucket::NeedsInput => "needs_input",
        AttentionBucket::Error => "error",
        AttentionBucket::Done => "done",
        AttentionBucket::Idle => "idle",
    }
}

fn parse_copies(val: &Value) -> Vec<CopySummary> {
    let Some(arr) = val["copies"].as_array() else {
        return Vec::new();
    };
    arr.iter()
        .map(|c| CopySummary {
            old_id: c["old_id"].as_u64().unwrap_or(0),
            worktree: c["worktree"].as_str().unwrap_or("").to_string(),
            agent: c["agent"].as_str().unwrap_or("").to_string(),
            title: c["title"].as_str().unwrap_or("").to_string(),
            status: c["status"].as_str().unwrap_or("").to_string(),
            applied: c["applied"].as_bool().unwrap_or(false),
            unchanged: c["unchanged"].as_bool().unwrap_or(false),
            touched_count: c["touched"].as_array().map_or(0, Vec::len),
            review_note_count: c["notes"].as_array().map_or(0, Vec::len),
            branch: c["branch"].as_str().map(str::to_string),
            commit_sha: c["commit_sha"].as_str().map(str::to_string),
            pr: c["pr"].as_str().map(str::to_string),
        })
        .collect()
}

fn parse_session_record(id: &str, dir: &Path, val: &Value, mtime_secs: u64, _now: u64) -> (SessionRecord, String) {
    let folder = val["folder"].as_str().unwrap_or("").to_string();
    let name = val["name"].as_str().unwrap_or("").to_string();
    let about = val["about"].as_str().unwrap_or("").to_string();
    let saved_unix = val["saved"].as_u64().unwrap_or(mtime_secs);
    let conversation = val["conversation"].as_array();
    let conversation_entries = conversation.map_or(0, Vec::len);

    let copies = parse_copies(val);
    let copy_count = copies.len();
    let active_copy_count = copies.iter().filter(|c| !c.applied && !c.unchanged).count();
    let pr_count = copies.iter().filter(|c| c.pr.is_some()).count();
    let review_note_count: usize = copies.iter().map(|c| c.review_note_count).sum();

    let mut agents_set: BTreeSet<String> = BTreeSet::new();
    let mut branches_set: BTreeSet<String> = BTreeSet::new();
    for c in &copies {
        if !c.agent.is_empty() {
            agents_set.insert(c.agent.clone());
        }
        if let Some(b) = &c.branch {
            branches_set.insert(b.clone());
        }
    }
    if let Some(threads) = val["threads"].as_object() {
        for k in threads.keys() {
            agents_set.insert(k.clone());
        }
    }

    // Aggregate known tokens from `usage` map if present
    let mut known_tokens = 0u64;
    if let Some(usage) = val["usage"].as_object() {
        for v in usage.values() {
            if let Some(n) = v.as_u64() {
                known_tokens = known_tokens.saturating_add(n);
            }
        }
    }
    let has_unknown_usage = val["unknown_usage_fork"].as_array().is_some_and(|a| !a.is_empty());

    // Classify attention bucket from copy statuses and conversation state
    let has_error = copies
        .iter()
        .any(|c| c.status.to_ascii_lowercase().contains("fail") || c.status.to_ascii_lowercase().contains("error"));
    let has_unapplied_changes = active_copy_count > 0;
    let attention = if has_error {
        AttentionBucket::Error
    } else if has_unapplied_changes {
        AttentionBucket::NeedsApproval
    } else if conversation_entries > 0 {
        AttentionBucket::Done
    } else {
        AttentionBucket::Idle
    };

    // Build compact lowercase search haystack (bounded to avoid huge memory footprints)
    let mut haystack = String::with_capacity(512);
    for piece in [id, &folder, &name, &about] {
        haystack.push_str(&piece.to_ascii_lowercase());
        haystack.push(' ');
    }
    for b in &branches_set {
        haystack.push_str(&b.to_ascii_lowercase());
        haystack.push(' ');
    }
    if let Some(arr) = conversation {
        for entry in arr.iter().take(40) {
            if haystack.len() > 8192 {
                break;
            }
            if let Some(s) = entry.as_str() {
                haystack.push_str(&s.to_ascii_lowercase());
                haystack.push(' ');
            } else if let Some(obj) = entry.as_object() {
                for key in ["prompt", "reply", "text", "summary", "title"] {
                    if let Some(s) = obj.get(key).and_then(Value::as_str) {
                        haystack.push_str(&s.to_ascii_lowercase());
                        haystack.push(' ');
                    }
                }
            }
        }
    }

    let record = SessionRecord {
        id: id.to_string(),
        dir: dir.display().to_string(),
        folder,
        name,
        about,
        saved_unix,
        conversation_entries,
        copy_count,
        active_copy_count,
        pr_count,
        review_note_count,
        agents: agents_set.into_iter().collect(),
        branches: branches_set.into_iter().collect(),
        known_tokens,
        has_unknown_usage,
        attention,
        snoozed: false,
        meta: SessionMeta::default(),
    };
    (record, haystack)
}

fn compute_patch_stats(path: &Path) -> Result<PatchStats, String> {
    let md = std::fs::metadata(path).map_err(|e| e.to_string())?;
    let raw = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let mut stats = PatchStats {
        bytes: md.len(),
        ..Default::default()
    };
    for line in raw.lines() {
        if line.starts_with("diff --git ") {
            stats.files_changed += 1;
        } else if line.starts_with('+') && !line.starts_with("+++") {
            stats.additions += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            stats.deletions += 1;
        }
    }
    Ok(stats)
}

/// Formats a compact human-readable session list for `ringo sessions`.
pub fn format_summary(snap: &SessionIndexSnapshot) -> String {
    let mut lines = vec![format!(
        "Sessions ({} shown of {} total · {} pinned · {} archived)",
        snap.sessions.len(),
        snap.total_sessions,
        snap.pinned_count,
        snap.archived_count
    )];
    for s in &snap.sessions {
        let pin = if s.meta.pinned { "* " } else { "  " };
        let title = s
            .meta
            .custom_label
            .as_deref()
            .filter(|t| !t.is_empty())
            .or_else(|| (!s.name.is_empty()).then_some(s.name.as_str()))
            .or_else(|| (!s.about.is_empty()).then_some(s.about.as_str()))
            .unwrap_or("(untitled)");
        lines.push(format!(
            "{pin}{:<16} [{:<14}] {}  ({} copies, {} PRs)  {}",
            s.id,
            attention_name(s.attention),
            title,
            s.copy_count,
            s.pr_count,
            s.folder
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn incremental_index_search_pin_archive_and_detail() {
        let root = std::env::temp_dir().join(format!("ringo-sessions-{}", crate::task::request_id()));
        let s1 = root.join("shell").join("sess-alpha");
        let s2 = root.join("shell").join("sess-beta");
        std::fs::create_dir_all(s1.join("jobs").join("1")).unwrap();
        std::fs::create_dir_all(&s2).unwrap();

        std::fs::write(
            s1.join(crate::KEPT),
            serde_json::to_vec(&json!({
                "folder": "/Users/dev/ringo",
                "name": "Analytics Backend",
                "about": "Build cache intelligence",
                "saved": 1_750_000_200u64,
                "threads": {"claude": "t1"},
                "conversation": [{"prompt": "Add analytics engine"}],
                "copies": [{
                    "old_id": 1,
                    "worktree": "/tmp/wt1",
                    "agent": "claude",
                    "title": "Add analytics",
                    "status": "done",
                    "applied": false,
                    "unchanged": false,
                    "touched": ["cli/src/analytics.rs"],
                    "notes": [],
                    "branch": "feat/analytics",
                    "pr": "#999"
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            s1.join("jobs").join("1").join("change.patch"),
            "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n+fn a() {}\n+fn b() {}\n-fn old() {}\n",
        )
        .unwrap();

        std::fs::write(
            s2.join(crate::KEPT),
            serde_json::to_vec(&json!({
                "folder": "/Users/dev/other",
                "name": "Old Cleanup",
                "about": "Refactor scripts",
                "saved": 1_750_000_100u64,
                "conversation": []
            }))
            .unwrap(),
        )
        .unwrap();

        let mut cache = SessionIndexCache::new();
        let all = cache.query(&root, &SessionQuery::default());
        assert_eq!(all.sessions.len(), 2);
        assert_eq!(all.sessions[0].id, "sess-alpha");
        assert_eq!(all.sessions[0].attention, AttentionBucket::NeedsApproval);
        assert_eq!(all.sessions[0].pr_count, 1);

        // Pin sess-beta -> moves to top despite older timestamp
        set_pinned(&root, "sess-beta", true).unwrap();
        let pinned = cache.query(&root, &SessionQuery::default());
        assert_eq!(pinned.sessions[0].id, "sess-beta");
        assert_eq!(pinned.pinned_count, 1);

        // Archive sess-beta -> hidden by default, shown when include_archived = true
        set_archived(&root, "sess-beta", true).unwrap();
        let active_only = cache.query(&root, &SessionQuery::default());
        assert_eq!(active_only.sessions.len(), 1);
        assert_eq!(active_only.archived_count, 1);

        // Search across branch & conversation
        let found = cache.query(
            &root,
            &SessionQuery {
                search: Some("feat/analytics".into()),
                ..Default::default()
            },
        );
        assert_eq!(found.sessions.len(), 1);
        assert_eq!(found.sessions[0].id, "sess-alpha");

        // On-demand detail inspection
        let detail = inspect_session(&root, "sess-alpha").unwrap();
        assert_eq!(detail.copies.len(), 1);
        let stats = detail.patch_stats.get(&1).unwrap();
        assert_eq!((stats.files_changed, stats.additions, stats.deletions), (1, 2, 1));
        assert!(detail.trace_audit.chain_intact);

        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn a_damaged_meta_file_is_not_replaced() {
        let root = std::env::temp_dir().join(format!("ringo-sessions-{}", crate::task::request_id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(SESSION_META_FILE), "{ half").unwrap();
        assert!(set_pinned(&root, "sess-alpha", true).is_err());
        assert_eq!(std::fs::read_to_string(root.join(SESSION_META_FILE)).unwrap(), "{ half");
        let _ = std::fs::remove_dir_all(&root);
    }
}
