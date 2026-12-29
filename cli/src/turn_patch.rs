//! Durable per-turn patches for the GUI Changes panel and later audit.
//!
//! A turn that could edit files writes `change.patch` and `turn.json` in its job folder when it ends.
//! The GUI reads those files. Undo, apply, drop, and resume do not have to keep a live worktree for
//! the patch to stay visible.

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

/// Writes the patch and record together. The patch is written even when empty, so a later reader can
/// tell "changed nothing" from "never captured".
pub fn save(dir: &Path, record: &TurnRecord, patch: &[u8]) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let patch_file = patch_path(dir);
    let part = dir.join(format!("{PATCH_FILE}.part"));
    fs::write(&part, patch).map_err(|e| format!("{}: {e}", part.display()))?;
    fs::rename(&part, &patch_file).map_err(|e| format!("{}: {e}", patch_file.display()))?;
    let mut saved = record.clone();
    saved.patch_sha256 = Some(sha256_hex(patch));
    let body = serde_json::to_vec_pretty(&saved).map_err(|e| e.to_string())?;
    let record_file = record_path(dir);
    let record_part = dir.join(format!("{RECORD_FILE}.part"));
    fs::write(&record_part, body).map_err(|e| format!("{}: {e}", record_part.display()))?;
    fs::rename(&record_part, &record_file).map_err(|e| format!("{}: {e}", record_file.display()))?;
    Ok(())
}

pub fn load_record(dir: &Path) -> Option<TurnRecord> {
    let bytes = fs::read(record_path(dir)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn load_patch(dir: &Path) -> Result<Vec<u8>, String> {
    fs::read(patch_path(dir)).map_err(|e| format!("{}: {e}", patch_path(dir).display()))
}

/// Marks a saved record after undo, apply, or drop without rewriting the patch bytes.
pub fn update_flags(dir: &Path, undone: Option<bool>, applied: Option<bool>, dropped: Option<bool>) {
    let Some(mut record) = load_record(dir) else {
        return;
    };
    if let Some(v) = undone {
        record.undone = v;
    }
    if let Some(v) = applied {
        record.applied = v;
    }
    if let Some(v) = dropped {
        record.dropped = v;
    }
    if let Ok(body) = serde_json::to_vec_pretty(&record) {
        let _ = fs::write(record_path(dir), body);
    }
}

/// File names from a unified or binary patch, in the order they appear.
pub fn patch_paths(patch: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(patch);
    let mut paths = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("diff --git ") else {
            continue;
        };
        let path = rest
            .rsplit_once(" b/")
            .map(|(_, p)| p)
            .or_else(|| rest.split_once(" b/").map(|(_, p)| p))
            .unwrap_or(rest);
        let path = path.trim_matches('"').to_string();
        if !path.is_empty() && !paths.iter().any(|p| p == &path) {
            paths.push(path);
        }
    }
    paths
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
        out.push_str("  changed nothing\n");
        return out;
    }
    for path in paths {
        let undo = if record.undoable.iter().any(|p| p == &path) {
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

    #[test]
    fn save_round_trips_patch_hash_and_paths() {
        let dir = std::env::temp_dir().join(format!("ringo-turn-patch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let patch = b"diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-one\n+two\n";
        let record = TurnRecord {
            job: 1,
            kind: "folder".into(),
            status: "done".into(),
            agent: "codex".into(),
            before: Some("aaa".into()),
            after: Some("bbb".into()),
            observed: vec!["a.txt".into()],
            undoable: vec!["a.txt".into()],
            capture: "git".into(),
            reason: None,
            patch_sha256: None,
            undone: false,
            applied: false,
            dropped: false,
        };
        save(&dir, &record, patch).unwrap();
        let loaded = load_record(&dir).unwrap();
        assert_eq!(loaded.patch_sha256.as_deref(), Some(sha256_hex(patch).as_str()));
        assert_eq!(load_patch(&dir).unwrap(), patch);
        assert_eq!(patch_paths(patch), ["a.txt"]);
        let _ = fs::remove_dir_all(&dir);
    }
}
