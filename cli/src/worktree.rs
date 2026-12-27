//! Ephemeral HTN git worktrees, checks-file tamper detection, staging merge, and atomic undo.

use crate::blackboard_lock::{self, LockGuard};
use crate::task::{MergeUndoReceipt, WorktreeRef};
use crate::verify_gate::GateVerdict;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;

#[derive(Default, Serialize, Deserialize)]
struct Registry {
    active: Vec<WorktreeRef>,
    retired: Vec<WorktreeRef>,
}

#[derive(Serialize, Deserialize)]
struct Recovery {
    branch: String,
    receipt: MergeUndoReceipt,
}
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeVerdict {
    pub verdict: GateVerdict,
    pub reason: String,
}

#[derive(Debug)]
pub struct WorktreeManager {
    repo: PathBuf,
    task_dir: PathBuf,
}

impl WorktreeManager {
    pub fn new(repo: &Path, task_dir: &Path) -> Result<Self, String> {
        let repo = git_fs_path(&repo.canonicalize().map_err(|e| format!("{}: {e}", repo.display()))?);
        // Git runs with `-C repo`, so a relative task directory would resolve under the repository.
        let task_dir = std::path::absolute(task_dir).map_err(|e| format!("{}: {e}", task_dir.display()))?;
        let task_dir = task_dir.as_path();
        for path in [
            task_dir.to_path_buf(),
            task_dir.join("htn"),
            task_dir.join("htn/worktrees"),
        ] {
            if path.is_symlink() {
                return Err("symlink in worktree root".into());
            }
            fs::create_dir_all(path).map_err(|e| e.to_string())?;
        }
        let task_dir = git_fs_path(
            &task_dir
                .canonicalize()
                .map_err(|e| format!("{}: {e}", task_dir.display()))?,
        );
        Ok(Self { repo, task_dir })
    }

    pub fn task_dir(&self) -> &Path {
        &self.task_dir
    }

    pub fn worktrees_dir(&self) -> PathBuf {
        self.task_dir.join("htn").join("worktrees")
    }

    pub fn list_active(&self) -> Result<Vec<WorktreeRef>, String> {
        Ok(self.registry()?.active)
    }

    pub fn create(&self, node_id: &str) -> Result<WorktreeRef, String> {
        let _lock = self.lock()?;
        let dest = self.node_path(node_id)?;
        let mut state = self.registry()?;
        if state.active.iter().chain(&state.retired).any(|r| r.node_id == node_id) {
            return Err("node already registered".into());
        }
        if dest.exists() {
            return Err(format!("worktree {node_id} already exists"));
        }
        let base = git_stdout(&self.repo, &["rev-parse", "HEAD"])?;
        git(
            &self.repo,
            &[
                "worktree",
                "add",
                "--detach",
                dest.to_str().ok_or("worktree path is not utf-8")?,
                &base,
            ],
        )?;
        let record = WorktreeRef {
            node_id: node_id.into(),
            path: dest,
            base_sha: base,
        };
        state.active.push(record.clone());
        self.save("worktrees.json", &state)?;
        Ok(record)
    }

    pub fn owner_status_clean(&self) -> Result<bool, String> {
        clean(&self.repo)
    }

    /// A worktree that edits `.ringo/checks.json` without owner trust is blocked.
    pub fn check_tamper(&self, node_id: &str, trust_checks: bool) -> Result<WorktreeVerdict, String> {
        let _lock = self.lock()?;
        let record = self.active(node_id)?;
        let (changed, added) = std::thread::scope(|s| {
            let changed = s.spawn(|| {
                git_bytes(
                    &record.path,
                    &[
                        "--no-optional-locks",
                        "diff",
                        "--name-only",
                        &record.base_sha,
                        "--",
                        ".ringo/checks.json",
                    ],
                )
            });
            let added = s.spawn(|| git_bytes(&record.path, &["ls-files", "--others", "--", ".ringo/checks.json"]));
            (
                changed.join().unwrap_or_else(|_| Err("diff worker panicked".into())),
                added.join().unwrap_or_else(|_| Err("ls-files worker panicked".into())),
            )
        });
        let changed = changed?;
        let added = added?;
        if !trust_checks && (!changed.is_empty() || !added.is_empty()) {
            return Ok(WorktreeVerdict {
                verdict: GateVerdict::Blocked,
                reason: ".ringo/checks.json changed without --trust-checks".into(),
            });
        }
        Ok(WorktreeVerdict {
            verdict: GateVerdict::Passed,
            reason: "checks file unchanged or trusted".into(),
        })
    }

    /// Explicitly release a worker. Missing metadata alone never proves abandonment.
    pub fn retire(&self, node_id: &str) -> Result<(), String> {
        let _lock = self.lock()?;
        let mut state = self.registry()?;
        let index = state
            .active
            .iter()
            .position(|r| r.node_id == node_id)
            .ok_or("unknown node")?;
        state.retired.push(state.active.remove(index));
        self.save("worktrees.json", &state)
    }

    pub fn prune_orphans(&self) -> Result<usize, String> {
        let _lock = self.lock()?;
        let mut state = self.registry()?;
        if state.retired.is_empty() {
            return Ok(0);
        }
        let repo_common = self.repo_common_dir()?;
        let mut removed = 0;
        for record in state.retired.clone() {
            if self.validate_with(&record, &repo_common).is_err()
                || !git_bytes(
                    &record.path,
                    &["status", "--porcelain", "--ignored", "--untracked-files=all"],
                )?
                .is_empty()
                || git(&record.path, &["symbolic-ref", "-q", "HEAD"]).is_ok()
            {
                continue;
            }
            let head = git_stdout(&record.path, &["rev-parse", "HEAD"])?;
            if git(&self.repo, &["merge-base", "--is-ancestor", &head, "HEAD"]).is_err() {
                continue;
            }
            git(
                &self.repo,
                &["worktree", "remove", record.path.to_str().ok_or("invalid path")?],
            )?;
            state.retired.retain(|r| r.node_id != record.node_id);
            self.save("worktrees.json", &state)?;
            removed += 1;
        }
        Ok(removed)
    }

    pub fn commit_all(&self, node_id: &str, message: &str) -> Result<String, String> {
        let _lock = self.lock()?;
        let wt = self.active(node_id)?.path;
        git(&wt, &["add", "-A"])?;
        git(&wt, &["commit", "-m", message, "--allow-empty"])?;
        git_stdout(&wt, &["rev-parse", "HEAD"])
    }

    /// Build merge objects without checking out anything. Conflicts leave the owner untouched.
    pub fn merge_verified(&self, node_ids: &[&str]) -> Result<MergeUndoReceipt, String> {
        self.merge_verified_inner(node_ids, None)
    }

    /// Like [`Self::merge_verified`], but refuses a worker whose HEAD is not the commit that passed
    /// verification. The check runs under the ordered locks, right before that commit is merged.
    pub fn merge_verified_commits(
        &self,
        node_ids: &[&str],
        expected: &std::collections::BTreeMap<String, String>,
    ) -> Result<MergeUndoReceipt, String> {
        self.merge_verified_inner(node_ids, Some(expected))
    }

    fn merge_verified_inner(
        &self,
        node_ids: &[&str],
        expected: Option<&std::collections::BTreeMap<String, String>>,
    ) -> Result<MergeUndoReceipt, String> {
        let _locks = blackboard_lock::acquire_ordered(&self.task_dir).map_err(|e| e.to_string())?;
        let (branch, pre) = self.owner()?;
        if node_ids.is_empty() {
            return Err("no nodes".into());
        }
        let registry = self.registry()?;
        let repo_common = self.repo_common_dir()?;
        let mut trusted_checks: Option<HashSet<String>> = None;
        let mut tip = pre.clone();
        for id in node_ids {
            let record = registry
                .active
                .iter()
                .find(|r| r.node_id == *id)
                .ok_or("unknown worker")?;
            self.validate_with(record, &repo_common)?;
            if record.base_sha != pre || !clean(&record.path)? {
                return Err("stale or dirty worker".into());
            }
            let sha = git_stdout(&record.path, &["rev-parse", "HEAD"])?;
            if expected.is_some_and(|commits| commits.get(*id) != Some(&sha)) {
                return Err(format!("{id} changed after verification"));
            }
            let trusted = match &trusted_checks {
                Some(set) => set,
                None => trusted_checks.insert(self.trusted_checks_set()?),
            };
            if !trusted.contains(*id) {
                git(&self.repo, &["diff", "--quiet", &pre, &sha, "--", ".ringo/checks.json"])?;
            }
            git(&self.repo, &["merge-base", "--is-ancestor", &pre, &sha])?;
            let tree = git_stdout(&self.repo, &["merge-tree", "--write-tree", &tip, &sha])?;
            tip = git_stdout(
                &self.repo,
                &[
                    "commit-tree",
                    &tree,
                    "-p",
                    &tip,
                    "-p",
                    &sha,
                    "-m",
                    &format!("merge {id}"),
                ],
            )?;
        }
        if self.owner()? != (branch.clone(), pre.clone()) {
            return Err("owner changed during merge".into());
        }
        let receipt = MergeUndoReceipt {
            pre_merge_head_sha: pre,
            merge_commit_sha: tip,
        };
        self.save(
            "merge.json",
            &Recovery {
                branch,
                receipt: receipt.clone(),
            },
        )?;
        git(
            &self.repo,
            &["merge", "--ff-only", "--no-overwrite-ignore", &receipt.merge_commit_sha],
        )?;
        Ok(receipt)
    }

    fn owner(&self) -> Result<(String, String), String> {
        if !self.owner_status_clean()? {
            return Err("owner has local changes".into());
        }
        Ok((
            git_stdout(&self.repo, &["symbolic-ref", "HEAD"])?,
            git_stdout(&self.repo, &["rev-parse", "HEAD"])?,
        ))
    }

    pub fn undo_last_merge(&self, receipt: &MergeUndoReceipt) -> Result<(), String> {
        let _locks = blackboard_lock::acquire_ordered(&self.task_dir).map_err(|e| e.to_string())?;
        let path = self.task_dir.join("htn/merge.json");
        let saved: Recovery =
            serde_json::from_slice(&fs::read(&path).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        if saved.receipt != *receipt || self.owner()? != (saved.branch, receipt.merge_commit_sha.clone()) {
            return Err("stale merge receipt".into());
        }
        git(&self.repo, &["reset", "--keep", &receipt.pre_merge_head_sha])?;
        fs::remove_file(path).map_err(|e| e.to_string())
    }

    pub fn list_worktrees(&self) -> Result<String, String> {
        git_stdout(&self.repo, &["worktree", "list"])
    }

    fn lock(&self) -> Result<LockGuard, String> {
        blackboard_lock::acquire_worktree_lock(&self.task_dir).map_err(|e| e.to_string())
    }

    fn node_path(&self, id: &str) -> Result<PathBuf, String> {
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err("invalid worker id".into());
        }
        Ok(self.worktrees_dir().join(id))
    }
    fn repo_common_dir(&self) -> Result<PathBuf, String> {
        Ok(git_fs_path(Path::new(&git_stdout(
            &self.repo,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?)))
    }

    fn validate(&self, record: &WorktreeRef) -> Result<(), String> {
        if record.path != self.node_path(&record.node_id)?
            || record.path.is_symlink()
            || !record.path.join(".git").is_file()
        {
            return Err("worker outside registered repository".into());
        }
        let repo_common = self.repo_common_dir()?;
        if git_fs_path(Path::new(&git_stdout(
            &record.path,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?)) != repo_common
        {
            return Err("worker outside registered repository".into());
        }
        Ok(())
    }

    fn validate_with(&self, record: &WorktreeRef, repo_common: &Path) -> Result<(), String> {
        if record.path != self.node_path(&record.node_id)?
            || record.path.is_symlink()
            || !record.path.join(".git").is_file()
            || git_fs_path(Path::new(&git_stdout(
                &record.path,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )?)) != repo_common
        {
            return Err("worker outside registered repository".into());
        }
        Ok(())
    }
    pub fn record(&self, id: &str) -> Result<WorktreeRef, String> {
        self.active(id)
    }

    fn active(&self, id: &str) -> Result<WorktreeRef, String> {
        let record = self
            .registry()?
            .active
            .into_iter()
            .find(|r| r.node_id == id)
            .ok_or("unknown worker")?;
        self.validate(&record)?;
        Ok(record)
    }
    fn trusted_checks_set(&self) -> Result<HashSet<String>, String> {
        match fs::read(self.task_dir.join("htn/verified.json")) {
            Ok(bytes) => {
                let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
                Ok(value
                    .get("trusted_checks")
                    .and_then(|v| v.as_array())
                    .map(|ids| {
                        ids.iter()
                            .filter_map(|item| item.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HashSet::new()),
            Err(e) => Err(e.to_string()),
        }
    }

    fn registry(&self) -> Result<Registry, String> {
        match fs::read(self.task_dir.join("htn/worktrees.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| e.to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Registry::default()),
            Err(e) => Err(e.to_string()),
        }
    }
    fn save(&self, name: &str, value: &impl Serialize) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
        crate::task::write_json_atomic(&self.task_dir.join("htn"), name, &bytes).map_err(|e| e.to_string())
    }
}

fn clean(repo: &Path) -> Result<bool, String> {
    Ok(git_bytes(repo, &["status", "--porcelain", "--untracked-files=all"])?.is_empty())
}

fn git(repo: &Path, args: &[&str]) -> Result<(), String> {
    git_bytes(repo, args).map(|_| ())
}

fn git_stdout(repo: &Path, args: &[&str]) -> Result<String, String> {
    let bytes = git_bytes(repo, args)?;
    Ok(String::from_utf8_lossy(&bytes).trim().to_string())
}

fn git_fs_path(path: &Path) -> PathBuf {
    match path.to_str() {
        Some(text) => PathBuf::from(crate::snapshot::git_path_text(text).as_ref()),
        None => path.to_path_buf(),
    }
}

fn git_bytes(repo: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(git_fs_path(repo))
        .args(["-c", "commit.gpgsign=false"]);
    for arg in args {
        cmd.arg(&*crate::snapshot::git_path_text(arg));
    }
    let out = cmd
        .env("GIT_AUTHOR_NAME", "ringo")
        .env("GIT_AUTHOR_EMAIL", "ringo@example.invalid")
        .env("GIT_COMMITTER_NAME", "ringo")
        .env("GIT_COMMITTER_EMAIL", "ringo@example.invalid")
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}
