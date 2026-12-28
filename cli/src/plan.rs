//! Plan, approve, and build workflow state stored outside the project directory.
//!
//! Keeps plan paths, atomic read/write locking, SHA-256 approval digests, project drift checks,
//! and prompt framing out of `tui.rs` so both terminal and desktop front ends share one engine.

use crate::Mode;
use crate::state_file;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Paths holding a plan's text and approval metadata in Ringo's state directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanPaths {
    pub md: PathBuf,
    pub meta: PathBuf,
}

impl PlanPaths {
    pub fn in_dir(dir: &Path) -> Self {
        Self {
            md: dir.join("plan.md"),
            meta: dir.join("plan.meta.json"),
        }
    }
}

/// Lifecycle state of a plan file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PlanStatus {
    Draft,
    Approved {
        digest: String,
        by_session: String,
        approved_at: u64,
    },
}

/// Persistent metadata stored next to `plan.md` in `plan.meta.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanMeta {
    pub version: u8,
    pub state: PlanStatus,
    pub digest: String,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub written_at: u64,
    /// Relative repo paths named in the plan mapped to their SHA-256 digest when written
    /// (`None` when the file did not exist yet).
    #[serde(default)]
    pub file_digests: BTreeMap<String, Option<String>>,
}

/// Loaded plan text paired with its metadata and live content digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedPlan {
    pub text: String,
    pub meta: PlanMeta,
    /// Whether `plan.md` changed since the recorded approval digest (forcing re-review).
    pub edited_since_meta: bool,
}

/// Outcome of attempting to approve and start building the open plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BuildCheck {
    Missing,
    ReadMode,
    NeedsReview {
        text: String,
        digest: String,
    },
    /// This text was approved before; building it again needs a yes of its own. `changed` are the plan's files that
    /// differ from when it was written, as a build that got part of the way leaves them.
    AlreadyApproved {
        by: String,
        changed: Vec<String>,
        digest: String,
        /// Stands for what the owner was told: a yes that carries it holds only while this is still so.
        seen: String,
    },
    ProjectChanged {
        changed: Vec<String>,
        text: String,
        digest: String,
        seen: String,
    },
    Approved {
        text: String,
        digest: String,
    },
}

/// Lowercase SHA-256 hex digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Resolves a candidate relative path inside `repo`, rejecting escapes (`..`, absolute outside,
/// or symlinks pointing outside `repo`).
fn safe_repo_path(repo: &Path, raw: &str) -> Option<(String, PathBuf)> {
    let trimmed = raw
        .trim()
        .trim_matches(|c| matches!(c, '`' | '"' | '\'' | ',' | ';'))
        .trim_start_matches("./");
    if trimmed.is_empty() || trimmed.contains('\0') || trimmed.starts_with("http://") || trimmed.starts_with("https://")
    {
        return None;
    }
    let rel = Path::new(trimmed);
    if rel.is_absolute() {
        return None;
    }
    let mut clean_parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(s) => clean_parts.push(s.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if clean_parts.is_empty() {
        return None;
    }
    let norm = clean_parts.join("/");
    let joined = repo.join(&norm);
    if joined.exists() {
        let canon_repo = fs::canonicalize(repo).ok()?;
        let canon_file = fs::canonicalize(&joined).ok()?;
        if !canon_file.starts_with(&canon_repo) {
            return None;
        }
    }
    Some((norm, joined))
}

/// Extracts candidate repository-relative file paths from a plan's `## Files` section.
pub fn extract_plan_files(text: &str, repo: &Path) -> BTreeSet<String> {
    let mut files = BTreeSet::new();
    let mut in_files_section = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix('#') {
            let heading = rest.trim_start_matches('#').trim().to_ascii_lowercase();
            in_files_section = heading == "files" || heading.starts_with("files ");
            continue;
        }
        if !in_files_section || trimmed.is_empty() {
            continue;
        }
        let body = trimmed.trim_start_matches(['-', '*', '+']).trim_start();
        // Strip numbered list prefix like `1. ` or `1) `.
        let body = if let Some((num, rest)) = body.split_once(['.', ')'])
            && !num.is_empty()
            && num.bytes().all(|b| b.is_ascii_digit())
            && rest.starts_with(' ')
        {
            rest.trim_start()
        } else {
            body
        };
        // Prefer backtick-wrapped paths; otherwise take the first whitespace-separated token.
        if let Some(after_tick) = body.strip_prefix('`')
            && let Some((candidate, _)) = after_tick.split_once('`')
        {
            // in backticks it is a path as it stands: `Makefile` and `.gitignore` too
            if !candidate.contains("://")
                && let Some((norm, _)) = safe_repo_path(repo, candidate)
            {
                files.insert(norm);
            }
            continue;
        }
        let first = body.split_whitespace().next().unwrap_or("").trim_end_matches(':');
        if let Some((norm, full)) = safe_repo_path(repo, first)
            && (looks_like_path(first) || full.is_file())
        {
            files.insert(norm);
        }
    }
    files
}

fn looks_like_path(tok: &str) -> bool {
    let tok = tok.trim_matches(|c| matches!(c, '`' | '"' | '\'' | ',' | ';'));
    if tok.is_empty() || tok.contains("://") {
        return false;
    }
    tok.contains('/') || (tok.contains('.') && !tok.starts_with('.'))
}

fn digest_repo_file(repo: &Path, rel: &str) -> Option<String> {
    let (_, full) = safe_repo_path(repo, rel)?;
    match fs::read(&full) {
        Ok(bytes) => Some(sha256_hex(&bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => Some("unreadable".into()),
    }
}

/// Captures SHA-256 digests for all files named in `text`'s `## Files` section.
pub fn snapshot_plan_files(text: &str, repo: &Path) -> BTreeMap<String, Option<String>> {
    extract_plan_files(text, repo)
        .into_iter()
        .map(|rel| {
            let digest = digest_repo_file(repo, &rel);
            (rel, digest)
        })
        .collect()
}

/// Returns the plan's files whose contents (or existence) differ from when the plan was written.
pub fn changed_files(meta: &PlanMeta, repo: &Path) -> Vec<String> {
    meta.file_digests
        .iter()
        .filter_map(|(rel, recorded)| {
            let now = digest_repo_file(repo, rel);
            (now != *recorded).then(|| rel.clone())
        })
        .collect()
}

/// The metadata of a plan that was edited, for the text the owner is shown now: each file it still names keeps the
/// digest from when the plan was written, and one it names since is taken as it is at this moment.
fn follow_edit(paths: &PlanPaths, meta: &mut PlanMeta, text: &str, repo: &Path) -> Result<(), String> {
    let known = std::mem::take(&mut meta.file_digests);
    meta.file_digests = snapshot_plan_files(text, repo)
        .into_iter()
        .map(|(rel, now)| {
            let then = known.get(&rel).cloned().unwrap_or(now);
            (rel, then)
        })
        .collect();
    let bytes = serde_json::to_vec_pretty(meta).map_err(|e| e.to_string())?;
    state_file::replace(&paths.meta, &bytes)
        .map_err(|e| format!("could not write plan metadata {}: {e}", paths.meta.display()))
}

/// `load_plan` for the owner to read: what they are shown of an edited plan is what a build is held to.
pub fn show_plan(paths: &PlanPaths, repo: &Path) -> Result<Option<LoadedPlan>, String> {
    if !paths.md.exists() {
        return Ok(None);
    }
    let _lock =
        state_file::lock(&paths.meta).map_err(|e| format!("could not lock plan {}: {e}", paths.meta.display()))?;
    let Some(mut plan) = load_plan(paths)? else {
        return Ok(None);
    };
    if plan.edited_since_meta || !paths.meta.exists() {
        follow_edit(paths, &mut plan.meta, &plan.text, repo)?;
    }
    Ok(Some(plan))
}

fn read_meta_unlocked(paths: &PlanPaths, actual_digest: &str) -> Result<(PlanMeta, bool), String> {
    match fs::read(&paths.meta) {
        Ok(bytes) => {
            let mut meta: PlanMeta = serde_json::from_slice(&bytes)
                .map_err(|e| format!("could not read plan metadata {}: {e}", paths.meta.display()))?;
            let edited = meta.digest != actual_digest;
            if edited {
                // Any edit invalidates prior approval so the owner must review the new text.
                meta.state = PlanStatus::Draft;
                meta.digest = actual_digest.to_string();
            }
            Ok((meta, edited))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((
            PlanMeta {
                version: 1,
                state: PlanStatus::Draft,
                digest: actual_digest.to_string(),
                author: None,
                written_at: 0,
                file_digests: BTreeMap::new(),
            },
            false,
        )),
        Err(e) => Err(format!("could not read plan metadata {}: {e}", paths.meta.display())),
    }
}

/// Loads the open plan without modifying it. Returns `Ok(None)` when no plan exists.
pub fn load_plan(paths: &PlanPaths) -> Result<Option<LoadedPlan>, String> {
    let bytes = match fs::read(&paths.md) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("could not read plan {}: {e}", paths.md.display())),
    };
    let text =
        String::from_utf8(bytes.clone()).map_err(|e| format!("plan {} is not valid UTF-8: {e}", paths.md.display()))?;
    let digest = sha256_hex(&bytes);
    let (meta, edited_since_meta) = read_meta_unlocked(paths, &digest)?;
    Ok(Some(LoadedPlan {
        text,
        meta,
        edited_since_meta,
    }))
}

/// Atomically saves a plan written or revised by an agent. `expected_base_digest` is the plan it was written from
/// (none: there was no plan): one that another shell or an editor put there since is never written over.
pub fn save_plan(
    paths: &PlanPaths,
    repo: &Path,
    text: &str,
    author: &str,
    expected_base_digest: Option<&str>,
) -> Result<LoadedPlan, String> {
    let _lock =
        state_file::lock(&paths.meta).map_err(|e| format!("could not lock plan {}: {e}", paths.meta.display()))?;
    let existing = match fs::read(&paths.md) {
        Ok(b) => Some(sha256_hex(&b)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("could not read existing plan: {e}")),
    };
    if existing.as_deref() != expected_base_digest {
        return Err("the plan changed while the agent was writing; /plan shows the one that is there".into());
    }
    let digest = sha256_hex(text.as_bytes());
    let meta = PlanMeta {
        version: 1,
        state: PlanStatus::Draft,
        digest,
        author: Some(author.to_string()),
        written_at: unix_now(),
        file_digests: snapshot_plan_files(text, repo),
    };
    let meta_bytes = serde_json::to_vec_pretty(&meta).map_err(|e| e.to_string())?;
    state_file::replace(&paths.md, text.as_bytes())
        .map_err(|e| format!("could not write plan {}: {e}", paths.md.display()))?;
    state_file::replace(&paths.meta, &meta_bytes)
        .map_err(|e| format!("could not write plan metadata {}: {e}", paths.meta.display()))?;
    Ok(LoadedPlan {
        text: text.to_string(),
        meta,
        edited_since_meta: false,
    })
}

/// Checks whether the plan may be built now and, if so, atomically records approval under a file
/// lock so two shells cannot approve the same plan simultaneously. `confirmed`: the owner said yes to what an earlier
/// call named (files that changed, a plan approved before), by its `seen`. If that is no longer so, it is asked anew.
pub fn check_and_approve(
    paths: &PlanPaths,
    repo: &Path,
    mode: Mode,
    shown_digest: Option<&str>,
    by_session: &str,
    confirmed: Option<&str>,
) -> Result<BuildCheck, String> {
    if mode == Mode::Read {
        return Ok(BuildCheck::ReadMode);
    }
    let _lock =
        state_file::lock(&paths.meta).map_err(|e| format!("could not lock plan {}: {e}", paths.meta.display()))?;
    let bytes = match fs::read(&paths.md) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BuildCheck::Missing),
        Err(e) => return Err(format!("could not read plan {}: {e}", paths.md.display())),
    };
    let text =
        String::from_utf8(bytes.clone()).map_err(|e| format!("plan {} is not valid UTF-8: {e}", paths.md.display()))?;
    let digest = sha256_hex(&bytes);
    let (mut meta, edited) = read_meta_unlocked(paths, &digest)?;
    if edited || !paths.meta.exists() {
        follow_edit(paths, &mut meta, &text, repo)?;
    }
    if shown_digest != Some(digest.as_str()) {
        return Ok(BuildCheck::NeedsReview { text, digest });
    }
    let changed = changed_files(&meta, repo);
    let now: Vec<_> = changed.iter().map(|rel| (rel, digest_repo_file(repo, rel))).collect();
    let seen = sha256_hex(serde_json::json!([meta.state, now]).to_string().as_bytes());
    if confirmed != Some(seen.as_str()) {
        if let PlanStatus::Approved {
            digest: approved_digest,
            by_session: owner,
            ..
        } = &meta.state
            && approved_digest == &digest
        {
            let by = owner.clone();
            return Ok(BuildCheck::AlreadyApproved {
                by,
                changed,
                digest,
                seen,
            });
        }
        if !changed.is_empty() {
            return Ok(BuildCheck::ProjectChanged {
                changed,
                text,
                digest,
                seen,
            });
        }
    }
    meta.state = PlanStatus::Approved {
        digest: digest.clone(),
        by_session: by_session.to_string(),
        approved_at: unix_now(),
    };
    meta.digest = digest.clone();
    let meta_bytes = serde_json::to_vec_pretty(&meta).map_err(|e| e.to_string())?;
    state_file::replace(&paths.meta, &meta_bytes)
        .map_err(|e| format!("could not save plan approval {}: {e}", paths.meta.display()))?;
    Ok(BuildCheck::Approved { text, digest })
}

/// Reverts an approval back to `Draft` if launching the build turn failed before dispatch.
pub fn unapprove(paths: &PlanPaths, digest: &str, by_session: &str) {
    let Ok(_lock) = state_file::lock(&paths.meta) else {
        return;
    };
    let Ok(bytes) = fs::read(&paths.md) else { return };
    let actual = sha256_hex(&bytes);
    let Ok((mut meta, _)) = read_meta_unlocked(paths, &actual) else {
        return;
    };
    let matches = matches!(
        &meta.state,
        PlanStatus::Approved {
            digest: d,
            by_session: owner,
            ..
        } if d == digest && owner == by_session
    );
    if matches {
        meta.state = PlanStatus::Draft;
        if let Ok(meta_bytes) = serde_json::to_vec_pretty(&meta) {
            let _ = state_file::replace(&paths.meta, &meta_bytes);
        }
    }
}

/// Copies the plan of one conversation's folder to the folder of the conversation that goes on from it. With
/// `as_draft` its approval stays behind. A folder without a plan, or that already has one, is left as it is.
pub fn carry(from: &PlanPaths, to: &PlanPaths, as_draft: bool) -> Result<(), String> {
    if from == to || to.md.exists() {
        return Ok(());
    }
    let Some(mut plan) = load_plan(from)? else {
        return Ok(());
    };
    if as_draft {
        plan.meta.state = PlanStatus::Draft;
    }
    let meta = serde_json::to_vec_pretty(&plan.meta).map_err(|e| e.to_string())?;
    // the approval first: a plan without it is a draft, never the other way round
    state_file::replace(&to.meta, &meta).map_err(|e| format!("{}: {e}", to.meta.display()))?;
    state_file::replace(&to.md, plan.text.as_bytes()).map_err(|e| format!("{}: {e}", to.md.display()))
}

/// Removes the open plan and its approval metadata.
pub fn drop_plan(paths: &PlanPaths) -> Result<bool, String> {
    let _lock =
        state_file::lock(&paths.meta).map_err(|e| format!("could not lock plan {}: {e}", paths.meta.display()))?;
    let mut existed = false;
    for path in [&paths.md, &paths.meta] {
        match fs::remove_file(path) {
            Ok(()) => existed = true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("could not remove {}: {e}", path.display())),
        }
    }
    Ok(existed)
}

/// Prompt sent to a read-only `/plan` turn (or revision turn when `existing` is present).
pub fn planning_prompt(request: &str, existing: Option<&str>) -> String {
    match existing {
        None => format!(
            "Write a clear implementation plan for the request below. This turn is read-only: inspect files if \
             needed, change nothing, and ask clarifying questions only if a missing decision materially changes \
             the plan.\n\n\
             Output the plan in Markdown with these exact headings:\n\
             ## Goal\n\
             ## Files\n\
             (one repo-relative path per bullet, in backticks, e.g. `- `src/main.rs` — reason`)\n\
             ## Steps\n\
             ## Risks\n\
             ## How it will be checked\n\n\
             Request:\n{request}"
        ),
        Some(current) => format!(
            "Revise the existing plan below according to the owner's feedback. This turn is read-only: change no \
             project files. Output the COMPLETE updated plan in Markdown keeping these exact headings: \
             ## Goal, ## Files, ## Steps, ## Risks, ## How it will be checked.\n\n\
             Current plan:\n{current}\n\n\
             Requested changes:\n{request}"
        ),
    }
}

/// Prompt sent to the build turn, including the approved plan text verbatim.
pub fn build_prompt(approved_text: &str) -> String {
    format!(
        "Implement the approved plan below verbatim. `ringo check` decides whether it is done, not the plan's \
         own checklist.\n\n\
         {approved_text}"
    )
}

/// Formats a short human-readable summary of a plan's state for `/plan`.
pub fn format_state(plan: &LoadedPlan) -> String {
    let short_digest = &plan.meta.digest[..plan.meta.digest.len().min(12)];
    let author = plan
        .meta
        .author
        .as_deref()
        .map(|a| format!(" · by {a}"))
        .unwrap_or_default();
    let status = match &plan.meta.state {
        PlanStatus::Draft if plan.edited_since_meta => "draft (edited since last shown/approved)",
        PlanStatus::Draft => "draft",
        PlanStatus::Approved { .. } => "approved",
    };
    format!("plan [{status}] · sha256:{short_digest}{author}")
}

/// Splits an editor command string into argv tokens, respecting single/double quotes and escapes.
fn split_editor_command(raw: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some('\'') if c == '\'' => quote = None,
            Some('\'') => {
                cur.push(c);
                in_token = true;
            }
            Some('"') if c == '"' => quote = None,
            Some('"') if c == '\\' => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
                in_token = true;
            }
            Some('"') => {
                cur.push(c);
                in_token = true;
            }
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                in_token = true;
            }
            None if c == '\\' => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                    in_token = true;
                }
            }
            None if c.is_whitespace() => {
                if in_token {
                    args.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            None => {
                cur.push(c);
                in_token = true;
            }
            _ => unreachable!(),
        }
    }
    if in_token {
        args.push(cur);
    }
    args
}

/// Returns the owner's editor command (`$VISUAL`, `$EDITOR`, or platform default).
pub fn editor_command() -> Vec<String> {
    let raw = std::env::var("VISUAL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("EDITOR").ok().filter(|s| !s.trim().is_empty()))
        .unwrap_or_else(|| if cfg!(windows) { "notepad" } else { "vi" }.into());
    let parts = split_editor_command(&raw);
    if parts.is_empty() {
        vec![if cfg!(windows) { "notepad" } else { "vi" }.into()]
    } else {
        parts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ringo-plan-test-{name}-{}", crate::task::request_id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn plan_approval_tracks_digest_drift_and_two_shells() {
        let root = temp_dir("flow");
        let repo = root.join("repo");
        let state = root.join("state");
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::write(repo.join("src/app.rs"), "fn main() {}\n").unwrap();
        let paths = PlanPaths::in_dir(&state);

        let text = "## Goal\nBuild it\n\n## Files\n- `src/app.rs` — main\n\n## Steps\n1. Do it\n\n## Risks\nNone\n\n## How it will be checked\n`cargo test`\n";
        let saved = save_plan(&paths, &repo, text, "claude", None).unwrap();
        let digest = saved.meta.digest.clone();

        // Read mode refuses and starts nothing.
        assert_eq!(
            check_and_approve(&paths, &repo, Mode::Read, Some(&digest), "shell-a", None).unwrap(),
            BuildCheck::ReadMode
        );

        // Unshown or edited digest forces review again.
        assert!(matches!(
            check_and_approve(&paths, &repo, Mode::Ask, None, "shell-a", None).unwrap(),
            BuildCheck::NeedsReview { .. }
        ));
        fs::write(&paths.md, format!("{text}\nextra line\n")).unwrap();
        assert!(matches!(
            check_and_approve(&paths, &repo, Mode::Ask, Some(&digest), "shell-a", None).unwrap(),
            BuildCheck::NeedsReview { .. }
        ));

        // Restore text, then modify project file to trigger drift warning.
        fs::write(&paths.md, text).unwrap();
        fs::write(repo.join("src/app.rs"), "fn main() { println!(\"changed\"); }\n").unwrap();
        let ask = |shell: &str, yes: Option<&str>| {
            check_and_approve(&paths, &repo, Mode::Ask, Some(&digest), shell, yes).unwrap()
        };
        let drifted = || match ask("shell-a", None) {
            BuildCheck::ProjectChanged { changed, seen, .. } => {
                assert_eq!(changed, vec!["src/app.rs"]);
                seen
            }
            other => panic!("expected ProjectChanged, got {other:?}"),
        };
        // A yes is to the files as they were shown: when one changed again under the question, it is asked anew.
        let stale = drifted();
        fs::write(repo.join("src/app.rs"), "fn main() { panic!() }\n").unwrap();
        assert!(matches!(
            ask("shell-a", Some(&stale)),
            BuildCheck::ProjectChanged { .. }
        ));
        let seen = drifted();

        // Confirming drift approves atomically for shell-a; shell-b is told so, and asked before it builds again, as is
        // a yes given before that approval.
        assert!(matches!(ask("shell-a", Some(&seen)), BuildCheck::Approved { .. }));
        let again = |yes: Option<&str>| match ask("shell-b", yes) {
            BuildCheck::AlreadyApproved { by, changed, seen, .. } => {
                assert_eq!((by.as_str(), changed), ("shell-a", vec!["src/app.rs".to_string()]));
                seen
            }
            other => panic!("expected AlreadyApproved, got {other:?}"),
        };
        let seen = again(Some(&seen));
        assert_eq!(seen, again(None));
        assert!(matches!(ask("shell-b", Some(&seen)), BuildCheck::Approved { .. }));

        // Reverting approval on launch failure allows retrying.
        unapprove(&paths, &digest, "shell-b");
        assert!(matches!(ask("shell-b", Some(&drifted())), BuildCheck::Approved { .. }));

        // The conversation that goes on from this one has the plan too; a fork has it unapproved.
        let (next, fork) = (root.join("next"), root.join("fork"));
        fs::create_dir_all(&next).unwrap();
        fs::create_dir_all(&fork).unwrap();
        carry(&paths, &PlanPaths::in_dir(&next), false).unwrap();
        carry(&paths, &PlanPaths::in_dir(&fork), true).unwrap();
        let state_of = |dir: &Path| load_plan(&PlanPaths::in_dir(dir)).unwrap().unwrap();
        assert_eq!(state_of(&next), load_plan(&paths).unwrap().unwrap());
        assert!(matches!(state_of(&next).meta.state, PlanStatus::Approved { .. }));
        assert_eq!(
            (state_of(&fork).text.as_str(), state_of(&fork).meta.state),
            (text, PlanStatus::Draft)
        );

        // An agent's plan never goes over one that was not there when it began, or that changed since.
        assert!(save_plan(&paths, &repo, "other", "codex", None).is_err());
        assert!(save_plan(&paths, &repo, "other", "codex", Some("0000")).is_err());
        assert_eq!(load_plan(&paths).unwrap().unwrap().text, text);

        assert!(drop_plan(&paths).unwrap());
        assert!(load_plan(&paths).unwrap().is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn extract_plan_files_rejects_path_escape() {
        let root = temp_dir("escape");
        let text = "## Files\n- `../outside.rs`\n- `/etc/passwd`\n- `src/ok.rs` — fine\n";
        let got = extract_plan_files(text, &root);
        assert_eq!(got, BTreeSet::from(["src/ok.rs".to_string()]));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn split_editor_command_keeps_quoted_spaces() {
        assert_eq!(
            split_editor_command(r#""/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code" --wait"#),
            vec![
                "/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code",
                "--wait"
            ]
        );
        assert_eq!(
            split_editor_command("nvim -u 'my init.lua'"),
            vec!["nvim", "-u", "my init.lua"]
        );
    }

    /// An owner's edit names other files: those are what a build is held to, from when the owner was shown it.
    #[test]
    fn an_edited_plan_is_held_to_the_files_it_names_now() {
        let root = temp_dir("edited");
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();
        for name in ["a.rs", "b.rs", "Makefile", ".gitignore"] {
            fs::write(repo.join(name), name).unwrap();
        }
        let paths = PlanPaths::in_dir(&root);
        save_plan(&paths, &repo, "## Files\n- `a.rs`\n- `Makefile`\n", "claude", None).unwrap();
        fs::write(
            &paths.md,
            "## Files\n- `b.rs`\n- `Makefile`\n- `.gitignore`\n- Makefile\n- none\n",
        )
        .unwrap();
        fs::write(repo.join("Makefile"), "changed before it was shown").unwrap();
        let shown = show_plan(&paths, &repo).unwrap().unwrap();
        assert_eq!(
            shown.meta.file_digests.keys().collect::<Vec<_>>(),
            [".gitignore", "Makefile", "b.rs"]
        );
        fs::write(repo.join("a.rs"), "no longer named").unwrap();
        fs::write(repo.join("b.rs"), "changed after").unwrap();
        let digest = Some(shown.meta.digest.as_str());
        match check_and_approve(&paths, &repo, Mode::Ask, digest, "s", None).unwrap() {
            BuildCheck::ProjectChanged { changed, .. } => assert_eq!(changed, ["Makefile", "b.rs"]),
            other => panic!("{other:?}"),
        }
        let _ = fs::remove_dir_all(&root);
    }
}
