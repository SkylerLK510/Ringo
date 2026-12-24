//! Selective diffing, numbered hunks, partial apply, and line-level review notes for job copies.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::Command;

use crate::snapshot::{git, run_git};
use crate::state_file;

pub const NOTES_FILE: &str = "notes.json";
pub const SNAPSHOT_FILE: &str = "diff-snapshot.json";

/// Tracks which parts of a copy job's change have already been applied to the owner's tree.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedSet {
    /// Paths applied whole.
    #[serde(default)]
    pub files: BTreeSet<String>,
    /// Patch SHA-256 captured when each whole file was applied, so later edits invalidate it.
    #[serde(default)]
    pub file_hashes: BTreeMap<String, String>,
    /// For partially applied text files, the SHA-256 fingerprints of hunks already applied.
    #[serde(default)]
    pub hunks: BTreeMap<String, BTreeSet<String>>,
    /// True once `/apply N` applied every remaining file and hunk of the copy.
    #[serde(default)]
    pub applied_all: bool,
}

impl AppliedSet {
    pub fn is_empty(&self) -> bool {
        !self.applied_all && self.files.is_empty() && self.hunks.values().all(BTreeSet::is_empty)
    }

    pub fn is_file_applied(&self, path: &str) -> bool {
        self.applied_all || self.files.contains(path)
    }

    /// Checks whether `entry` is already applied, invalidating stale entries whose patch changed.
    pub fn is_entry_applied(&self, entry: &DiffFileEntry) -> bool {
        if self.applied_all {
            return true;
        }
        if !self.files.contains(&entry.path) {
            return false;
        }
        match self.file_hashes.get(&entry.path) {
            Some(saved_sha) => saved_sha == &patch_sha(&entry.raw_patch),
            None => true,
        }
    }

    pub fn has_partial(&self, path: &str) -> bool {
        !self.is_file_applied(path) && self.hunks.get(path).is_some_and(|s| !s.is_empty())
    }

    pub fn is_hunk_applied(&self, path: &str, fingerprint: &str) -> bool {
        self.is_file_applied(path) || self.hunks.get(path).is_some_and(|set| set.contains(fingerprint))
    }

    pub fn mark_file_applied(&mut self, path: &str) {
        self.hunks.remove(path);
        self.files.insert(path.to_string());
    }

    pub fn mark_file_applied_with_sha(&mut self, path: &str, sha: String) {
        self.hunks.remove(path);
        self.files.insert(path.to_string());
        self.file_hashes.insert(path.to_string(), sha);
    }

    pub fn mark_hunk_applied(&mut self, path: &str, fingerprint: String, total_hunks: usize) {
        if self.is_file_applied(path) {
            return;
        }
        let set = self.hunks.entry(path.to_string()).or_default();
        set.insert(fingerprint);
        if total_hunks > 0 && set.len() >= total_hunks {
            self.mark_file_applied(path);
        }
    }

    pub fn mark_all(&mut self, entries: impl IntoIterator<Item = (String, String)>) {
        for (p, sha) in entries {
            self.files.insert(p.clone());
            self.file_hashes.insert(p, sha);
        }
        self.hunks.clear();
        self.applied_all = true;
    }

    /// Invalidates `applied_all` when a follow-up turn continues in the same copy.
    pub fn reopen_for_followup(&mut self) {
        self.applied_all = false;
    }
}

/// A line-level review comment attached to a copy job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewNote {
    pub path: String,
    pub line: usize,
    #[serde(default)]
    pub line_text: String,
    pub text: String,
    #[serde(default)]
    pub sent: bool,
}

/// Persisted snapshot of the numbered hunks most recently shown by `/diff N PATH`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffSnapshot {
    pub patch_sha: String,
    pub hunks: Vec<String>,
}

/// One parsed unified-diff hunk within a single file's patch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    pub index: usize,
    pub header: String,
    pub raw: Vec<u8>,
    pub fingerprint: String,
    pub old_start: usize,
    pub old_len: usize,
    pub new_start: usize,
    pub new_len: usize,
}

/// One row from `git diff --no-renames --name-status -z`, enriched with counts and rename cross-links.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffFileEntry {
    pub status: String,
    pub path: String,
    pub added: Option<u64>,
    pub removed: Option<u64>,
    pub binary: bool,
    pub mode_change: bool,
    pub renamed_from: Option<String>,
    pub renamed_to: Option<String>,
    pub raw_patch: Vec<u8>,
    pub hunks: Vec<Hunk>,
}

impl DiffFileEntry {
    pub fn supports_hunks(&self) -> bool {
        self.status == "M"
            && !self.binary
            && !self.mode_change
            && self.renamed_from.is_none()
            && self.renamed_to.is_none()
            && !self.hunks.is_empty()
    }

    pub fn whole_reason(&self) -> Option<&'static str> {
        if self.binary {
            Some("binary file")
        } else if self.renamed_from.is_some() || self.renamed_to.is_some() {
            Some("renamed file")
        } else if self.status == "A" {
            Some("new file")
        } else if self.status == "D" {
            Some("deleted file")
        } else if self.status == "T" {
            Some("type change")
        } else if self.mode_change {
            Some("mode change")
        } else {
            None
        }
    }
}

/// Runs `git -C <dir> -c core.quotepath=false --literal-pathspecs <args...>` returning raw stdout.
pub(crate) fn git_literal_raw(dir: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .arg("-c")
        .arg("core.quotepath=false")
        .arg("--literal-pathspecs");
    run_git(cmd, args)
}

pub fn patch_sha(raw: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(raw);
    format!("{:x}", hasher.finalize())
}

fn hunk_fingerprint(header: &str, raw: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(header.as_bytes());
    hasher.update(b"\n");
    hasher.update(raw);
    format!("{:x}", hasher.finalize())
}

/// Splits a shell-style argument string supporting `'...'`, `"..."` (with `\"` / `\\`), and `\x` escapes.
pub fn split_words(input: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if in_word {
                    out.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            '\'' => {
                in_word = true;
                let mut closed = false;
                for sc in chars.by_ref() {
                    if sc == '\'' {
                        closed = true;
                        break;
                    }
                    cur.push(sc);
                }
                if !closed {
                    return Err("unclosed single quote".into());
                }
            }
            '"' => {
                in_word = true;
                let mut closed = false;
                while let Some(dc) = chars.next() {
                    if dc == '"' {
                        closed = true;
                        break;
                    }
                    if dc == '\\' {
                        match chars.next() {
                            Some(esc @ ('"' | '\\' | '$' | '`')) => cur.push(esc),
                            Some(other) => {
                                cur.push('\\');
                                cur.push(other);
                            }
                            None => return Err("unclosed escape inside double quote".into()),
                        }
                    } else {
                        cur.push(dc);
                    }
                }
                if !closed {
                    return Err("unclosed double quote".into());
                }
            }
            '\\' => {
                in_word = true;
                match chars.next() {
                    Some(esc) => cur.push(esc),
                    None => return Err("trailing backslash".into()),
                }
            }
            other => {
                in_word = true;
                cur.push(other);
            }
        }
    }
    if in_word {
        out.push(cur);
    }
    Ok(out)
}

/// Parses `PATH` or `PATH:1,3` (only treating a trailing `:digits(,digits)*` as hunk numbers).
pub fn parse_hunk_spec(arg: &str) -> Result<(String, Option<Vec<usize>>), String> {
    if let Some((path, spec)) = arg.rsplit_once(':')
        && !path.is_empty()
        && !spec.is_empty()
        && spec.bytes().all(|b| b.is_ascii_digit() || b == b',')
    {
        let mut hunks = Vec::new();
        for part in spec.split(',') {
            let n: usize = part
                .parse()
                .ok()
                .filter(|&n| n >= 1)
                .ok_or_else(|| format!("invalid hunk number `{part}` (hunks start at 1)"))?;
            if !hunks.contains(&n) {
                hunks.push(n);
            }
        }
        hunks.sort_unstable();
        return Ok((path.to_string(), Some(hunks)));
    }
    if arg.is_empty() {
        return Err("path cannot be empty".into());
    }
    Ok((arg.to_string(), None))
}

/// Parses `PATH:LINE` (splitting on the last `:` where suffix is a 1-based line number).
pub fn parse_note_spec(arg: &str) -> Result<(String, usize), String> {
    let (path, line_str) = arg
        .rsplit_once(':')
        .ok_or_else(|| "write PATH:LINE, e.g. src/main.rs:42".to_string())?;
    if path.is_empty() {
        return Err("path cannot be empty".into());
    }
    let line: usize = line_str
        .parse()
        .ok()
        .filter(|&n| n >= 1)
        .ok_or_else(|| format!("invalid line number `{line_str}` (lines start at 1)"))?;
    Ok((path.to_string(), line))
}

/// Parses `git diff --no-renames --name-status -z` output into `(status, path)` pairs.
pub(crate) fn parse_name_status_z(raw: &[u8]) -> Result<Vec<(String, String)>, String> {
    let mut parts = raw.split(|&b| b == 0).filter(|s| !s.is_empty());
    let mut out = Vec::new();
    while let Some(status_bytes) = parts.next() {
        let status = String::from_utf8_lossy(status_bytes).into_owned();
        if status.starts_with('R') || status.starts_with('C') {
            let _old = parts.next();
            if let Some(new_path) = parts.next() {
                let p = std::str::from_utf8(new_path)
                    .map_err(|_| "diff contains a non-UTF-8 path, which cannot be selected safely by name")?;
                out.push((status, p.to_string()));
            }
        } else if let Some(path) = parts.next() {
            let p = std::str::from_utf8(path)
                .map_err(|_| "diff contains a non-UTF-8 path, which cannot be selected safely by name")?;
            out.push((status, p.to_string()));
        }
    }
    Ok(out)
}

/// Parses `git diff -M --name-status -z` solely to find rename pairs `(old, new)`.
fn parse_renames_z(raw: &[u8]) -> Vec<(String, String)> {
    let mut parts = raw.split(|&b| b == 0).filter(|s| !s.is_empty());
    let mut out = Vec::new();
    while let Some(status_bytes) = parts.next() {
        let status = String::from_utf8_lossy(status_bytes);
        if status.starts_with('R') {
            if let (Some(old_p), Some(new_p)) = (parts.next(), parts.next())
                && let (Ok(old_s), Ok(new_s)) = (std::str::from_utf8(old_p), std::str::from_utf8(new_p))
            {
                out.push((old_s.to_string(), new_s.to_string()));
            }
        } else if status.starts_with('C') {
            let _ = parts.next();
            let _ = parts.next();
        } else {
            let _ = parts.next();
        }
    }
    out
}

/// Parses `git diff --no-renames --numstat -z` output into `path -> (added, removed, binary)`.
fn parse_numstat_z(raw: &[u8]) -> BTreeMap<String, (Option<u64>, Option<u64>, bool)> {
    let mut out = BTreeMap::new();
    for rec in raw.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let Ok(text) = std::str::from_utf8(rec) else {
            continue;
        };
        let mut fields = text.splitn(3, '\t');
        let (Some(add_s), Some(rem_s), Some(path)) = (fields.next(), fields.next(), fields.next()) else {
            continue;
        };
        let binary = add_s == "-" || rem_s == "-";
        let added = (!binary).then(|| add_s.parse().ok()).flatten();
        let removed = (!binary).then(|| rem_s.parse().ok()).flatten();
        out.insert(path.to_string(), (added, removed, binary));
    }
    out
}

/// Lists all changed files in `wt` against `base` (stages `git add -A` inside the copy first).
pub fn list_diff_files(wt: &Path, base: &str) -> Result<Vec<DiffFileEntry>, String> {
    git(wt, &["add", "-A"])?;
    let status_raw = git_literal_raw(wt, &["diff", "--cached", "--no-renames", "--name-status", "-z", base])?;
    let numstat_raw = git_literal_raw(wt, &["diff", "--cached", "--no-renames", "--numstat", "-z", base])?;
    let renames_raw = git_literal_raw(wt, &["diff", "--cached", "-M", "--name-status", "-z", base])?;

    let statuses = parse_name_status_z(&status_raw)?;
    let numstats = parse_numstat_z(&numstat_raw);
    let renames = parse_renames_z(&renames_raw);

    let mut renamed_to: BTreeMap<String, String> = BTreeMap::new();
    let mut renamed_from: BTreeMap<String, String> = BTreeMap::new();
    for (old_p, new_p) in renames {
        renamed_to.insert(old_p.clone(), new_p.clone());
        renamed_from.insert(new_p, old_p);
    }

    let mut entries = Vec::with_capacity(statuses.len());
    for (status, path) in statuses {
        let (added, removed, ns_binary) = numstats.get(&path).copied().unwrap_or((None, None, false));
        let raw_patch = git_literal_raw(
            wt,
            &[
                "diff",
                "--cached",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--binary",
                base,
                "--",
                &path,
            ],
        )?;
        let (_, hunks, patch_binary, mode_change) = parse_file_patch(&raw_patch);
        entries.push(DiffFileEntry {
            renamed_from: renamed_from.get(&path).cloned(),
            renamed_to: renamed_to.get(&path).cloned(),
            status,
            path,
            added,
            removed,
            binary: ns_binary || patch_binary,
            mode_change,
            raw_patch,
            hunks,
        });
    }
    Ok(entries)
}

/// Fetches and parses a single file's change entry inside `wt` against `base`.
pub fn load_file_entry(wt: &Path, base: &str, path: &str) -> Result<DiffFileEntry, String> {
    let entries = list_diff_files(wt, base)?;
    entries
        .into_iter()
        .find(|e| e.path == path)
        .ok_or_else(|| format!("`{path}` is not changed in this copy"))
}

/// Parses a single-file git patch into `(header_bytes, hunks, is_binary, is_mode_change)`.
pub fn parse_file_patch(raw: &[u8]) -> (Vec<u8>, Vec<Hunk>, bool, bool) {
    let mut lines: Vec<&[u8]> = Vec::new();
    let mut start = 0usize;
    for (i, &b) in raw.iter().enumerate() {
        if b == b'\n' {
            lines.push(&raw[start..=i]);
            start = i + 1;
        }
    }
    if start < raw.len() {
        lines.push(&raw[start..]);
    }

    let mut header = Vec::new();
    let mut hunks = Vec::new();
    let mut current: Option<(String, Vec<u8>)> = None;
    let mut in_header = true;
    let mut is_binary = false;
    let mut old_mode = false;
    let mut new_mode = false;

    for line in lines {
        if in_header {
            if line.starts_with(b"GIT binary patch") || line.starts_with(b"Binary files ") {
                is_binary = true;
            }
            if line.starts_with(b"old mode ") {
                old_mode = true;
            }
            if line.starts_with(b"new mode ") {
                new_mode = true;
            }
            if !is_binary && line.starts_with(b"@@ ") {
                in_header = false;
                let hdr = String::from_utf8_lossy(line).trim_end_matches(['\r', '\n']).to_string();
                current = Some((hdr, line.to_vec()));
            } else {
                header.extend_from_slice(line);
            }
        } else if line.starts_with(b"@@ ") {
            if let Some((hdr, body)) = current.take() {
                hunks.push(make_hunk(hunks.len() + 1, hdr, body));
            }
            let hdr = String::from_utf8_lossy(line).trim_end_matches(['\r', '\n']).to_string();
            current = Some((hdr, line.to_vec()));
        } else if let Some((_, ref mut body)) = current {
            body.extend_from_slice(line);
        }
    }
    if let Some((hdr, body)) = current.take() {
        hunks.push(make_hunk(hunks.len() + 1, hdr, body));
    }

    (header, hunks, is_binary, old_mode || new_mode)
}

fn make_hunk(index: usize, header: String, raw: Vec<u8>) -> Hunk {
    let (old_start, old_len, new_start, new_len) = parse_hunk_range(&header);
    let fingerprint = hunk_fingerprint(&header, &raw);
    Hunk {
        index,
        header,
        raw,
        fingerprint,
        old_start,
        old_len,
        new_start,
        new_len,
    }
}

fn parse_hunk_range(header: &str) -> (usize, usize, usize, usize) {
    let inner = header
        .strip_prefix("@@ ")
        .and_then(|s| s.split_once(" @@").map(|(r, _)| r))
        .unwrap_or("");
    let mut parts = inner.split_whitespace();
    let (old_s, old_l) = parts
        .next()
        .and_then(|s| s.strip_prefix('-'))
        .map(parse_span)
        .unwrap_or((0, 0));
    let (new_s, new_l) = parts
        .next()
        .and_then(|s| s.strip_prefix('+'))
        .map(parse_span)
        .unwrap_or((0, 0));
    (old_s, old_l, new_s, new_l)
}

fn parse_span(span: &str) -> (usize, usize) {
    match span.split_once(',') {
        Some((a, b)) => (a.parse().unwrap_or(0), b.parse().unwrap_or(0)),
        None => (span.parse().unwrap_or(0), 1),
    }
}

/// Builds a valid unified patch containing only the requested 1-based hunk indices of a single file patch.
pub fn build_hunk_patch(raw: &[u8], selected: &[usize]) -> Result<(Vec<u8>, Vec<Hunk>), String> {
    let (header, hunks, is_binary, mode_change) = parse_file_patch(raw);
    if is_binary {
        return Err("binary files cannot be applied by hunk; apply the file whole".into());
    }
    if mode_change {
        return Err("mode changes cannot be applied by hunk; apply the file whole".into());
    }
    if hunks.is_empty() {
        return Err("this file has no text hunks to select; apply it whole".into());
    }
    if selected.is_empty() {
        return Err("give at least one hunk number, e.g. PATH:1,3".into());
    }
    let mut wanted = BTreeSet::new();
    for &idx in selected {
        if idx == 0 || idx > hunks.len() {
            return Err(format!("hunk {idx} does not exist (file has {} hunk(s))", hunks.len()));
        }
        wanted.insert(idx);
    }
    let mut patch = header;
    let mut picked = Vec::new();
    for hunk in hunks {
        if wanted.contains(&hunk.index) {
            patch.extend_from_slice(&hunk.raw);
            picked.push(hunk);
        }
    }
    Ok((patch, picked))
}

/// Builds a patch containing only the unapplied hunks of a partially applied text file.
pub fn build_remaining_hunk_patch(entry: &DiffFileEntry, applied: &AppliedSet) -> Option<Vec<u8>> {
    if applied.is_entry_applied(entry) {
        return None;
    }
    if !applied.has_partial(&entry.path) || !entry.supports_hunks() {
        return Some(entry.raw_patch.clone());
    }
    let (header, hunks, _, _) = parse_file_patch(&entry.raw_patch);
    let mut patch = header;
    let mut any = false;
    for hunk in hunks {
        if !applied.is_hunk_applied(&entry.path, &hunk.fingerprint) {
            patch.extend_from_slice(&hunk.raw);
            any = true;
        }
    }
    any.then_some(patch)
}

/// Formats `/diff N`: file list with lines added/removed, rename pairs, and applied status.
pub fn format_file_list(id: usize, entries: &[DiffFileEntry], applied: &AppliedSet) -> String {
    if entries.is_empty() {
        return format!("  #{id} changed nothing");
    }
    let mut lines = Vec::with_capacity(entries.len() + 2);
    lines.push(format!(
        "  #{id}: {} file{} (/diff {id} PATH for hunks, /diff {id} --all for full patch)",
        entries.len(),
        if entries.len() == 1 { "" } else { "s" }
    ));
    for e in entries {
        let counts = if e.binary {
            "binary".to_string()
        } else {
            let add = e.added.unwrap_or(0);
            let rem = e.removed.unwrap_or(0);
            format!("+{add} -{rem}")
        };
        let mut tags = Vec::new();
        if let Some(to) = &e.renamed_to {
            tags.push(format!("deleted; renamed to {to}"));
        } else if let Some(from) = &e.renamed_from {
            tags.push(format!("added; renamed from {from}"));
        } else if let Some(reason) = e.whole_reason() {
            tags.push(reason.to_string());
        }
        if applied.is_entry_applied(e) {
            tags.push("applied".to_string());
        } else if applied.has_partial(&e.path) {
            tags.push("partial".to_string());
        }
        let suffix = if tags.is_empty() {
            String::new()
        } else {
            format!(" ({})", tags.join("; "))
        };
        lines.push(format!("  {} {:<12} {}{}", e.status, counts, e.path, suffix));
    }
    lines.join("\n")
}

/// Formats `/diff N PATH`: numbered hunks for text modifications, whole patch otherwise.
pub fn format_file_diff(id: usize, entry: &DiffFileEntry, applied: &AppliedSet) -> String {
    if !entry.supports_hunks() {
        let reason = entry.whole_reason().unwrap_or("whole file only");
        let rename_note = match (&entry.renamed_from, &entry.renamed_to) {
            (Some(from), _) => format!("; renamed from {from}"),
            (_, Some(to)) => format!("; renamed to {to}"),
            _ => String::new(),
        };
        let state = if applied.is_entry_applied(entry) {
            "; already applied"
        } else {
            ""
        };
        return format!(
            "  #{id} {} ({reason}{rename_note}{state} — apply whole)\n{}",
            entry.path,
            String::from_utf8_lossy(&entry.raw_patch)
        );
    }
    let (header, hunks, _, _) = parse_file_patch(&entry.raw_patch);
    let mut out = format!(
        "  #{id} {} ({} hunk{}; /apply {id} PATH:1,3 applies selected hunks)\n{}",
        entry.path,
        hunks.len(),
        if hunks.len() == 1 { "" } else { "s" },
        String::from_utf8_lossy(&header)
    );
    for h in hunks {
        let tag = if applied.is_hunk_applied(&entry.path, &h.fingerprint) {
            " (applied)"
        } else {
            ""
        };
        let body = String::from_utf8_lossy(&h.raw);
        let rest = body.split_once('\n').map_or("", |(_, r)| r);
        out.push_str(&format!("[{}]{tag} {}\n{rest}", h.index, h.header));
    }
    out
}

/// Extracts the text of `line` (1-based) from `path`'s change inside `wt` against `base`.
pub fn extract_line_from_patch(wt: &Path, base: &str, path: &str, line: usize) -> Result<String, String> {
    let raw = git_literal_raw(
        wt,
        &[
            "diff",
            "--cached",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            base,
            "--",
            path,
        ],
    )?;
    let (_, hunks, is_binary, _) = parse_file_patch(&raw);
    if is_binary {
        return Ok("(binary file)".to_string());
    }
    let mut old_match = None;
    for hunk in &hunks {
        let text = String::from_utf8_lossy(&hunk.raw);
        let mut old_no = hunk.old_start;
        let mut new_no = hunk.new_start;
        for row in text.lines().skip(1) {
            if let Some(body) = row.strip_prefix('+') {
                if new_no == line {
                    return Ok(body.to_string());
                }
                new_no += 1;
            } else if let Some(body) = row.strip_prefix('-') {
                if old_no == line && old_match.is_none() {
                    old_match = Some(body.to_string());
                }
                old_no += 1;
            } else if let Some(body) = row.strip_prefix(' ') {
                if new_no == line {
                    return Ok(body.to_string());
                }
                old_no += 1;
                new_no += 1;
            }
        }
    }
    if let Some(deleted) = old_match {
        return Ok(deleted);
    }
    // Fall back to the post-change file inside the copy for lines outside diff context.
    // Refuse symlinks or paths that canonicalize outside `wt`.
    let rel = Path::new(path);
    if !rel.is_absolute() && !rel.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        let full = wt.join(rel);
        if let (Ok(canon_wt), Ok(canon_full)) = (fs::canonicalize(wt), fs::canonicalize(&full))
            && canon_full.starts_with(&canon_wt)
            && let Ok(content) = fs::read_to_string(&canon_full)
            && let Some(found) = content.lines().nth(line.saturating_sub(1))
        {
            return Ok(found.to_string());
        }
    }
    Ok("(line not found in change)".to_string())
}

pub fn load_snapshots(job_dir: &Path) -> BTreeMap<String, DiffSnapshot> {
    fs::read(job_dir.join(SNAPSHOT_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub fn save_snapshots(job_dir: &Path, map: &BTreeMap<String, DiffSnapshot>) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(map).map_err(|e| e.to_string())?;
    state_file::replace(&job_dir.join(SNAPSHOT_FILE), &bytes).map_err(|e| e.to_string())
}

pub fn load_notes(job_dir: &Path) -> Vec<ReviewNote> {
    fs::read(job_dir.join(NOTES_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub fn save_notes(job_dir: &Path, notes: &[ReviewNote]) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(notes).map_err(|e| e.to_string())?;
    state_file::replace(&job_dir.join(NOTES_FILE), &bytes).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_words_handles_spaces_quotes_and_escapes() {
        assert_eq!(
            split_words(r#"1 "my file.rs:1,3" 'a*b' -dash café.txt "quote\"x""#).unwrap(),
            vec!["1", "my file.rs:1,3", "a*b", "-dash", "café.txt", "quote\"x"]
        );
        assert!(split_words(r#""unclosed"#).is_err());
    }

    #[test]
    fn hunk_and_note_specs_parse_strictly() {
        assert_eq!(parse_hunk_spec("a.rs").unwrap(), ("a.rs".into(), None));
        assert_eq!(
            parse_hunk_spec("my file.rs:3,1,3").unwrap(),
            ("my file.rs".into(), Some(vec![1, 3]))
        );
        assert_eq!(
            parse_hunk_spec("dir:1/file.rs").unwrap(),
            ("dir:1/file.rs".into(), None)
        );
        assert!(parse_hunk_spec("a.rs:0").is_err());
        assert_eq!(parse_note_spec("src/a b.rs:12").unwrap(), ("src/a b.rs".into(), 12));
        assert!(parse_note_spec("src/a.rs").is_err());
        assert!(parse_note_spec("src/a.rs:0").is_err());
    }

    #[test]
    fn name_status_and_numstat_z_preserve_special_filenames() {
        let status = b"A\0a*b.txt\0D\0old name.txt\0M\0-lead.txt\0";
        assert_eq!(
            parse_name_status_z(status).unwrap(),
            vec![
                ("A".into(), "a*b.txt".into()),
                ("D".into(), "old name.txt".into()),
                ("M".into(), "-lead.txt".into()),
            ]
        );
        let renames = b"R100\0old name.txt\0a*b.txt\0";
        assert_eq!(
            parse_renames_z(renames),
            vec![("old name.txt".into(), "a*b.txt".into())]
        );
        let numstat = b"3\t1\tcaf\xc3\xa9.txt\0-\t-\timg.bin\0";
        let ns = parse_numstat_z(numstat);
        assert_eq!(ns["café.txt"], (Some(3), Some(1), false));
        assert_eq!(ns["img.bin"], (None, None, true));
    }

    #[test]
    fn build_hunk_patch_selects_requested_hunks_only() {
        let raw = b"diff --git a/x.txt b/x.txt\nindex 111..222 100644\n--- a/x.txt\n+++ b/x.txt\n@@ -1,2 +1,2 @@\n-a\n+A\n b\n@@ -10,2 +10,2 @@\n-c\n+C\n d\n";
        let (patch, picked) = build_hunk_patch(raw, &[2]).unwrap();
        let text = String::from_utf8(patch).unwrap();
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].index, 2);
        assert!(text.contains("-c\n+C\n"));
        assert!(!text.contains("-a\n+A\n"));
        assert!(build_hunk_patch(raw, &[3]).is_err());
    }
}
