//! Reading what changed without the session: a front end shows diffs while turns run, and a slow git must not hold
//! the turn's events or the owner's clicks.

use crate::copy_patch;
use crate::snapshot::{SnapshotStore, git_index, run_git};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const DIFF: [&str; 6] = [
    "diff",
    "--no-renames",
    "--no-ext-diff",
    "--no-textconv",
    "--no-color",
    "--binary",
];

/// Reads patches through private index files, so neither the owner's index nor an agent's own is touched or locked.
#[derive(Clone)]
pub struct ChangeReader {
    store: Arc<dyn SnapshotStore>,
    index: PathBuf,
    /// One reading of the folder at a time: git locks the index file it writes.
    one: Arc<Mutex<()>>,
}

impl ChangeReader {
    pub(crate) fn new(store: Arc<dyn SnapshotStore>, index: PathBuf) -> Self {
        Self {
            store,
            index,
            one: Arc::default(),
        }
    }

    /// Why the folder's changes cannot be read, when they cannot.
    pub fn unavailable(&self) -> Option<&str> {
        self.store.disabled_reason()
    }

    /// The folder's files as they are now, as a git tree.
    pub fn now(&self) -> Result<String, String> {
        let _one = self.one.lock().unwrap_or_else(|e| e.into_inner());
        self.store.snapshot(&self.index, true)
    }

    /// From one tree or commit to another, for `paths` only when there are any.
    pub fn between(&self, before: &str, after: &str, paths: &[String]) -> Result<Vec<u8>, String> {
        let mut cmd = self.store.git_command();
        cmd.args(["-c", "core.quotepath=false", "--literal-pathspecs"]);
        let mut args: Vec<&str> = DIFF.to_vec();
        args.extend([before, after, "--"]);
        args.extend(paths.iter().map(String::as_str));
        run_git(cmd, &args)
    }

    /// The last commit's tree, or the empty tree before the first commit. Fails outside a git project.
    pub fn last_commit(&self) -> Result<String, String> {
        self.store
            .run_git(&["rev-parse", "--verify", "--quiet", "HEAD^{tree}"])
            .or_else(|_| self.store.run_git(&["hash-object", "-t", "tree", "--stdin"]))
    }

    /// What an agent's copy at `worktree` changed since `base`, staged in an index of our own.
    pub fn copy(&self, worktree: &Path, base: &str) -> Result<Vec<u8>, String> {
        let index = self.index.with_extension(format!("copy-{}", crate::task::request_id()));
        let own = crate::git(
            worktree,
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        )?;
        if Path::new(&own).is_file() {
            std::fs::copy(&own, &index).map_err(|e| format!("{own}: {e}"))?;
        }
        let tree =
            git_index(worktree, &index, &["add", "-A"]).and_then(|_| git_index(worktree, &index, &["write-tree"]));
        let _ = std::fs::remove_file(&index);
        let tree = tree?;
        let mut args: Vec<&str> = DIFF.to_vec();
        args.extend([base, tree.as_str(), "--"]);
        copy_patch::git_literal_raw(worktree, &args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{GitRepoSnapshotStore, git};
    use std::fs;

    #[test]
    fn it_reads_new_files_and_leaves_the_owners_index_alone() {
        let base = std::env::temp_dir().join(format!("ringo-reader-{}", crate::task::request_id()));
        let repo = base.join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]).unwrap();
        fs::write(repo.join("a.txt"), "one\n").unwrap();
        let index = repo.join(".git/index");
        let reader = ChangeReader::new(
            Arc::new(GitRepoSnapshotStore::new(repo.clone(), index.clone())),
            base.join("changes.index"),
        );
        let before = reader.now().unwrap();
        fs::write(repo.join("a.txt"), "two\n").unwrap();
        fs::write(repo.join("b.txt"), "new\n").unwrap();
        let after = reader.now().unwrap();
        let all = String::from_utf8(reader.between(&before, &after, &[]).unwrap()).unwrap();
        assert!(all.contains("-one\n+two") && all.contains("b/b.txt"));
        let one = String::from_utf8(reader.between(&before, &after, &["b.txt".into()]).unwrap()).unwrap();
        assert!(!one.contains("a.txt") && one.contains("+new"));
        assert!(!index.exists(), "the owner's index is as it was");
        let copy = String::from_utf8(reader.copy(&repo, &before).unwrap()).unwrap();
        assert!(copy.contains("+two"));
        let whole = reader
            .last_commit()
            .and_then(|t| reader.between(&t, &after, &[]))
            .unwrap();
        assert!(!whole.is_empty(), "before the first commit everything is new");
        let _ = fs::remove_dir_all(&base);
    }
}
