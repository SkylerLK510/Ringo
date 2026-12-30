//! Durable per-turn patches for the GUI Changes panel and later audit.
//!
//! A turn that could edit files writes `change.patch` and `turn.json` in its job folder when it ends.
//! The GUI reads those files. Undo, apply, drop, and resume do not have to keep a live worktree for
//! the patch to stay visible.

use crate::state_file;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

pub const PATCH_FILE: &str = "change.patch";
pub const RECORD_FILE: &str = "turn.json";

/// What the GUI and `/diff` need to reopen a turn after the live tree has moved on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRecord {
    pub job: usize,
    /// `"folder"` for an in-folder turn, `"copy"` for a private worktree.
    pub kind: String,
    pub status: String,
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    /// Every path the snapshots say changed, including files `/undo` will not take back.
    #[serde(default)]
    pub observed: Vec<String>,
    /// The subset `/undo` may restore.
    #[serde(default)]
    pub undoable: Vec<String>,
    /// `git`, `partial`, or `unavailable`.
    pub capture: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_sha256: Option<String>,
    #[serde(default)]
    pub undone: bool,
    #[serde(default)]
    pub applied: bool,
    #[serde(default)]
    pub dropped: bool,
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

pub fn patch_path(dir: &Path) -> PathBuf {
    dir.join(PATCH_FILE)
}

pub fn record_path(dir: &Path) -> PathBuf {
    dir.join(RECORD_FILE)
}

/// Writes the patch and record atomically. The patch is written even when empty, so a later reader
/// can tell "changed nothing" from "never captured".
pub fn save(dir: &Path, record: &TurnRecord, patch: &[u8]) -> Result<(), String> {
    let patch_file = patch_path(dir);
    state_file::replace(&patch_file, patch).map_err(|e| format!("{}: {e}", patch_file.display()))?;
    let mut saved = record.clone();
    saved.patch_sha256 = Some(sha256_hex(patch));
    let body = serde_json::to_vec_pretty(&saved).map_err(|e| e.to_string())?;
    let record_file = record_path(dir);
    state_file::replace(&record_file, &body).map_err(|e| format!("{}: {e}", record_file.display()))?;
    Ok(())
}

/// Writes a record when patch capture was unavailable: leaves `patch_sha256` unset and removes any
/// stale `change.patch` so readers never mistake an unavailable capture for an empty diff.
pub fn save_unavailable(dir: &Path, record: &TurnRecord) -> Result<(), String> {
    let patch_file = patch_path(dir);
    if let Err(e) = fs::remove_file(&patch_file)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(format!("{}: {e}", patch_file.display()));
    }
    let mut saved = record.clone();
    saved.patch_sha256 = None;
    let body = serde_json::to_vec_pretty(&saved).map_err(|e| e.to_string())?;
    let record_file = record_path(dir);
    state_file::replace(&record_file, &body).map_err(|e| format!("{}: {e}", record_file.display()))?;
    Ok(())
}

pub fn load_record(dir: &Path) -> Option<TurnRecord> {
    let bytes = fs::read(record_path(dir)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn load_patch(dir: &Path) -> Result<Vec<u8>, String> {
    fs::read(patch_path(dir)).map_err(|e| format!("{}: {e}", patch_path(dir).display()))
}

/// Replaces the patch of a copy that is still being worked on, and the hash in its record with it.
pub fn refresh_patch(dir: &Path, patch: &[u8]) -> Result<(), String> {
    match load_record(dir) {
        Some(record) => save(dir, &record, patch),
        None => state_file::replace(&patch_path(dir), patch).map_err(|e| e.to_string()),
    }
}

/// Marks a saved record after undo, apply, or drop without rewriting the patch bytes. A turn without a record has
/// nothing to mark.
pub fn update_flags(
    dir: &Path,
    undone: Option<bool>,
    applied: Option<bool>,
    dropped: Option<bool>,
) -> Result<(), String> {
    let path = record_path(dir);
    let failed = |e: std::io::Error| format!("{}: {e}", path.display());
    if !path.exists() {
        return Ok(());
    }
    let _lock = state_file::lock(&path).map_err(failed)?;
    let mut record = load_record(dir).ok_or_else(|| format!("{}: cannot be read", path.display()))?;
    if let Some(v) = undone {
        record.undone = v;
    }
    if let Some(v) = applied {
        record.applied = v;
    }
    if let Some(v) = dropped {
        record.dropped = v;
    }
    let body = serde_json::to_vec_pretty(&record).map_err(|e| e.to_string())?;
    state_file::replace(&path, &body).map_err(failed)
}

fn unescape_git_quoted(inner: &str) -> String {
    let bytes = inner.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'\\' => {
                    out.push(b'\\');
                    i += 2;
                }
                b'"' => {
                    out.push(b'"');
                    i += 2;
                }
                b't' => {
                    out.push(b'\t');
                    i += 2;
                }
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 2;
                }
                b'a' => {
                    out.push(0x07);
                    i += 2;
                }
                b'b' => {
                    out.push(0x08);
                    i += 2;
                }
                b'f' => {
                    out.push(0x0c);
                    i += 2;
                }
                b'v' => {
                    out.push(0x0b);
                    i += 2;
                }
                b'0'..=b'7' if i + 3 < bytes.len() => {
                    let oct = &bytes[i + 1..i + 4];
                    if oct.iter().all(|b| (b'0'..=b'7').contains(b)) {
                        let val = ((oct[0] - b'0') << 6) | ((oct[1] - b'0') << 3) | (oct[2] - b'0');
                        out.push(val);
                        i += 4;
                    } else {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
                other => {
                    out.push(other);
                    i += 2;
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Extracts the `b/` file path from a `diff --git ...` header line.
pub fn diff_git_path(line: &str) -> Option<String> {
    let rest = line.strip_prefix("diff --git ")?;
    if rest.ends_with('"') {
        if rest.starts_with("\"a/") && rest.len() >= 9 && (rest.len() - 9).is_multiple_of(2) {
            let p_len = (rest.len() - 9) / 2;
            let mid = 3 + p_len;
            if rest.is_char_boundary(mid)
                && rest.get(mid..mid + 5) == Some("\" \"b/")
                && rest.get(3..mid) == rest.get(mid + 5..rest.len() - 1)
            {
                return Some(unescape_git_quoted(&rest[mid + 5..rest.len() - 1]));
            }
        }
        if let Some((_, quoted)) = rest.rsplit_once(" \"b/") {
            let inner = quoted.strip_suffix('"')?;
            return Some(unescape_git_quoted(inner));
        }
    }
    if rest.starts_with("a/") && rest.len() >= 5 && (rest.len() - 5).is_multiple_of(2) {
        let p_len = (rest.len() - 5) / 2;
        let mid = 2 + p_len;
        if rest.is_char_boundary(mid)
            && rest.get(mid..mid + 3) == Some(" b/")
            && rest.get(2..mid) == rest.get(mid + 3..)
        {
            return Some(rest[mid + 3..].to_string());
        }
    }
    let (_, path) = rest.rsplit_once(" b/")?;
    (!path.is_empty()).then(|| path.to_string())
}

/// File names from a unified or binary patch, in the order they appear.
pub fn patch_paths(patch: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(patch);
    let mut paths = Vec::new();
    for line in text.lines() {
        let Some(path) = diff_git_path(line) else {
            continue;
        };
        if !path.is_empty() && !paths.iter().any(|p| p == &path) {
            paths.push(path);
        }
    }
    paths
}

/// Extracts the section of `patch` belonging to the exact file `wanted`.
pub fn extract_file_patch(patch: &str, wanted: &str) -> Option<String> {
    let normalized = wanted.replace('\\', "/");
    let wanted = normalized.strip_prefix("./").unwrap_or(&normalized);
    let mut keep = false;
    let mut out = String::new();
    for line in patch.lines() {
        if line.starts_with("diff --git ") {
            keep = diff_git_path(line).is_some_and(|p| p == wanted);
        }
        if keep {
            out.push_str(line);
            out.push('\n');
        }
    }
    (!out.is_empty()).then_some(out)
}

pub fn format_summary(id: usize, record: &TurnRecord, patch: &[u8]) -> String {
    let mut out = format!("#{id} · {} · {}", record.kind, record.status);
    if record.undone {
        out.push_str(" · undone");
    }
    if record.applied {
        out.push_str(" · applied");
    }
    if record.dropped {
        out.push_str(" · copy dropped");
    }
    out.push('\n');
    if record.capture != "git" {
        out.push_str(&format!(
            "  capture {}: {}\n",
            record.capture,
            record.reason.as_deref().unwrap_or("patch bytes unavailable")
        ));
    }
    let paths = if record.observed.is_empty() {
        patch_paths(patch)
    } else {
        record.observed.clone()
    };
    if paths.is_empty() && patch.is_empty() {
        if record.capture == "git" {
            out.push_str("  changed nothing\n");
        }
        return out;
    }
    let show_undo = record.kind == "folder";
    for path in paths {
        let undo = if !show_undo || record.undoable.iter().any(|p| p == &path) {
            ""
        } else {
            "  (visible, not undoable)"
        };
        out.push_str(&format!("  {path}{undo}\n"));
    }
    out
}

/// Lists saved turn records under a session folder (`…/shell/<session>/jobs/<id>/turn.json`).
pub fn list_session(session_dir: &Path) -> Vec<(PathBuf, TurnRecord)> {
    let jobs = session_dir.join("jobs");
    let Ok(entries) = fs::read_dir(&jobs) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if let Some(record) = load_record(&dir) {
            found.push((dir, record));
        }
    }
    found.sort_by_key(|(_, r)| r.job);
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ringo-turn-patch-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_record(kind: &str, capture: &str) -> TurnRecord {
        TurnRecord {
            job: 1,
            kind: kind.into(),
            status: "done".into(),
            agent: "codex".into(),
            before: Some("aaa".into()),
            after: Some("bbb".into()),
            observed: vec!["a.txt".into()],
            undoable: if kind == "folder" {
                vec!["a.txt".into()]
            } else {
                Vec::new()
            },
            capture: capture.into(),
            reason: None,
            patch_sha256: None,
            undone: false,
            applied: false,
            dropped: false,
        }
    }

    #[test]
    fn save_round_trips_patch_hash_and_paths() {
        let dir = temp_dir("round-trip");
        let patch = b"diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-one\n+two\n";
        let record = sample_record("folder", "git");
        save(&dir, &record, patch).unwrap();
        let loaded = load_record(&dir).unwrap();
        assert_eq!(loaded.patch_sha256.as_deref(), Some(sha256_hex(patch).as_str()));
        assert_eq!(load_patch(&dir).unwrap(), patch);
        assert_eq!(patch_paths(patch), ["a.txt"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_unavailable_omits_patch_file_and_sha256() {
        let dir = temp_dir("unavailable");
        // Seed a stale patch file to verify save_unavailable clears it.
        save(&dir, &sample_record("folder", "git"), b"stale").unwrap();
        let mut record = sample_record("folder", "unavailable");
        record.reason = Some("snapshot failed".into());
        save_unavailable(&dir, &record).unwrap();
        let loaded = load_record(&dir).unwrap();
        assert_eq!(loaded.capture, "unavailable");
        assert_eq!(loaded.patch_sha256, None);
        assert!(!patch_path(&dir).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_paths_and_extract_file_patch_handle_prefixes_spaces_and_quotes() {
        let patch = concat!(
            "diff --git a/a.rs.bak b/a.rs.bak\n--- a/a.rs.bak\n+++ b/a.rs.bak\n+bak\n",
            "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n+real\n",
            "diff --git a/dir b/file name.txt b/dir b/file name.txt\n+space\n",
            "diff --git \"a/tab\\tfile.txt\" \"b/tab\\tfile.txt\"\n+quoted\n",
        );
        assert_eq!(
            patch_paths(patch.as_bytes()),
            vec!["a.rs.bak", "a.rs", "dir b/file name.txt", "tab\tfile.txt"]
        );
        let extracted = extract_file_patch(patch, "a.rs").unwrap();
        assert!(extracted.contains("+real"));
        assert!(!extracted.contains("+bak"), "prefix match leaked: {extracted}");
        assert!(extract_file_patch(patch, "./a.rs").unwrap().contains("+real"));
        assert!(
            extract_file_patch(patch, "dir b/file name.txt")
                .unwrap()
                .contains("+space")
        );
        assert!(extract_file_patch(patch, "tab\tfile.txt").unwrap().contains("+quoted"));
        assert!(extract_file_patch(patch, "a").is_none());
    }

    #[test]
    fn format_summary_handles_copy_and_unavailable_records() {
        let copy = sample_record("copy", "git");
        let summary = format_summary(2, &copy, b"");
        assert!(summary.contains("  a.txt\n"), "{summary}");
        assert!(!summary.contains("not undoable"), "{summary}");

        let mut unavailable = sample_record("folder", "unavailable");
        unavailable.observed.clear();
        unavailable.undoable.clear();
        unavailable.reason = Some("outside git".into());
        let unavail_summary = format_summary(3, &unavailable, b"");
        assert!(
            unavail_summary.contains("capture unavailable: outside git"),
            "{unavail_summary}"
        );
        assert!(!unavail_summary.contains("changed nothing"), "{unavail_summary}");

        let mut partial_undo = sample_record("folder", "git");
        partial_undo.observed = vec!["a.txt".into(), "other.txt".into()];
        partial_undo.undoable = vec!["a.txt".into()];
        let folder_summary = format_summary(4, &partial_undo, b"");
        assert!(folder_summary.contains("  a.txt\n"), "{folder_summary}");
        assert!(
            folder_summary.contains("  other.txt  (visible, not undoable)\n"),
            "{folder_summary}"
        );
    }

    #[test]
    fn update_flags_updates_atomically_without_touching_patch() {
        let dir = temp_dir("flags");
        let patch = b"diff --git a/a.txt b/a.txt\n+one\n";
        save(&dir, &sample_record("folder", "git"), patch).unwrap();
        update_flags(&dir, Some(true), None, None).unwrap();
        let loaded = load_record(&dir).unwrap();
        assert!(loaded.undone);
        assert_eq!(loaded.patch_sha256.as_deref(), Some(sha256_hex(patch).as_str()));
        assert_eq!(load_patch(&dir).unwrap(), patch);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_session_sorts_numerically_and_skips_non_records() {
        let dir = temp_dir("list-session");
        for job_id in [10usize, 2, 1] {
            let mut rec = sample_record("folder", "git");
            rec.job = job_id;
            save(&dir.join("jobs").join(job_id.to_string()), &rec, b"").unwrap();
        }
        fs::create_dir_all(dir.join("jobs").join("not-a-job")).unwrap();
        fs::write(dir.join("jobs").join("not-a-job").join("turn.json"), b"not json").unwrap();
        let listed = list_session(&dir);
        let ids: Vec<usize> = listed.into_iter().map(|(_, r)| r.job).collect();
        assert_eq!(ids, vec![1, 2, 10]);
        let _ = fs::remove_dir_all(&dir);
    }
}
