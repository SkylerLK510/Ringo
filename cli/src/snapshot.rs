//! Git snapshot and `/undo` storage abstraction (SRP + LSP + DIP).
//!
//! Previously, `Session` held raw `index: Option<PathBuf>`, `store: Option<PathBuf>`, and
//! `no_undo: Option<String>` fields and branched on `self.store.is_some()` / `match &self.store`
//! across snapshot, commit, diff, undo, and review operations.
//!
//! [`SnapshotStore`] unifies the three storage strategies behind one substitutable contract:
//! - [`GitRepoSnapshotStore`]: inside a git project, staging via a private `GIT_INDEX_FILE`
//! - [`BareUndoSnapshotStore`]: outside a git project, using Ringo's per-folder bare git store
//! - [`DisabledSnapshotStore`]: when `/undo` is disabled (home folder, nested git repo, or too large)

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;

/// What Ringo's undo store ignores, past the folder's own `.gitignore` files: tools' caches and installed packages.
pub(crate) const STORE_IGNORES: &[&str] = &[
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    "*.pyc",
    ".DS_Store",
    ".gradle",
];

/// The most a folder outside git may hold for Ringo's undo store, past what it ignores: each turn's start and end
/// hash every new or changed file in it.
pub(crate) const STORE_FILES: u64 = 5_000;
pub(crate) const STORE_BYTES: u64 = 200 << 20;

/// Git for Windows rejects verbatim prefixes in worktree destinations and patch filenames. Preserve the
/// absolute drive/UNC path, and translate only filesystem arguments at the Git boundary (never file content).
pub(crate) fn git_path_text(path: &str) -> std::borrow::Cow<'_, str> {
    if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        return std::borrow::Cow::Owned(format!(r"\\{unc}"));
    }
    if let Some(drive) = path.strip_prefix(r"\\?\") {
        let bytes = drive.as_bytes();
        if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\' {
            return std::borrow::Cow::Borrowed(drive);
        }
    }
    std::borrow::Cow::Borrowed(path)
}

/// A path given to git as `--git-dir`, `--work-tree` or its index. On Windows the store and the folder come from
/// `resolved`, which gives verbatim (`\\?\`) paths, and Git for Windows takes `--git-dir \\?\C:\...` for "not a git
/// repository".
fn git_path_arg(path: &Path) -> std::ffi::OsString {
    match path.to_str() {
        Some(text) if cfg!(windows) => git_path_text(text).into_owned().into(),
        _ => path.as_os_str().to_owned(),
    }
}

/// The git command's stdout exactly as written (a patch must stay byte-for-byte intact).
pub(crate) fn run_git(mut cmd: Command, args: &[&str]) -> Result<Vec<u8>, String> {
    for (index, arg) in args.iter().enumerate() {
        let path_argument = (index == 3
            && (args.starts_with(&["worktree", "add", "--detach"])
                || args.starts_with(&["worktree", "remove", "--force"])))
            || (args.first() == Some(&"apply") && index > 0 && index + 1 == args.len());
        if cfg!(windows) && path_argument {
            cmd.arg(&*git_path_text(arg));
        } else {
            cmd.arg(arg);
        }
    }
    let out = cmd.output().map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

pub(crate) fn trimmed(out: Vec<u8>) -> String {
    String::from_utf8_lossy(&out).trim_end().to_string()
}

pub(crate) fn git_in(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir);
    cmd
}

pub(crate) fn git_raw(dir: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    run_git(git_in(dir), args)
}

/// git's stdout as a trimmed value (an id, a path, a status).
pub(crate) fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    git_raw(dir, args).map(trimmed)
}

/// `git` with a private index file in place of the repository's own.
pub(crate) fn git_index(dir: &Path, index: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = git_in(dir);
    cmd.env("GIT_INDEX_FILE", git_path_arg(index));
    run_git(cmd, args).map(trimmed)
}

/// Ok when `dir` suits the undo store: at most `files` files and `bytes` bytes, not counting what the store ignores,
/// and no git project inside it (git would keep only a link to its commit, not the files a turn edits there). Stops
/// at the first limit it passes; symlinks are not followed.
pub(crate) fn fits_store(dir: &Path, files: u64, bytes: u64) -> Result<(), String> {
    let ignored = |name: &str| {
        STORE_IGNORES.iter().any(|i| match i.strip_prefix('*') {
            Some(ext) => name.ends_with(ext),
            None => name == *i,
        })
    };
    let (mut seen, mut size, mut todo) = (0, 0, vec![dir.to_path_buf()]);
    while let Some(d) = todo.pop() {
        for entry in fs::read_dir(&d).into_iter().flatten().flatten() {
            let (Ok(kind), name) = (entry.file_type(), entry.file_name()) else {
                continue;
            };
            if name == ".git" {
                let inner = d.strip_prefix(dir).unwrap_or(&d).display().to_string();
                return Err(format!(
                    "{inner} is a git project of its own; start ringo in it, where /undo works"
                ));
            }
            if ignored(&name.to_string_lossy()) {
                continue;
            }
            if kind.is_dir() {
                todo.push(entry.path());
            } else if kind.is_file() {
                seen += 1;
                size += entry.metadata().map(|m| m.len()).unwrap_or(0);
                if seen > files || size > bytes {
                    return Err(format!(
                        "this folder holds more than {files} files or {} MB; run `git init` here once \
                                        to turn /undo on",
                        bytes >> 20
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Outside a git project, each turn's before and after for /undo live in a git store of Ringo's own, one for each
/// folder, under its state folder (`root`/undo); the folder itself gets no repository. Not for the home folder or
/// one holding it or Ringo's state, and not for a folder too big to hash at every turn.
pub(crate) fn undo_store(root: &Path, folder: &Path, home: &Path) -> Result<PathBuf, String> {
    if folder.parent().is_none() || (!home.as_os_str().is_empty() && home.starts_with(folder)) {
        return Err("Ringo keeps no /undo for your whole home folder; start ringo in the folder you work on".into());
    }
    let root = crate::resolved(root); // the store is used from the folder: a relative root would point elsewhere there
    if root.starts_with(folder) {
        return Err("Ringo's own state is inside this folder".into());
    }
    fits_store(folder, STORE_FILES, STORE_BYTES)?;
    let hash = folder
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
            (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
        }); // FNV-1a
    let store = root.join("undo").join(format!("{hash:016x}"));
    if !store.join("HEAD").is_file() {
        // Made beside it and renamed into place, so two sessions opening the folder at once never meet halfway.
        let new = store.with_extension(format!("new-{}-{:?}", std::process::id(), thread::current().id()));
        crate::private_dir(&new)?;
        git(&new, &["init", "--bare", "-q", "."])?;
        let ignores: String = STORE_IGNORES.iter().map(|i| format!("{i}\n")).collect();
        fs::write(new.join("info").join("exclude"), ignores).map_err(|e| e.to_string())?;
        fs::write(new.join("folder"), folder.as_os_str().as_encoded_bytes()).map_err(|e| e.to_string())?;
        if fs::rename(&new, &store).is_err() {
            let _ = fs::remove_dir_all(&new); // another session's store is there first
            if !store.join("HEAD").is_file() {
                return Err(format!("cannot make the undo store {}", store.display()));
            }
        }
    }
    Ok(store)
}

/// Polymorphic snapshot and `/undo` backend (LSP + DIP).
pub trait SnapshotStore: Send + Sync {
    /// Whether snapshots and `/undo` are active for this workspace.
    fn is_enabled(&self) -> bool;

    /// Human-readable reason `/undo` is unavailable when `!self.is_enabled()`.
    fn disabled_reason(&self) -> Option<&str> {
        None
    }

    /// Captures the workspace files as a git tree OID without touching the user's index, stash, or HEAD.
    fn snapshot(&self, index: &Path, reuse_index: bool) -> Result<String, String>;

    /// Builds a `git` command targeting this snapshot store and working tree.
    fn git_command(&self) -> Command;

    /// Runs a git command against this store and returns raw stdout bytes.
    fn run_git_raw(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        run_git(self.git_command(), args)
    }

    /// Runs a git command against this store with bytes piped to stdin.
    fn run_git_with_stdin(&self, args: &[&str], stdin: &[u8]) -> Result<Vec<u8>, String> {
        use std::io::Write;
        let mut cmd = self.git_command();
        cmd.args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| format!("git: {e}"))?;
        if let Some(mut pipe) = child.stdin.take() {
            let data = stdin.to_vec();
            std::thread::spawn(move || {
                let _ = pipe.write_all(&data);
            });
        }
        let out = child.wait_with_output().map_err(|e| format!("git: {e}"))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(out.stdout)
    }

    /// Runs a git command against this store and returns trimmed stdout text.
    fn run_git(&self, args: &[&str]) -> Result<String, String> {
        self.run_git_raw(args).map(trimmed)
    }

    /// Creates a detached commit object holding `tree` (optionally on `parent`).
    fn commit(&self, tree: &str, parent: Option<&str>, message: &str) -> Result<String, String> {
        let mut args = vec![
            "-c",
            "user.name=ringo",
            "-c",
            "user.email=ringo@localhost",
            "commit-tree",
            "--no-gpg-sign",
            tree,
            "-m",
            message,
        ];
        if let Some(parent) = parent {
            args.extend(["-p", parent]);
        }
        self.run_git(&args)
    }

    /// The git repository directory where review commits live (`store` for bare undo stores, `repo` otherwise).
    fn review_repo_dir(&self) -> PathBuf;
}

/// Snapshot store backed by the workspace's own git repository using a private `GIT_INDEX_FILE`.
#[derive(Debug, Clone)]
pub struct GitRepoSnapshotStore {
    repo: PathBuf,
    index: PathBuf,
}

impl GitRepoSnapshotStore {
    pub fn new(repo: PathBuf, index: PathBuf) -> Self {
        Self { repo, index }
    }
}

impl SnapshotStore for GitRepoSnapshotStore {
    fn is_enabled(&self) -> bool {
        true
    }

    fn snapshot(&self, index: &Path, reuse_index: bool) -> Result<String, String> {
        if !(reuse_index && index.is_file()) {
            match self.index.is_file() {
                true => fs::copy(&self.index, index)
                    .map(|_| ())
                    .map_err(|e| format!("{}: {e}", self.index.display()))?,
                false => {
                    let _ = fs::remove_file(index);
                } // a repository with nothing staged yet has no index
            }
        }
        git_index(&self.repo, index, &["add", "-A"])?;
        git_index(&self.repo, index, &["write-tree"])
    }

    fn git_command(&self) -> Command {
        git_in(&self.repo)
    }

    fn review_repo_dir(&self) -> PathBuf {
        self.repo.clone()
    }
}

/// Snapshot store backed by Ringo's private bare git store outside a git project.
#[derive(Debug, Clone)]
pub struct BareUndoSnapshotStore {
    repo: PathBuf,
    store: PathBuf,
}

impl BareUndoSnapshotStore {
    pub fn new(repo: PathBuf, store: PathBuf) -> Self {
        Self { repo, store }
    }
}

impl SnapshotStore for BareUndoSnapshotStore {
    fn is_enabled(&self) -> bool {
        true
    }

    fn snapshot(&self, _index: &Path, _reuse_index: bool) -> Result<String, String> {
        // The bare store keeps its own index: each file's stat stays in it, so only new or changed files are hashed.
        self.run_git(&["add", "-A"])?;
        self.run_git(&["write-tree"])
    }

    fn git_command(&self) -> Command {
        let mut cmd = Command::new("git");
        cmd.arg("--git-dir")
            .arg(git_path_arg(&self.store))
            .arg("--work-tree")
            .arg(git_path_arg(&self.repo))
            .current_dir(&self.repo);
        cmd
    }

    fn review_repo_dir(&self) -> PathBuf {
        self.store.clone()
    }
}

/// Null-object snapshot store when `/undo` is disabled for the workspace.
#[derive(Debug, Clone)]
pub struct DisabledSnapshotStore {
    repo: PathBuf,
    reason: String,
}

impl DisabledSnapshotStore {
    pub fn new(repo: PathBuf, reason: String) -> Self {
        Self { repo, reason }
    }
}

impl SnapshotStore for DisabledSnapshotStore {
    fn is_enabled(&self) -> bool {
        false
    }

    fn disabled_reason(&self) -> Option<&str> {
        Some(&self.reason)
    }

    fn snapshot(&self, _index: &Path, _reuse_index: bool) -> Result<String, String> {
        Err(format!("/undo is off here: {}", self.reason))
    }

    fn git_command(&self) -> Command {
        git_in(&self.repo)
    }

    fn review_repo_dir(&self) -> PathBuf {
        self.repo.clone()
    }
}

/// Snapshot store for a remote git repository (Docker, Podman, or SSH) executed via [`crate::runner::Runner`].
/// Uses a temporary remote index file so the remote user's git index, stash, and HEAD are never modified.
/// Non-git remote folders use [`DisabledSnapshotStore`] instead.
#[derive(Debug, Clone)]
pub struct RemoteGitSnapshotStore {
    runner: crate::runner::Runner,
    local_fallback: PathBuf,
}

impl RemoteGitSnapshotStore {
    pub fn new(runner: crate::runner::Runner, local_fallback: PathBuf) -> Self {
        Self { runner, local_fallback }
    }

    fn git_spec(&self, args: &[&str]) -> crate::runner::CommandSpec {
        crate::runner::CommandSpec::new("git")
            .args(args.iter().copied())
            .cwd(self.runner.target().root_str())
    }
}

impl SnapshotStore for RemoteGitSnapshotStore {
    fn is_enabled(&self) -> bool {
        true
    }

    fn snapshot(&self, _index: &Path, _reuse_index: bool) -> Result<String, String> {
        // Run in a single remote sh call: create a private temp index, copy HEAD/index, add -A, write-tree, clean up.
        let script = "set -e; \
            tmp=\"$(mktemp /tmp/ringo-idx.XXXXXX)\"; \
            trap 'rm -f \"$tmp\"' EXIT; \
            git_dir=\"$(git rev-parse --git-dir)\"; \
            if [ -f \"$git_dir/index\" ]; then cp \"$git_dir/index\" \"$tmp\"; else rm -f \"$tmp\"; fi; \
            GIT_INDEX_FILE=\"$tmp\" git add -A; \
            GIT_INDEX_FILE=\"$tmp\" git write-tree";
        let spec = crate::runner::CommandSpec::new("sh")
            .args(["-c", script])
            .cwd(self.runner.target().root_str());
        let out = self.runner.run_ok(&spec)?;
        Ok(trimmed(out))
    }

    fn git_command(&self) -> Command {
        git_in(&self.local_fallback)
    }

    fn run_git_raw(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        self.runner.run_ok(&self.git_spec(args))
    }

    fn run_git_with_stdin(&self, args: &[&str], stdin: &[u8]) -> Result<Vec<u8>, String> {
        self.runner.run_ok(&self.git_spec(args).stdin(stdin.to_vec()))
    }

    fn review_repo_dir(&self) -> PathBuf {
        self.local_fallback.clone()
    }
}

/// Constructs the appropriate [`SnapshotStore`] for a remote target.
/// Enables [`RemoteGitSnapshotStore`] when the remote folder is a git repo; disables `/undo` otherwise.
pub fn open_remote_snapshot_store(runner: crate::runner::Runner, local_repo: &Path) -> (Box<dyn SnapshotStore>, bool) {
    if runner.is_git_repo() {
        (
            Box::new(RemoteGitSnapshotStore::new(runner, local_repo.to_path_buf())),
            true,
        )
    } else {
        let label = runner.target().label();
        (
            Box::new(DisabledSnapshotStore::new(
                local_repo.to_path_buf(),
                format!("remote target `{label}` is not a git repository (run `git init` there to enable /undo)"),
            )),
            false,
        )
    }
}

/// Constructs the appropriate [`SnapshotStore`] for `repo` (git repo, bare undo store, or disabled).
pub fn open_snapshot_store(
    root: &Path,
    repo: &Path,
    home: &Path,
    git_index_path: Option<PathBuf>,
) -> Box<dyn SnapshotStore> {
    if let Some(index) = git_index_path {
        return Box::new(GitRepoSnapshotStore::new(repo.to_path_buf(), index));
    }
    match undo_store(root, repo, home) {
        Ok(store) => Box::new(BareUndoSnapshotStore::new(repo.to_path_buf(), store)),
        Err(reason) => Box::new(DisabledSnapshotStore::new(repo.to_path_buf(), reason)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_enabled_store_lsp_contract(store: &dyn SnapshotStore, work_dir: &Path, scratch_dir: &Path) {
        assert!(store.is_enabled());
        assert!(store.disabled_reason().is_none());

        fs::write(work_dir.join("hello.txt"), "v1\n").unwrap();
        let idx = scratch_dir.join("idx");
        let t1 = store.snapshot(&idx, false).unwrap();
        assert!(!t1.is_empty());

        let c1 = store.commit(&t1, None, "before").unwrap();
        fs::write(work_dir.join("hello.txt"), "v2\n").unwrap();
        let t2 = store.snapshot(&idx, true).unwrap();
        assert_ne!(t1, t2);
        let c2 = store.commit(&t2, Some(&c1), "after").unwrap();
        assert_ne!(c1, c2);

        let diff = store.run_git(&["diff", &t1, &t2]).unwrap();
        assert!(diff.contains("-v1"));
        assert!(diff.contains("+v2"));
    }

    #[test]
    fn lsp_git_repo_and_bare_undo_stores_satisfy_identical_contract() {
        let base = std::env::temp_dir().join(format!("ringo-snap-lsp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);

        // 1. GitRepoSnapshotStore
        let git_repo = base.join("git_repo");
        let git_scratch = base.join("git_scratch");
        fs::create_dir_all(&git_repo).unwrap();
        fs::create_dir_all(&git_scratch).unwrap();
        git(&git_repo, &["init", "-q"]).unwrap();
        let git_store = GitRepoSnapshotStore::new(git_repo.clone(), git_repo.join(".git/index"));
        assert_enabled_store_lsp_contract(&git_store, &git_repo, &git_scratch);

        // 2. BareUndoSnapshotStore
        let plain_dir = base.join("plain_dir");
        let bare_root = base.join("state");
        let bare_scratch = base.join("bare_scratch");
        fs::create_dir_all(&plain_dir).unwrap();
        fs::create_dir_all(&bare_root).unwrap();
        fs::create_dir_all(&bare_scratch).unwrap();
        let store_path = undo_store(&bare_root, &plain_dir, Path::new("")).unwrap();
        let bare_store = BareUndoSnapshotStore::new(plain_dir.clone(), store_path);
        assert_enabled_store_lsp_contract(&bare_store, &plain_dir, &bare_scratch);

        // 3. DisabledSnapshotStore
        let disabled = DisabledSnapshotStore::new(plain_dir.clone(), "too big".into());
        assert!(!disabled.is_enabled());
        assert_eq!(disabled.disabled_reason(), Some("too big"));
        assert!(disabled.snapshot(&bare_scratch.join("idx"), false).is_err());

        let _ = fs::remove_dir_all(&base);
    }
}
