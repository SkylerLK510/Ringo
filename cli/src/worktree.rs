//! Ephemeral HTN git worktrees, checks-file tamper detection, staging merge, and atomic undo.

use crate::blackboard_lock::{self, LockGuard};
use crate::task::{MergeUndoReceipt, WorktreeRef};
use crate::verify_gate::GateVerdict;
use std::fs;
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
        let repo = repo.canonicalize().map_err(|e| format!("{}: {e}", repo.display()))?;
        fs::create_dir_all(task_dir.join("htn").join("worktrees")).map_err(|e| e.to_string())?;
        Ok(Self {
            repo,
            task_dir: task_dir.to_path_buf(),
        })
    }

    pub fn worktrees_dir(&self) -> PathBuf {
        self.task_dir.join("htn").join("worktrees")
    }

    pub fn create(&self, node_id: &str) -> Result<WorktreeRef, String> {
        let _lock = self.lock()?;
        let dest = self.worktrees_dir().join(node_id);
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
                "HEAD",
            ],
        )?;
        let record = WorktreeRef {
            node_id: node_id.into(),
            path: dest,
            base_sha: base,
        };
        self.write_state_unlocked(&record)?;
        Ok(record)
    }

    pub fn owner_status_clean(&self) -> Result<bool, String> {
        let out = git_stdout(&self.repo, &["status", "--porcelain"])?;
        Ok(out.trim().is_empty())
    }

    /// A worktree that edits `.ringo/checks.json` without owner trust is blocked.
    pub fn check_tamper(&self, node_id: &str, trust_checks: bool) -> Result<WorktreeVerdict, String> {
        let wt = self.worktrees_dir().join(node_id);
        let current = wt.join(".ringo").join("checks.json");
        let base = git_stdout(&self.repo, &["rev-parse", "HEAD"])?;
        let original = git_bytes(&self.repo, &["show", &format!("{base}:.ringo/checks.json")]).unwrap_or_default();
        let now = fs::read(&current).unwrap_or_default();
        if now != original && !trust_checks {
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

    pub fn prune_orphans(&self) -> Result<usize, String> {
        let _lock = self.lock().ok();
        let listed = git_stdout(&self.repo, &["worktree", "list", "--porcelain"])?;
        let mut removed = 0;
        let mut current_path: Option<PathBuf> = None;
        for line in listed.lines() {
            if let Some(path) = line.strip_prefix("worktree ") {
                current_path = Some(PathBuf::from(path));
            }
            if line.is_empty() {
                current_path = None;
            }
            let Some(path) = current_path.as_ref() else {
                continue;
            };
            let listed = path.canonicalize().unwrap_or_else(|_| path.clone());
            if listed == self.repo {
                continue;
            }
            let root = self
                .worktrees_dir()
                .canonicalize()
                .unwrap_or_else(|_| self.worktrees_dir());
            if listed.starts_with(&root) {
                let _ = git(
                    &self.repo,
                    &["worktree", "remove", "--force", path.to_str().unwrap_or("")],
                );
                let _ = fs::remove_dir_all(path);
                removed += 1;
                current_path = None;
            }
        }
        let _ = git(&self.repo, &["worktree", "prune"]);
        if self.worktrees_dir().is_dir() {
            for entry in fs::read_dir(self.worktrees_dir()).map_err(|e| e.to_string())? {
                let entry = entry.map_err(|e| e.to_string())?;
                let path = entry.path();
                if path.is_dir() {
                    let _ = git(
                        &self.repo,
                        &["worktree", "remove", "--force", path.to_str().unwrap_or("")],
                    );
                    let _ = fs::remove_dir_all(&path);
                    removed += 1;
                }
            }
        }
        Ok(removed)
    }

    pub fn commit_all(&self, node_id: &str, message: &str) -> Result<String, String> {
        let wt = self.worktrees_dir().join(node_id);
        git(&wt, &["add", "-A"])?;
        git(&wt, &["commit", "-m", message, "--allow-empty"])?;
        git_stdout(&wt, &["rev-parse", "HEAD"])
    }

    /// Merges verified worktrees onto a staging branch, then fast-forwards the owner checkout.
    pub fn merge_verified(&self, node_ids: &[&str]) -> Result<MergeUndoReceipt, String> {
        let _locks = blackboard_lock::acquire_ordered(&self.task_dir).map_err(|e| e.to_string())?;
        let pre = git_stdout(&self.repo, &["rev-parse", "HEAD"])?;
        let staging = format!("ringo-htn-staging-{}", std::process::id());
        git(&self.repo, &["branch", "-f", &staging, "HEAD"])?;
        git(&self.repo, &["checkout", "--detach", &staging])?;
        for node_id in node_ids {
            let sha = git_stdout(&self.worktrees_dir().join(node_id), &["rev-parse", "HEAD"])?;
            git(
                &self.repo,
                &["merge", "--no-ff", "-m", &format!("merge {node_id}"), &sha],
            )?;
        }
        let merge_commit = git_stdout(&self.repo, &["rev-parse", "HEAD"])?;
        git(&self.repo, &["checkout", "-B", "main", &merge_commit])
            .or_else(|_| git(&self.repo, &["checkout", "--detach", &merge_commit]))?;
        Ok(MergeUndoReceipt {
            pre_merge_head_sha: pre,
            merge_commit_sha: merge_commit,
        })
    }

    pub fn undo_last_merge(&self, receipt: &MergeUndoReceipt) -> Result<(), String> {
        let _locks = blackboard_lock::acquire_ordered(&self.task_dir).map_err(|e| e.to_string())?;
        git(&self.repo, &["reset", "--hard", &receipt.pre_merge_head_sha])?;
        git(&self.repo, &["clean", "-fd"])?;
        Ok(())
    }

    pub fn list_worktrees(&self) -> Result<String, String> {
        git_stdout(&self.repo, &["worktree", "list"])
    }

    fn lock(&self) -> Result<LockGuard, String> {
        blackboard_lock::acquire_worktree_lock(&self.task_dir).map_err(|e| e.to_string())
    }

    fn write_state_unlocked(&self, record: &WorktreeRef) -> Result<(), String> {
        let path = self.task_dir.join("htn").join("worktrees.json");
        let mut rows: Vec<WorktreeRef> = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        rows.retain(|r| r.node_id != record.node_id);
        rows.push(record.clone());
        fs::write(&path, serde_json::to_vec_pretty(&rows).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
    }
}

fn git(repo: &Path, args: &[&str]) -> Result<(), String> {
    git_bytes(repo, args).map(|_| ())
}

fn git_stdout(repo: &Path, args: &[&str]) -> Result<String, String> {
    let bytes = git_bytes(repo, args)?;
    Ok(String::from_utf8_lossy(&bytes).trim().to_string())
}

fn git_bytes(repo: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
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
