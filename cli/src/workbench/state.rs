//! What a conversation was shown and did: the text behind every line number it saw, saved output, and undo copies.
//! Private to the owner and outside the workspace.

use super::edit::{Cut, cuts_between, moved};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const VIEWS_KEPT: usize = 20;
const HOPS_KEPT: usize = 60;
const UNDO_KEPT: usize = 30;
const LOGS_KEPT: u32 = 60;
const BLOBS_KEPT: usize = 600;

/// One version of a file, and the lines of it that were shown.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct View {
    pub hash: String,
    shown: Vec<(usize, usize)>,
    /// How many edits had been made when it was last shown.
    #[serde(default)]
    pub edits: u64,
}

impl View {
    /// Whether lines `a..=b` were shown, or stand no more than `slack` lines from ones that were.
    pub fn covers(&self, a: usize, b: usize, slack: usize) -> bool {
        self.shown.iter().any(|(x, y)| *x <= a + slack && b <= *y + slack)
    }
}

pub type Views = BTreeMap<String, Vec<View>>;

/// One edit made here: the versions before and after it, and what it did to the lines.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Hop {
    n: u64,
    from: String,
    to: String,
    cuts: Vec<Cut>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Undo {
    pub path: String,
    pub before: Option<String>,
    pub after: Option<String>,
    pub crlf: bool,
    #[serde(default)]
    pub mode: Option<u32>,
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    /// Oldest version first.
    #[serde(default)]
    files: Views,
    #[serde(default)]
    hops: BTreeMap<String, Vec<Hop>>,
    #[serde(default)]
    edits: u64,
    #[serde(default)]
    logs: u32,
    /// `(call, files)`: a script whose edits stand apart leaves several entries with one call. Calls are numbered by
    /// the clock, so those of two processes do not mix.
    #[serde(default)]
    undo: Vec<(u64, Vec<Undo>)>,
}

pub struct State {
    dir: PathBuf,
    saved: Saved,
    resume: bool,
}

/// The files that so many `undo` steps would change, as edits would.
pub fn undone(dir: &Path, steps: usize) -> Vec<String> {
    if steps == 0 {
        return Vec::new();
    }
    let undo = read(dir).unwrap_or_default().undo;
    let mut calls: Vec<u64> = undo.iter().map(|(call, _)| *call).collect();
    calls.dedup();
    let last = &calls[calls.len().saturating_sub(steps)..];
    let files = undo.iter().filter(|(call, _)| last.contains(call));
    files
        .flat_map(|(_, files)| files.iter().map(|u| u.path.clone()))
        .collect()
}

/// Forgets the lines a conversation was shown: another one starts with this folder.
pub fn forget(dir: &Path) {
    if dir.join("state.json").exists()
        && let Ok(mut state) = State::open(dir, false)
    {
        state.resume = true;
        state.save();
    }
}

impl State {
    pub fn open(dir: &Path, resume: bool) -> Result<Self, String> {
        let fail = |e: io::Error| format!("{}: {e}", dir.display());
        for sub in ["blobs", "logs"] {
            private_dir(&dir.join(sub)).map_err(fail)?;
        }
        let mut saved = read(dir).unwrap_or_default();
        if !resume {
            saved.files.clear();
            saved.hops.clear();
        }
        Ok(Self {
            dir: dir.into(),
            saved,
            resume,
        })
    }

    pub fn views(&self) -> Views {
        self.saved.files.clone()
    }

    /// Records that lines `a..=b` of this text went into the conversation.
    pub fn shown(&mut self, path: &str, text: &str, a: usize, b: usize) {
        let hash = self.keep(text);
        let last = self.saved.hops.get(path).and_then(|h| h.last()).map_or(0, |h| h.n);
        let views = self.saved.files.entry(path.into()).or_default();
        // the version shown last goes last: numbers mean the newest output that showed their lines
        let mut view = match views.iter().position(|v| v.hash == hash && v.edits >= last) {
            Some(at) => views.remove(at),
            None => View {
                hash,
                shown: Vec::new(),
                edits: 0,
            },
        };
        view.edits = self.saved.edits;
        view.shown.push((a, b));
        view.shown.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (x, y) in view.shown {
            match merged.last_mut() {
                Some(last) if x <= last.1 + 1 => last.1 = last.1.max(y),
                _ => merged.push((x, y)),
            }
        }
        view.shown = merged;
        views.push(view);
        if views.len() > VIEWS_KEPT {
            views.remove(0);
        }
    }

    /// Keeps a text and returns the name it is found by.
    pub fn keep(&self, text: &str) -> String {
        let hash = crate::trace::sha256_hex(text.as_bytes())[..24].to_string();
        let path = self.dir.join("blobs").join(&hash);
        if !path.exists() {
            let _ = put(&path, text.as_bytes());
        }
        hash
    }

    pub fn blob(&self, hash: &str) -> Option<String> {
        std::fs::read_to_string(self.dir.join("blobs").join(hash)).ok()
    }

    /// How many edits were made so far.
    pub fn edits(&self) -> u64 {
        self.saved.edits
    }

    /// Records what an edit did to the lines of `path`.
    pub fn edited(&mut self, path: &str, before: &str, after: &str, cuts: Vec<Cut>) {
        self.saved.edits += 1;
        let hop = Hop {
            n: self.saved.edits,
            from: self.keep(before),
            to: self.keep(after),
            cuts,
        };
        let hops = self.saved.hops.entry(path.into()).or_default();
        hops.push(hop);
        if hops.len() > HOPS_KEPT {
            hops.remove(0);
        }
    }

    /// Where the lines a version named `(a, b)` are in `now`: by the record of each edit made since that version was
    /// seen, and by comparing texts where something else changed the file. A version that is no longer kept cannot be
    /// followed, and its lines count as gone.
    pub fn follow(
        &self,
        path: &str,
        (seen, edits): (&str, u64),
        now: &str,
        mut span: (usize, usize),
    ) -> Result<(usize, usize), (usize, usize)> {
        let goal = self.keep(now);
        let (mut at, mut lost) = (seen, false);
        let mut go = |cuts: Option<Vec<Cut>>| match cuts.map(|cuts| moved(&cuts, span)) {
            Some(Ok(to)) => span = to,
            Some(Err(to)) => (span, lost) = (to, true),
            None => lost = true,
        };
        let between = |a: &str, b: &str| match a == b {
            true => Some(Vec::new()),
            false => Some(cuts_between(&self.blob(a)?, &self.blob(b)?)),
        };
        // every edit counts, also when the text came back to what it was: equal lines may have traded places
        for hop in self.saved.hops.get(path).into_iter().flatten().filter(|h| h.n > edits) {
            go(between(at, &hop.from));
            go(Some(hop.cuts.clone()));
            at = &hop.to;
        }
        go(between(at, &goal));
        if lost { Err(span) } else { Ok(span) }
    }

    /// Drops the record of an edit that was taken back.
    pub fn unedited(&mut self, path: &str, after: Option<&str>) {
        if let Some(hops) = self.saved.hops.get_mut(path)
            && hops.last().is_some_and(|h| Some(h.to.as_str()) == after)
        {
            hops.pop();
        }
    }

    pub fn log(&mut self, text: &str) -> u32 {
        let n = self.next_log();
        self.log_as(n, text);
        n
    }

    /// The number the next saved output has: a command is known by it before it ends.
    pub fn next_log(&mut self) -> u32 {
        self.change(|saved| {
            saved.logs += 1;
            saved.logs
        })
    }

    pub fn log_as(&mut self, n: u32, text: &str) {
        let _ = put(&self.dir.join("logs").join(n.to_string()), text.as_bytes());
        if n > LOGS_KEPT {
            let _ = std::fs::remove_file(self.dir.join("logs").join((n - LOGS_KEPT).to_string()));
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Changes what is kept on disk, with whatever another process added to it: two of them (`ringo do` in two
    /// terminals) must not give one number twice or lose each other's undo copies. The lines that were shown belong
    /// to one conversation and are this one's alone.
    fn change<T>(&mut self, f: impl FnOnce(&mut Saved) -> T) -> T {
        let lock = std::fs::File::create(self.dir.join("lock"));
        // where a file cannot be locked, one process at a time is all there is
        let _held = lock.as_ref().map(|l| l.lock());
        if let Some(disk) = read(&self.dir) {
            self.saved.undo = disk.undo;
            self.saved.logs = self.saved.logs.max(disk.logs);
        }
        let out = f(&mut self.saved);
        let (files, hops) = if self.resume {
            (self.saved.files.clone(), self.saved.hops.clone())
        } else {
            Default::default()
        };
        let kept = Saved {
            files,
            hops,
            edits: self.saved.edits,
            logs: self.saved.logs,
            undo: self.saved.undo.clone(),
        };
        if let Ok(bytes) = serde_json::to_vec(&kept) {
            let _ = put(&self.dir.join("state.json"), &bytes);
        }
        out
    }

    pub fn read_log(&self, n: u32) -> Result<String, String> {
        if let Some(kept) = super::kept::Kept::at(&self.dir, n) {
            return Ok(kept.text());
        }
        std::fs::read_to_string(self.dir.join("logs").join(n.to_string()))
            .map_err(|_| format!("no saved output @{n}; the newest is @{}", self.saved.logs))
    }

    pub fn remember(&mut self, call: u64, files: Vec<Undo>) {
        self.change(|saved| {
            saved.undo.push((call, files));
            if saved.undo.len() > UNDO_KEPT {
                saved.undo.remove(0);
            }
        });
    }

    /// Takes the newest call's edits off the list, with the number of that call.
    pub fn last_undo(&mut self) -> Option<(u64, Vec<Undo>)> {
        self.change(|saved| {
            let (call, mut files) = saved.undo.pop()?;
            while saved.undo.last().is_some_and(|(c, _)| *c == call) {
                let (_, mut earlier) = saved.undo.pop()?;
                earlier.append(&mut files);
                files = earlier;
            }
            Some((call, files))
        })
    }

    pub fn save(&mut self) {
        self.change(|_| ());
        let blobs = self.dir.join("blobs");
        let Ok(entries) = std::fs::read_dir(&blobs) else { return };
        let names: Vec<_> = entries.flatten().map(|e| e.file_name()).collect();
        if names.len() <= BLOBS_KEPT {
            return;
        }
        let used: HashSet<&str> = self
            .saved
            .files
            .values()
            .flatten()
            .map(|v| v.hash.as_str())
            .chain(
                self.saved
                    .hops
                    .values()
                    .flatten()
                    .flat_map(|h| [h.from.as_str(), h.to.as_str()]),
            )
            .chain(
                self.saved
                    .undo
                    .iter()
                    .flat_map(|(_, f)| f)
                    .flat_map(|u| u.before.iter().chain(&u.after))
                    .map(String::as_str),
            )
            .collect();
        for name in names.iter().filter(|n| n.to_str().is_none_or(|n| !used.contains(n))) {
            let _ = std::fs::remove_file(blobs.join(name));
        }
    }
}

fn read(dir: &Path) -> Option<Saved> {
    serde_json::from_slice(&std::fs::read(dir.join("state.json")).ok()?).ok()
}

pub(super) fn private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

fn fresh(path: &Path) -> io::Result<(PathBuf, std::fs::File)> {
    let mut name = std::ffi::OsString::from(".");
    name.push(path.file_name().unwrap_or_default());
    name.push(format!(".ringo-{}", crate::task::request_id()));
    let part = path.with_file_name(name);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(&part)?;
    Ok((part, file))
}

/// Writes a private file whole or not at all.
pub(super) fn put(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let (part, mut file) = fresh(path)?;
    let done = file.write_all(bytes).and_then(|()| std::fs::rename(&part, path));
    if done.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    done
}

/// Writes one of the owner's files whole or not at all, keeping its permissions (or those of `model`, the file it
/// was moved from). A link is written through, to the file it names. `still` is asked at the last moment whether that
/// file is the one that was looked at.
pub fn put_beside(
    path: &Path,
    bytes: &[u8],
    model: Option<&Path>,
    restore_mode: Option<u32>,
    still: &dyn Fn(&Path) -> bool,
) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let path = super::tree::real(path).unwrap_or_else(|| path.to_path_buf());
    let mode = std::fs::metadata(&path)
        .ok()
        .or_else(|| std::fs::metadata(model?).ok())
        .map(|m| m.permissions());
    #[cfg(unix)]
    let mode = mode.or_else(|| {
        use std::os::unix::fs::PermissionsExt;
        restore_mode.map(std::fs::Permissions::from_mode)
    });
    #[cfg(not(unix))]
    let _ = restore_mode;
    let changed = || io::Error::other("it changed on disk while this ran, so it was left alone; look at it again");
    let Some(mode) = mode else {
        if !still(&path) {
            return Err(changed());
        }
        // a new file: the owner's own umask decides who may read it
        return std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?
            .write_all(bytes);
    };
    let (part, mut file) = fresh(&path)?;
    let done = file
        .write_all(bytes)
        .and_then(|()| std::fs::set_permissions(&part, mode))
        .and_then(|()| {
            if still(&path) {
                std::fs::rename(&part, &path)
            } else {
                Err(changed())
            }
        });
    if done.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    done
}
