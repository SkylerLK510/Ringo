//! Shared advisory locks for task blackboard state.
//!
//! Lock files use the same private-file rules as `task.rs`: `0o600`, `O_NOFOLLOW`, symlink rejection on the
//! directory, and Rust stdlib `File::lock()`. The global order is `task.lock` → `blackboard.lock` → `worktree.lock`.

use std::cell::RefCell;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

/// Rank of each lock in the deadlock-free global order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LockRank {
    Task = 1,
    Blackboard = 2,
    Worktree = 3,
}

impl LockRank {
    pub fn file_name(self) -> &'static str {
        match self {
            Self::Task => "task.lock",
            Self::Blackboard => "blackboard.lock",
            Self::Worktree => "worktree.lock",
        }
    }
}

thread_local! {
    static HELD: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn current_rank() -> u8 {
    HELD.with(|held| held.borrow().last().copied().unwrap_or(0))
}

/// Exclusive advisory lock. Dropping the guard releases it.
#[derive(Debug)]
pub struct LockGuard {
    file: File,
    rank: u8,
    path: PathBuf,
}

impl LockGuard {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
        if self.rank != 0 {
            HELD.with(|held| {
                let mut stack = held.borrow_mut();
                if stack.last().copied() == Some(self.rank) {
                    stack.pop();
                }
            });
        }
    }
}

/// Holds `task.lock`, then `blackboard.lock`, then `worktree.lock`.
#[derive(Debug)]
pub struct OrderedLocks {
    // Dropped in declaration order, so the highest rank is released first.
    pub worktree: LockGuard,
    pub blackboard: LockGuard,
    pub task: LockGuard,
}

fn reject_symlink_dir(dir: &Path) -> io::Result<()> {
    if fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is a symlink", dir.display()),
        ));
    }
    if !dir.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} is not a directory", dir.display()),
        ));
    }
    Ok(())
}

/// Opens `dir/name` with the private lock-file flags and takes an exclusive `File::lock()`.
pub fn acquire_lock(dir: &Path, name: &str) -> io::Result<LockGuard> {
    reject_symlink_dir(dir)?;
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid lock name"));
    }
    let rank = match name {
        "task.lock" => LockRank::Task as u8,
        "blackboard.lock" => LockRank::Blackboard as u8,
        "worktree.lock" => LockRank::Worktree as u8,
        _ => 0,
    };
    if rank != 0 {
        let current = current_rank();
        if current != 0 && rank <= current {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("lock order violation: cannot take {name} while rank {current} is held"),
            ));
        }
    }
    let path = dir.join(name);
    if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is a symlink", path.display()),
        ));
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(&path)?;
    file.lock()?;
    if rank != 0 {
        HELD.with(|held| held.borrow_mut().push(rank));
    }
    Ok(LockGuard { file, rank, path })
}

pub fn acquire_task_lock(dir: &Path) -> io::Result<LockGuard> {
    acquire_lock(dir, LockRank::Task.file_name())
}

pub fn acquire_blackboard_lock(dir: &Path) -> io::Result<LockGuard> {
    acquire_lock(dir, LockRank::Blackboard.file_name())
}

pub fn acquire_worktree_lock(dir: &Path) -> io::Result<LockGuard> {
    acquire_lock(dir, LockRank::Worktree.file_name())
}

/// Takes the three locks in the required order.
pub fn acquire_ordered(dir: &Path) -> io::Result<OrderedLocks> {
    let task = acquire_task_lock(dir)?;
    let blackboard = acquire_blackboard_lock(dir)?;
    let worktree = acquire_worktree_lock(dir)?;
    Ok(OrderedLocks {
        task,
        blackboard,
        worktree,
    })
}
