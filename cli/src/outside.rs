//! What a turn changes outside the folder it works in, kept so that `/undo` takes it back with the rest. The folder
//! itself is looked at before and after each turn; the whole machine cannot be. So a place outside is copied when a
//! turn is let into it: a folder the owner opened to its commands, a file a step changes, and the files and folders
//! that a command names which runs outside the sandbox. What such a command changes without naming it is not covered.
use super::*;
use snapshot::{SnapshotStore, fits_store, open_snapshot_store};
use std::path::Component;
use workbench::{gate, sight, tree};

/// The largest file that is copied, and the largest folder that only a command names.
const FILE: u64 = 64 << 20;
const FOLDER: (u64, u64) = (2_000, 50 << 20);
/// Places a turn may have kept in all.
const PLACES: usize = 200;
/// Paths looked at in one command.
const NAMED: usize = 40;

/// A place outside as it was before a turn, and as the turn left it.
pub struct Elsewhere {
    path: PathBuf,
    kept: Kept,
}

/// The places a turn was let into.
#[derive(Default)]
pub struct Places {
    kept: Vec<Elsewhere>,
    /// All of them by path, also after its end: a turn that worked there at the same time asks.
    all: Vec<PathBuf>,
}

impl Places {
    /// Those that `/undo` puts back.
    pub(super) fn kept(&self) -> &[Elsewhere] {
        &self.kept
    }
}

enum Kept {
    /// A git project, or a folder small enough for a store of Ringo's own.
    Folder {
        store: Box<dyn SnapshotStore>,
        index: PathBuf,
        before: String,
        after: String,
        changed: Vec<String>,
        /// Those of them the turn did not say it edited, as `Job::unreported`.
        unreported: Vec<String>,
    },
    File {
        reported: bool,
        before: Image,
        after: Image,
        /// Its text before, when there was a file.
        copy: PathBuf,
        /// The folders that were not there either, outermost first.
        new: Vec<PathBuf>,
    },
}

/// What stands at a path.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Image {
    Nothing,
    File {
        hash: String,
        mode: u32,
    },
    Link(PathBuf),
    /// A digest detects later edits, but cannot establish who created each child.
    Folder {
        hash: String,
    },
    /// A device, or more than is kept.
    Other,
}

fn mode(m: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        m.permissions().mode() & 0o7777
    }
    #[cfg(not(unix))]
    u32::from(m.permissions().readonly())
}

/// Looks at a path, and copies the file there to `copy` when one is wanted.
fn image(path: &Path, copy: Option<&Path>) -> std::io::Result<Image> {
    let m = match path.symlink_metadata() {
        Ok(m) => m,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(Image::Nothing);
        }
        Err(e) => return Err(e),
    };
    if m.is_symlink() {
        return Ok(Image::Link(fs::read_link(path)?));
    }
    if m.is_dir() {
        return folder(path);
    }
    if !m.is_file() || m.len() > FILE {
        return Ok(Image::Other);
    }
    let bytes = fs::read(path)?;
    if let Some(copy) = copy {
        fs::write(copy, &bytes)?;
    }
    Ok(Image::File {
        hash: trace::sha256_hex(&bytes),
        mode: mode(&m),
    })
}

/// What is in a folder, as one number, or `Other` when that is too much to look at.
fn folder(path: &Path) -> std::io::Result<Image> {
    let (mut all, mut size, mut todo) = (Vec::new(), 0, vec![path.to_path_buf()]);
    while let Some(dir) = todo.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let m = entry.path().symlink_metadata()?;
            size += m.len();
            if all.len() as u64 >= FOLDER.0 || size > FOLDER.1 {
                return Ok(Image::Other);
            }
            let what = if m.is_dir() {
                todo.push(entry.path());
                "a folder".to_string()
            } else {
                format!("{:?}", image(&entry.path(), None)?)
            };
            all.push(format!("{:?} {} {what}", entry.path(), mode(&m)));
        }
    }
    all.sort();
    let hash = trace::sha256_hex(all.join("\n").as_bytes());
    Ok(Image::Folder { hash })
}

/// Puts back what stood at a path.
fn put_back(path: &Path, was: &Image, copy: &Path, new: &[PathBuf]) -> std::io::Result<()> {
    let is_folder = path.symlink_metadata().is_ok_and(|m| m.is_dir());
    let gone = || match is_folder {
        true => fs::remove_dir(path),
        false => match fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    };
    match was {
        Image::Nothing => {
            // Another writer may have added files during the turn. Individually
            // tracked children clean up their own empty parents as they go.
            match gone() {
                Err(e) if is_folder && e.kind() == std::io::ErrorKind::DirectoryNotEmpty => return Ok(()),
                other => other?,
            }
            // only those with nothing of anybody else's in them
            new.iter().rev().for_each(|dir| drop(fs::remove_dir(dir)));
        }
        Image::File { mode, .. } => {
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            // beside it and then into its place, so that it is never half there
            let part = path.with_file_name(format!(".ringo-undo-{}", task::request_id()));
            fs::copy(copy, &part)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&part, fs::Permissions::from_mode(*mode))?;
            }
            let _ = mode;
            if is_folder {
                gone()?;
            }
            fs::rename(&part, path).inspect_err(|_| drop(fs::remove_file(&part)))?;
        }
        #[cfg(unix)]
        Image::Link(to) => {
            gone()?;
            std::os::unix::fs::symlink(to, path)?;
        }
        #[cfg(not(unix))]
        Image::Link(_) => return Err(std::io::ErrorKind::Unsupported.into()),
        Image::Folder { .. } | Image::Other => return Err(std::io::ErrorKind::Unsupported.into()),
    }
    Ok(())
}

/// Which of the files that changed while a turn ran are to go back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Part {
    /// Those the turn said it edited.
    Reported,
    /// The others.
    Rest,
    All,
}

impl Part {
    pub fn of(self, changed: &[String], unreported: &[String]) -> Vec<String> {
        let rest: HashSet<&String> = unreported.iter().collect();
        let files = changed.iter().filter(|f| match self {
            Self::Reported => !rest.contains(f),
            Self::Rest => rest.contains(f),
            Self::All => true,
        });
        files.cloned().collect()
    }
}

/// Where a file is, with links in the way to it followed but not one it is itself: git keeps the link, so what it
/// leads to is another file.
pub(super) fn entry(path: &Path) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(folder), Some(name)) => resolved(folder).join(name),
        _ => resolved(path),
    }
}

/// Those of `changed`, files in `folder`, that are not among `reported`.
pub(super) fn unreported(
    folder: &Path,
    changed: &[String],
    reported: &HashSet<PathBuf>,
    store: &dyn SnapshotStore,
    before: &str,
    after: &str,
) -> Vec<String> {
    let theirs = |f: &&String| !reported.contains(&entry(&folder.join(f)));
    let rest: Vec<&String> = changed.iter().filter(theirs).collect();
    if rest.is_empty() || rest.len() == changed.len() {
        return rest.into_iter().cloned().collect();
    }
    // A command can move a file before the agent edits its destination. Never
    // remove the only copy when the source deletion would be left in place.
    let Ok(raw) = store.run_git_raw(&["diff", "--no-renames", "--name-status", "-z", before, after]) else {
        return changed.to_vec();
    };
    let mut added = HashSet::new();
    let mut missing = false;
    let mut fields = raw.split(|b| *b == 0);
    while let (Some(status), Some(path)) = (fields.next(), fields.next()) {
        let name = String::from_utf8_lossy(path).into_owned();
        match status {
            b"D" if !reported.contains(&entry(&folder.join(&name))) => missing = true,
            b"A" => {
                added.insert(name);
            }
            _ => {}
        }
    }
    let theirs = |f: &&String| theirs(f) || (missing && added.contains(*f));
    let rest: Vec<_> = changed.iter().filter(theirs).collect();
    // A file now where a folder was, or the other way round: neither goes back without the other.
    let within = |a: &str, b: &str| Path::new(a).starts_with(b) || Path::new(b).starts_with(a);
    let theirs = |f: &&String| theirs(f) || rest.iter().any(|r| within(f, r));
    changed.iter().filter(theirs).cloned().collect()
}

/// A turn's change in a folder that has a store.
pub(super) struct Change<'a> {
    pub store: &'a dyn SnapshotStore,
    pub index: &'a Path,
    pub patch: &'a Path,
    pub before: &'a str,
    pub after: &'a str,
    pub changed: Vec<String>,
}

impl Change<'_> {
    /// Makes the patch that takes it back, unless one of its files was changed since: `git apply` alone would also
    /// take back a turn's lines in a file edited elsewhere since.
    pub fn check(&self, id: usize) -> Result<(), String> {
        let now = self.store.snapshot(self.index, false)?;
        // a file may be called `*` or `[id].tsx`, and is then that file and no pattern
        let literal = "--literal-pathspecs";
        let mut args = vec![
            literal,
            "diff",
            "--no-renames",
            "--name-only",
            self.after,
            now.as_str(),
            "--",
        ];
        args.extend(self.changed.iter().map(String::as_str));
        let edited = self.store.run_git(&args)?;
        if !edited.is_empty() {
            return Err(format!(
                "{} changed after #{id}, so nothing was undone",
                edited.lines().collect::<Vec<_>>().join(", ")
            ));
        }
        let mut args = vec![literal, "diff", "--binary", self.after, self.before, "--"];
        args.extend(self.changed.iter().map(String::as_str)); // its own files only (see `end_with`)
        let patch_bytes = self.store.run_git_raw(&args)?;
        fs::write(self.patch, &patch_bytes).map_err(|e| e.to_string())?;
        let applied = self.store.run_git_with_stdin(&["apply", "--check", "-"], &patch_bytes);
        applied
            .map(|_| ())
            .map_err(|e| format!("#{id}'s files no longer match it, so nothing was undone ({e})"))
    }

    pub fn take_back(&self) -> Result<(), String> {
        let patch_bytes = fs::read(self.patch).map_err(|e| e.to_string())?;
        self.store.run_git_with_stdin(&["apply", "-"], &patch_bytes).map(|_| ())
    }
}

/// The names of the files that differ between two trees of a store.
pub(super) fn differing(store: &dyn SnapshotStore, before: &str, after: &str) -> Vec<String> {
    if before == after {
        return Vec::new();
    }
    let quiet = ["-c", "core.quotepath=false"];
    let args = ["diff", "--no-renames", "--name-only", "-z", before, after];
    let names = store.run_git_raw(&[&quiet[..], &args[..]].concat());
    names
        .map(|raw| {
            let names = raw.split(|&b| b == 0).filter(|s| !s.is_empty());
            names.map(|s| String::from_utf8_lossy(s).into_owned()).collect()
        })
        .unwrap_or_default()
}

impl Elsewhere {
    /// Whether `part` holds anything here.
    pub(super) fn has(&self, part: Part) -> bool {
        match &self.kept {
            Kept::Folder {
                changed, unreported, ..
            } => !part.of(changed, unreported).is_empty(),
            Kept::File { reported, .. } => part == Part::All || *reported == (part == Part::Reported),
        }
    }

    /// The files of `part`, as the owner would write them.
    pub(super) fn names(&self, part: Part) -> Vec<String> {
        match &self.kept {
            Kept::Folder {
                changed, unreported, ..
            } => {
                let files = part.of(changed, unreported);
                files.iter().map(|f| short(&self.path.join(f))).collect()
            }
            Kept::File { .. } if !self.has(part) => Vec::new(),
            Kept::File { .. } => vec![short(&self.path)],
        }
    }

    fn change<'a>(&'a self, patch: &'a Path, part: Part) -> Option<Change<'a>> {
        match &self.kept {
            Kept::Folder {
                store,
                index,
                before,
                after,
                changed,
                unreported,
            } => Some(Change {
                store: store.as_ref(),
                index,
                patch,
                before,
                after,
                changed: part.of(changed, unreported),
            }),
            Kept::File { .. } => None,
        }
    }

    /// Looks at the place again, and says whether anything there is other than before. `alone`: the files kept by
    /// themselves, which a folder leaves to them.
    fn close(&mut self, alone: &[PathBuf], reported: &HashSet<PathBuf>) -> Result<bool, String> {
        match &mut self.kept {
            Kept::Folder {
                store,
                index,
                before,
                after,
                changed,
                unreported,
            } => {
                *after = store.snapshot(index, true)?;
                *changed = differing(store.as_ref(), before, after);
                let path = &self.path;
                changed.retain(|f| !alone.iter().any(|a| path.join(f).starts_with(a)));
                *unreported = self::unreported(path, changed, reported, store.as_ref(), before, after);
                Ok(!changed.is_empty())
            }
            Kept::File {
                before,
                after,
                reported: edited,
                ..
            } => {
                *edited |= reported.contains(&entry(&self.path));
                *after = image(&self.path, None).map_err(|e| e.to_string())?;
                if *after == Image::Other {
                    return Err("what is there now is too much to look at".into());
                }
                Ok(before != after)
            }
        }
    }

    /// The files that changed, by full path.
    fn files(&self) -> Vec<PathBuf> {
        match &self.kept {
            Kept::Folder { changed, .. } => changed.iter().map(|f| self.path.join(f)).collect(),
            Kept::File { .. } => vec![self.path.clone()],
        }
    }

    pub(super) fn recovery(&self, patch: &Path) -> Option<PathBuf> {
        match &self.kept {
            Kept::Folder { .. } => Some(patch.to_owned()),
            Kept::File {
                after: Image::File { .. },
                ..
            } => Some(patch.with_extension("contents")),
            Kept::File { .. } => None,
        }
    }

    pub(super) fn check(&self, id: usize, patch: &Path, part: Part) -> Result<(), String> {
        if let Some(change) = self.change(patch, part) {
            return change.check(id).map_err(|e| format!("{}: {e}", short(&self.path)));
        }
        if let Kept::File { before, after, .. } = &self.kept {
            if !cfg!(unix) && matches!(before, Image::Link(_)) {
                return Err(format!(
                    "cannot restore link {}, so nothing was undone",
                    short(&self.path)
                ));
            }
            if !matches!(before, Image::Nothing)
                && matches!(after, Image::Folder { .. })
                && fs::read_dir(&self.path).is_ok_and(|mut entries| entries.next().is_some())
            {
                return Err(format!(
                    "{} is a nonempty folder, so nothing was undone",
                    short(&self.path)
                ));
            }
        }
        // Save the bytes of a command-only file before restoring it, as a
        // folder patch does for its files. Verify the very bytes we saved.
        let backup = self.recovery(patch).filter(|_| self.has(Part::Rest));
        let current = image(&self.path, backup.as_deref()).map_err(|e| e.to_string())?;
        match matches!(&self.kept, Kept::File {after, ..} if *after == current) {
            true => Ok(()),
            false => Err(format!(
                "{} changed after #{id}, so nothing was undone",
                short(&self.path)
            )),
        }
    }

    /// Whether a file kept by itself is still what the turn left there.
    fn is_as_left(&self) -> bool {
        match &self.kept {
            Kept::File { after, .. } => image(&self.path, None).is_ok_and(|now| now == *after),
            Kept::Folder { .. } => true,
        }
    }

    /// Asked after all named children have been undone, as the last may remove its empty parent.
    pub(super) fn retained_folder(&self) -> Option<String> {
        let made = matches!(
            &self.kept,
            Kept::File {
                before: Image::Nothing,
                after: Image::Folder { .. },
                ..
            }
        );
        (made && self.path.is_dir()).then(|| short(&self.path))
    }

    pub(super) fn take_back(&self, patch: &Path, part: Part) -> Result<(), String> {
        if let Some(change) = self.change(patch, part) {
            return change.take_back();
        }
        let Kept::File { before, copy, new, .. } = &self.kept else {
            return Ok(());
        };
        // The others were put back meanwhile. Where nothing is now, there is nothing to lose: a folder around it went.
        let nothing = self.path.symlink_metadata().is_err();
        if !nothing && !self.is_as_left() {
            return Err(format!("{}: it changed just now", short(&self.path)));
        }
        put_back(&self.path, before, copy, new).map_err(|e| format!("{}: {e}", short(&self.path)))
    }
}

/// A path as the owner would write it.
fn short(path: &Path) -> String {
    let below = sight::home().and_then(|home| Some(path.strip_prefix(home).ok()?.to_path_buf()));
    match below {
        Some(rest) if !rest.as_os_str().is_empty() => format!("~/{}", tree::spelled(&rest)),
        _ => tree::spelled(path),
    }
}

/// Whether this process may change what is at a path, or make something there.
fn can_change(path: &Path) -> bool {
    let there = path.ancestors().find(|p| p.symlink_metadata().is_ok());
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let may = |p: &Path| {
            let name = std::ffi::CString::new(p.as_os_str().as_bytes());
            // SAFETY: the name is a whole C string that lives through the call.
            name.is_ok_and(|name| unsafe { libc::access(name.as_ptr(), libc::W_OK) } == 0)
        };
        there.is_some_and(|p| may(p) || p == path && p.parent().is_some_and(may))
    }
    #[cfg(not(unix))]
    there.is_some()
}

/// The words of a command, a list for each program in it. Quotes are taken away; nothing is expanded.
fn programs(command: &str) -> Vec<Vec<String>> {
    let (mut all, mut words, mut word) = (Vec::new(), Vec::new(), String::new());
    let (mut quote, mut open) = (None, false);
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), _) if q == c => quote = None,
            (Some('\''), _) => word.push(c),
            // within double quotes it is itself, except before what has a meaning there
            (Some(_), '\\') if !chars.peek().is_some_and(|c| "$`\"\\\n".contains(*c)) => word.push(c),
            (_, '\\') => word.extend(chars.next().filter(|c| *c != '\n')),
            (Some(_), _) => word.push(c),
            (None, '"' | '\'') => (quote, open) = (Some(c), true),
            (None, '>' | '<') => {
                // a word of its own, with the file after it
                if !word.is_empty() && !word.bytes().all(|b| b.is_ascii_digit()) {
                    words.push(std::mem::take(&mut word));
                }
                word.clear();
                while chars.next_if(|c| matches!(c, '>' | '<' | '&' | '|')).is_some() {}
                while chars.next_if_eq(&' ').is_some() {}
                word.push(c);
            }
            (None, ';' | '&' | '|' | '\n' | '(' | ')' | '`') => {
                if open || !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
                open = false;
                all.push(std::mem::take(&mut words));
            }
            (None, c) if c.is_whitespace() => {
                if open || !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
                open = false;
            }
            (None, c) => word.push(c),
        }
    }
    if open || !word.is_empty() {
        words.push(word);
    }
    all.push(words);
    all.retain(|words| !words.is_empty());
    all
}

/// Programs that only look, whatever they are given.
const LOOKS: [&str; 26] = [
    "[", "basename", "cat", "cmp", "diff", "dirname", "du", "echo", "egrep", "file", "grep", "head", "less", "ls",
    "md5", "pwd", "readlink", "realpath", "rg", "shasum", "stat", "tail", "test", "tree", "wc", "which",
];

/// A word as a path on a Windows drive, where there are any.
fn on_drive(word: &str) -> Option<String> {
    cfg!(windows).then(|| tree::drive(word)).flatten()
}

/// The files and folders outside `root` that a command names and may change.
pub(super) fn named_in(command: &str, root: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut here = root.to_path_buf();
    for words in programs(command) {
        let before = |w: &&String| {
            matches!(
                w.as_str(),
                "sudo" | "env" | "nohup" | "time" | "exec" | "command" | "then" | "do" | "else" | "{"
            ) || w
                .split_once('=')
                .is_some_and(|(name, _)| !name.is_empty() && !name.contains(['/', '-']))
        };
        let skipped = words.iter().take_while(before).count();
        let program = words.get(skipped).map_or("", String::as_str);
        let looks = LOOKS.contains(&program.rsplit('/').next().unwrap_or(program));
        let add = |path: PathBuf, out: &mut Vec<PathBuf>| {
            if !path.starts_with(root) && !out.contains(&path) && out.len() < NAMED {
                out.push(path);
            }
        };
        let full = |word: &str, here: &Path| -> Option<PathBuf> {
            let below = ["~", "$HOME", "${HOME}"].iter().find_map(|h| word.strip_prefix(h));
            let path = match below {
                Some(rest) if rest.is_empty() || rest.starts_with('/') => {
                    sight::home()?.join(rest.trim_start_matches('/'))
                }
                _ => here.join(on_drive(word).as_deref().unwrap_or(word)),
            };
            let mut plain = PathBuf::new();
            for part in path.components() {
                match part {
                    Component::ParentDir => drop(plain.pop()),
                    Component::CurDir => {}
                    // what a pattern may fit is in the folder before it
                    Component::Normal(name) if name.to_string_lossy().contains(['*', '?', '$', '{']) => break,
                    part => plain.push(part),
                }
            }
            Some(plain)
        };
        for (i, word) in words.iter().enumerate().skip(skipped) {
            let written = word.strip_prefix('>');
            let word = written.or(word.strip_prefix('<')).unwrap_or(word);
            if i == skipped && written.is_none() || word.contains("://") || looks && written.is_none() {
                continue;
            }
            // `--out=/x`, `of=/x`
            let value = word.split_once('=').map_or(word, |(_, value)| value);
            for word in [word, value] {
                let climbs = |sign| word.split(sign).any(|p| p == "..");
                let away = word.starts_with(['/', '~', '$'])
                    || climbs('/')
                    || cfg!(windows) && climbs('\\')
                    || on_drive(word).is_some();
                if word.is_empty() || word.starts_with('-') || !(away || !here.starts_with(root)) {
                    continue;
                }
                if let Some(path) = full(word, &here).filter(|p| p.parent().is_some()) {
                    if program == "cd" || program == "pushd" {
                        here = path;
                        break;
                    }
                    add(path, &mut out);
                }
                if word == value {
                    break;
                }
            }
        }
        // what a program does where it stands need not be named
        if program != "cd" && !looks {
            add(here.clone(), &mut out);
        }
    }
    out
}

impl Job {
    /// The files outside the project that this turn changed and `/undo` puts back.
    pub fn outside(&self) -> Vec<String> {
        if self.running() {
            return Vec::new(); // which of them it changed is seen at its end
        }
        self.elsewhere
            .kept
            .iter()
            .flat_map(Elsewhere::files)
            .map(|p| short(&p))
            .collect()
    }

    /// Those of them that only `/undo all` takes back.
    pub fn outside_unreported(&self) -> Vec<String> {
        self.elsewhere.kept.iter().flat_map(|p| p.names(Part::Rest)).collect()
    }

    /// What to say of its changed files once `/undo` was used on it: nothing when all of them are still there.
    /// `most` names of those that are, no more.
    pub fn taken_back(&self, most: usize) -> Option<String> {
        let all = self.changed.len() + self.outside().len();
        (self.undone && self.left.len() < all).then(|| match self.left.len() {
            0 => "taken back with /undo".to_string(),
            n if n <= most => format!("taken back with /undo, except {}", self.left.join(", ")),
            n => format!(
                "taken back with /undo, except {} and {} more",
                self.left[..most].join(", "),
                n - most
            ),
        })
    }

    /// Whether there is anything for `/undo` to take back.
    pub fn can_be_undone(&self) -> bool {
        !self.running()
            && !self.undone
            && (self.after.is_some() && !self.changed.is_empty() || !self.elsewhere.kept.is_empty())
    }
}

impl Session {
    /// Keeps the places outside that an action is about to change. It comes before the answer that lets it go ahead.
    pub(super) fn keep_what_changes(&mut self, id: usize, p: &Permission) {
        let root = self.copy_of(id).unwrap_or_else(|| self.repo.clone());
        let root = tree::canonical(&root).unwrap_or(root);
        let field = |name: &str| p.input.get(name).and_then(|v| v.as_str()).map(str::to_string);
        let (mut files, mut commands) = (Vec::new(), Vec::new());
        if p.tool == parse::WORK {
            files.extend(p.wants.writes.iter().map(PathBuf::from));
            let caged = self.jobs[id - 1].leave.as_ref().is_some_and(|l| l.boxed);
            let rules = self.free_rules.clone();
            let free = |c: &&gate::Asked| !caged || c.free || gate::goes_ahead(&c.command, &rules);
            commands.extend(p.wants.commands.iter().filter(free).map(|c| c.command.clone()));
            let typed = p.wants.typing.iter().filter(|t| t.held.is_none());
            commands.extend(typed.map(|t| t.typed.text()));
            commands.extend(p.wants.secrets.iter().map(|s| s.command.clone()));
        } else {
            files.extend(
                ["file_path", "notebook_path"]
                    .iter()
                    .filter_map(|k| field(k))
                    .map(PathBuf::from),
            );
            commands.extend(field("command").filter(|_| p.tool == "Bash"));
        }
        files.retain(|f| {
            f.is_absolute()
                && matches!(
                    p.tool.as_str(),
                    parse::WORK | "Edit" | "Write" | "MultiEdit" | "NotebookEdit"
                )
        });
        for file in files {
            self.keep_place(id, &file, &root, true);
        }
        for command in commands {
            for path in named_in(&command, &root) {
                self.keep_place(id, &path, &root, false);
            }
        }
    }

    /// Keeps the folders that the owner opened to a turn's commands, which name nothing when they write there.
    pub(super) fn keep_opened(&mut self, id: usize) {
        let Some(leave) = &self.jobs[id - 1].leave else { return };
        let folders = leave.access.write.clone();
        let root = self.copy_of(id).unwrap_or_else(|| self.repo.clone());
        let root = tree::canonical(&root).unwrap_or(root);
        for folder in folders {
            self.keep_place(id, &folder, &root, true);
        }
    }

    /// Keeps one place for the turn that will answer for it: a helper's belong to the turn it helps. `sure` when it is
    /// known to be written; else a command only names it, and a large folder is not copied on a guess.
    fn keep_place(&mut self, id: usize, path: &Path, root: &Path, sure: bool) {
        let id = match (&self.jobs[id - 1].helper, &self.jobs[id - 1].asked_by) {
            (Some(_), Some((asker, _))) => *asker,
            _ => id,
        };
        let path = tree::real(path).unwrap_or_else(|| path.to_path_buf());
        let state = tree::real(&self.root).unwrap_or_else(|| self.root.clone());
        let system = ["/dev", "/proc", "/sys", "/run"].iter().any(|s| path.starts_with(s));
        if path.starts_with(root)
            || root.starts_with(&path) && path != *root && !sure
            || path.starts_with(&state)
            || system
            || workbench::cage::is_temporary(&path)
            || self.is_kept(id, &path)
            || !can_change(&path)
        {
            return;
        }
        match self.look_at(id, &path, sure) {
            Ok(place) => {
                let places = &mut self.jobs[id - 1].elsewhere;
                if places.all.len() < PLACES {
                    places.all.push(place.path.clone());
                    places.kept.push(place);
                }
            }
            Err(why) => {
                let line = format!("{} is outside the project and not kept for /undo: {why}", short(&path));
                if !self.jobs[id - 1].log.contains(&line) {
                    self.jobs[id - 1].push_log(line);
                }
            }
        }
    }

    fn is_kept(&self, id: usize, path: &Path) -> bool {
        self.jobs[id - 1].elsewhere.kept.iter().any(|e| match &e.kept {
            Kept::File { .. } => e.path == path,
            // what git does not look at is not in there
            Kept::Folder { store, .. } => path.starts_with(&e.path) && !is_ignored(store.as_ref(), &e.path, path),
        })
    }

    fn look_at(&self, id: usize, path: &Path, sure: bool) -> Result<Elsewhere, String> {
        let dir = self.jobs[id - 1].dir.join("outside");
        private_dir(&dir)?;
        let n = self.jobs[id - 1].elsewhere.all.len();
        if sure && !path.is_dir() {
            // a step changes this file and no other, so what the owner does beside it is not the turn's
            return look_at_file(path, dir.join(format!("{n}.before")), sure);
        }
        let there = path.ancestors().find(|p| p.is_dir());
        let project = there.and_then(|d| git(d, &["rev-parse", "--show-toplevel"]).ok());
        let project = project.map(|p| tree::real(Path::new(&p)).unwrap_or(p.into()));
        let project = project.filter(|p| !sight::is_too_wide(p));
        let index = |p: &PathBuf| {
            let index = git(p, &["rev-parse", "--path-format=absolute", "--git-path", "index"]).ok();
            index.map(PathBuf::from)
        };
        // the project it is in; a folder that is in none, or that git ignores there, by itself
        let mut stores = Vec::new();
        stores.extend(project.filter(|p| path.starts_with(p)).map(|p| (index(&p), p)));
        stores.extend(path.is_dir().then(|| (None, path.to_path_buf())));
        let mut why = "it is no file".to_string();
        for (of_git, folder) in stores {
            if of_git.is_none() && !sure {
                fits_store(&folder, FOLDER.0, FOLDER.1)?;
            }
            let store = open_snapshot_store(&self.root, &folder, &sight::home().unwrap_or_default(), of_git);
            if let Some(reason) = store.disabled_reason() {
                why = reason.to_string();
                continue;
            }
            if is_ignored(store.as_ref(), &folder, path) {
                continue;
            }
            let index = dir.join(format!("{n}.index"));
            let before = store.snapshot(&index, false)?;
            let kept = Kept::Folder {
                store,
                index,
                after: before.clone(),
                before,
                changed: Vec::new(),
                unreported: Vec::new(),
            };
            return Ok(Elsewhere { path: folder, kept });
        }
        if path.is_dir() {
            return Err(why);
        }
        look_at_file(path, dir.join(format!("{n}.before")), sure)
    }

    /// At a turn's end: which of the places kept for it are others now. A place where another turn was let in at the
    /// same time is left alone, so that `/undo` never takes back the other's work.
    pub(super) fn close_outside(&mut self, id: usize) {
        let mut mine = std::mem::take(&mut self.jobs[id - 1].elsewhere.kept);
        if mine.is_empty() {
            return;
        }
        let job = &self.jobs[id - 1];
        let at_once = |o: &&Job| o.id != id && o.helper.is_none() && (o.running() || o.started + o.age() > job.started);
        let theirs: Vec<(usize, PathBuf)> = self
            .jobs
            .iter()
            .filter(at_once)
            .flat_map(|o| o.elsewhere.all.iter().map(|p| (o.id, p.clone())))
            .collect();
        let alone = mine.iter().filter(|p| matches!(p.kept, Kept::File { .. }));
        let alone: Vec<PathBuf> = alone.map(|p| p.path.clone()).collect();
        let mut said = Vec::new();
        let reported = self.reported(id);
        mine.retain_mut(|place| match place.close(&alone, &reported) {
            Ok(false) => false,
            Ok(true) => {
                let other = theirs
                    .iter()
                    .find(|(_, p)| p.starts_with(&place.path) || place.path.starts_with(p));
                if let Some((other, _)) = other {
                    said.push(format!(
                        "{} changed while #{other} worked there too, so /undo leaves it",
                        short(&place.path)
                    ));
                }
                other.is_none()
            }
            Err(why) => {
                said.push(format!("no /undo for {}: {why}", short(&place.path)));
                false
            }
        });
        // Check a folder before undoing any tracked children that would change its digest.
        mine.sort_by_key(|place| place.path.components().count());
        let job = &mut self.jobs[id - 1];
        said.into_iter().for_each(|line| job.push_log(line));
        job.elsewhere.kept = mine;
    }
}

/// A file, or a path where there is nothing yet, kept by itself.
fn look_at_file(path: &Path, copy: PathBuf, reported: bool) -> Result<Elsewhere, String> {
    let before = image(path, Some(&copy)).map_err(|e| e.to_string())?;
    if before == Image::Other {
        return Err(format!("only files up to {} MB are", FILE >> 20));
    }
    let new = path.ancestors().skip(1).take_while(|p| !p.exists());
    let mut new: Vec<PathBuf> = new.map(Path::to_path_buf).collect();
    new.reverse();
    let kept = Kept::File {
        reported,
        after: before.clone(),
        before,
        copy,
        new,
    };
    let path = path.to_path_buf();
    Ok(Elsewhere { path, kept })
}

fn is_ignored(store: &dyn SnapshotStore, folder: &Path, path: &Path) -> bool {
    let Ok(name) = path.strip_prefix(folder) else {
        return false;
    };
    if name.as_os_str().is_empty() {
        return false;
    }
    name.components().any(|c| c.as_os_str() == ".git")
        || store
            // so that a name with a colon in front has no meaning of its own
            .run_git(&[
                "check-ignore",
                "-q",
                "--no-index",
                "--",
                &format!("./{}", tree::spelled(name)),
            ])
            .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench::cage::Access;

    /// A session at work in a project, with other places of the owner's beside it. Not under the temporary folder,
    /// which no turn is asked about.
    struct Place(PathBuf, Session);

    impl Place {
        fn new(tag: &str) -> Self {
            let target = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from);
            let target = target.unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("target"));
            let dir = target.join(format!("outside-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            for sub in ["project", "other", "plain/sub"] {
                fs::create_dir_all(dir.join(sub)).unwrap();
            }
            let dir = tree::canonical(&dir).unwrap();
            for (name, text) in [
                ("project/a", "a"),
                ("other/b", "b"),
                ("plain/c", "c"),
                ("plain/sub/d", "d"),
                ("e", "e"),
            ] {
                fs::write(dir.join(name), text).unwrap();
            }
            for repo in ["project", "other"] {
                git(&dir.join(repo), &["init", "-q"]).unwrap();
            }
            let mut s = Session::new(&dir.join("project")).unwrap();
            s.native_strict = true;
            Self(dir, s)
        }

        /// Starts a turn as `launch` does, as far as its files go.
        fn turn(&mut self, mode: Mode) -> usize {
            let s = &mut self.1;
            s.mode = mode;
            let agent = Agent::from_name("claude").unwrap();
            let id = s.new_job(Kind::Agent { agent, write: false }, "x").unwrap();
            let tree = s.snapshot(&s.jobs[id - 1].dir.join("index")).unwrap();
            let file = s.jobs[id - 1].dir.join("access.json");
            let job = &mut s.jobs[id - 1];
            job.before = Some(tree);
            job.judged = true;
            job.leave = Some(Leave {
                file,
                edit: true,
                boxed: mode != Mode::Full,
                access: Access::default(),
            });
            s.put_access(id, s.access(id)).unwrap();
            id
        }

        /// A call the agent makes, which has to go ahead by itself.
        fn call(&mut self, id: usize, steps: &str) {
            let p = parse::work_permission("0".into(), &serde_json::json!({ "steps": steps }), Path::new(""), None);
            self.1.tx.send(Event::Note(id, Note::Permission(p))).unwrap();
            self.1.pump();
            assert_eq!(self.1.waiting(), 0, "{steps}");
        }

        fn end(&mut self, id: usize) {
            self.1.end_with(id, Status::Done, "done".into());
        }

        fn text(&self, name: &str) -> String {
            fs::read_to_string(self.0.join(name)).unwrap_or_default()
        }

        fn put(&self, name: &str, text: &str) {
            fs::create_dir_all(self.0.join(name).parent().unwrap()).unwrap();
            fs::write(self.0.join(name), text).unwrap();
        }
    }

    impl Drop for Place {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn undo_all_can_return_to_an_earlier_partial_undo() {
        let mut p = Place::new("partial-stack");
        let first = p.turn(Mode::Full);
        p.put("project/a", "changed");
        p.1.jobs[first - 1].touched.insert("a".into());
        p.end(first);
        let second = p.turn(Mode::Full);
        p.put("project/mine", "owner");
        p.end(second);
        assert!(p.1.undo().unwrap().contains("/undo all"));
        p.1.undo().unwrap();
        assert_eq!(p.text("project/a"), "a");
        assert_eq!(p.text("project/mine"), "owner");
        p.1.undo_all().unwrap();
        assert!(!p.0.join("project/mine").exists());
    }

    #[test]
    fn undo_preserves_a_move_when_only_the_destination_was_reported() {
        let mut p = Place::new("move-then-edit");
        let id = p.turn(Mode::Full);
        fs::rename(p.0.join("project/a"), p.0.join("project/new")).unwrap();
        p.put("project/new", "edited");
        p.1.jobs[id - 1].touched.insert("new".into());
        p.end(id);
        assert!(p.1.undo().unwrap().contains("/undo all"));
        assert_eq!(p.text("project/new"), "edited");
        p.1.undo_all().unwrap();
        assert_eq!(p.text("project/a"), "a");
    }

    #[test]
    fn undo_tracks_a_plain_command_let_out_by_an_owner_rule() {
        let mut p = Place::new("allow-rule");
        p.1.free_rules = vec!["Bash(cp:*)".into()];
        let id = p.turn(Mode::Auto);
        p.call(id, &format!("run cp a {}/e", tree::spelled(&p.0)));
        p.put("e", "A");
        p.end(id);
        assert!(p.1.undo().unwrap().contains("/undo all"));
        assert_eq!(p.text("e"), "A");
        let said = p.1.undo_all().unwrap();
        assert_eq!(p.text("e"), "e");
        let saved = p.1.jobs[id - 1].dir.join("undo-rest-0.contents");
        assert!(said.contains(&saved.display().to_string()));
        assert_eq!(fs::read_to_string(saved).unwrap(), "A");
    }

    #[test]
    fn undo_leaves_untracked_files_created_during_a_turn() {
        let mut p = Place::new("concurrent");
        let dir = tree::spelled(&p.0);
        let id = p.turn(Mode::Full);
        p.call(id, &format!("run mkdir -p {dir}/made/a && cp a {dir}/made/a/f"));
        p.put("made/a/f", "A");
        p.put("made/a/mine", "owner");
        p.end(id);
        let said = p.1.undo_all().unwrap();
        assert!(
            said.contains("kept nonempty folder") && said.contains("/made/a"),
            "{said}"
        );
        assert_eq!(p.text("made/a/mine"), "owner");
        assert!(!p.0.join("made/a/f").exists());
    }

    #[test]
    fn undo_takes_back_what_a_turn_changed_in_and_outside_the_project() {
        let mut p = Place::new("full");
        let dir = tree::spelled(&p.0);
        let id = p.turn(Mode::Full);
        p.call(
            id,
            &format!("write {dir}/new/deep/f <<END\nx\nEND\nedit {dir}/e e ==> E"),
        );
        p.call(
            id,
            &format!("run cd ../other && touch b2; rm {dir}/plain/sub/d; echo more >> {dir}/plain/c"),
        );
        p.call(id, &format!("run mkdir -p {dir}/made/a && cp a {dir}/made/a/f"));
        for (name, text) in [
            ("project/a", "A"),
            ("new/deep/f", "x"),
            ("e", "E"),
            ("other/b", "B"),
            ("other/b2", ""),
            ("plain/c", "cmore"),
            ("made/a/f", "A"),
        ] {
            p.put(name, text);
        }
        fs::remove_file(p.0.join("plain/sub/d")).unwrap();
        assert!(
            p.1.jobs[id - 1].outside().is_empty(),
            "nothing is told of a turn at work"
        );
        p.end(id);
        let outside = p.1.jobs[id - 1].outside().join(" ");
        for name in [
            "new/deep/f",
            "/e",
            "other/b",
            "other/b2",
            "plain/sub/d",
            "plain/c",
            "/made/a",
        ] {
            assert!(outside.contains(name), "{name}: {outside}");
        }
        // changed since: nothing at all goes back
        p.put("e", "mine");
        let refused = p.1.undo().unwrap_err();
        assert!(
            refused.contains("/e changed after #1, so nothing was undone"),
            "{refused}"
        );
        assert_eq!((p.text("project/a"), p.text("other/b")), ("A".into(), "B".into()));
        p.put("e", "E");
        p.put("made/a/mine", "x");
        assert!(p.1.undo_all().unwrap_err().contains("/made/a changed after #1"));
        assert_eq!((p.text("project/a"), p.text("made/a/f")), ("A".into(), "A".into()));
        fs::remove_file(p.0.join("made/a/mine")).unwrap();
        let said = p.1.undo_all().unwrap();
        assert!(
            said.contains("undid #1: a back as before; outside the project, "),
            "{said}"
        );
        for (name, text) in [
            ("project/a", "a"),
            ("e", "e"),
            ("other/b", "b"),
            ("plain/c", "c"),
            ("plain/sub/d", "d"),
        ] {
            assert_eq!(p.text(name), text, "{name}");
        }
        for name in ["new", "other/b2", "made"] {
            assert!(!p.0.join(name).exists(), "{name}");
        }
        assert!(p.1.undo().unwrap_err().contains("nothing to undo"));

        // a turn that changed nothing outside has nothing there to take back
        let id = p.turn(Mode::Full);
        p.call(id, &format!("run cat {dir}/e; touch {dir}/plain/c"));
        p.end(id);
        assert!(p.1.jobs[id - 1].elsewhere.kept.is_empty() && p.1.undo().is_err());
    }

    #[test]
    fn a_step_answers_for_its_file_and_a_command_for_the_project_it_names() {
        let mut p = Place::new("mixed");
        let dir = tree::spelled(&p.0);
        p.put("other/ours", "o");
        let id = p.turn(Mode::Full);
        p.call(id, &format!("edit {dir}/other/b b ==> B"));
        // the owner's own work there while the turn runs, before and beside it
        p.put("other/ours", "O");
        p.put("other/b", "B");
        p.end(id);
        assert_eq!(p.1.jobs[id - 1].outside().len(), 1);
        p.1.undo().unwrap();
        assert_eq!((p.text("other/b"), p.text("other/ours")), ("b".into(), "O".into()));

        // a file that a step changed first and a command after it, in a project that the command named
        let id = p.turn(Mode::Full);
        p.call(id, &format!("edit {dir}/other/b b ==> B"));
        p.put("other/b", "B");
        p.call(id, "run cd ../other && make");
        p.put("other/b", "B2");
        let named = p.0.join("other/b").to_string_lossy().into_owned();
        p.1.tx.send(Event::Note(id, Note::Touched(named))).unwrap();
        p.1.pump();
        p.put("other/ours", "O2");
        if cfg!(unix) {
            p.put("other/*", "star");
        }
        p.end(id);
        let outside = p.1.jobs[id - 1].outside();
        assert_eq!(outside.len(), if cfg!(unix) { 3 } else { 2 }, "{outside:?}");
        // what it said it edited goes back, and the rest there only when that is asked for
        let said = p.1.undo().unwrap();
        assert!(said.contains("other/ours") && said.contains("/undo all"), "{said}");
        assert_eq!((p.text("other/b"), p.text("other/ours")), ("b".into(), "O2".into()));
        p.1.undo_all().unwrap();
        assert_eq!((p.text("other/b"), p.text("other/ours")), ("b".into(), "O".into()));
        assert!(!p.0.join("other/*").exists());
    }

    #[test]
    fn without_strict_mode_what_waited_for_a_yes_is_kept() {
        let mut p = Place::new("own");
        let id = p.turn(Mode::Ask);
        p.1.native_strict = false;
        p.1.jobs[id - 1].leave = None;
        let ask = |p: &mut Place, tool: &str, field: &str, value: String, yes: Decision| {
            let asked = Permission {
                id: "0".into(),
                tool: tool.into(),
                input: serde_json::json!({ field: value }),
                ..Default::default()
            };
            p.1.tx.send(Event::Note(id, Note::Permission(asked))).unwrap();
            p.1.pump();
            assert_eq!(p.1.waiting(), 1, "{tool}");
            let pid = p.1.pending().unwrap().1.id.clone();
            p.1.decide(id, &pid, yes).unwrap();
        };
        let dir = tree::spelled(&p.0);
        ask(&mut p, "Edit", "file_path", format!("{dir}/other/b"), Decision::Once);
        ask(&mut p, "Bash", "command", format!("rm {dir}/plain/c"), Decision::Once);
        ask(&mut p, "Write", "file_path", format!("{dir}/e"), Decision::Deny);
        p.put("other/b", "B");
        p.put("e", "E");
        fs::remove_file(p.0.join("plain/c")).unwrap();
        p.end(id);
        assert_eq!(p.1.jobs[id - 1].outside().len(), 2);
        p.1.undo().unwrap();
        assert!(!p.0.join("plain/c").exists());
        p.1.undo_all().unwrap();
        // what was refused was not the turn's to change
        assert_eq!(
            (p.text("other/b"), p.text("plain/c"), p.text("e")),
            ("b".into(), "c".into(), "E".into())
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_file_called_like_a_pattern_is_that_file() {
        let mut p = Place::new("pattern");
        p.put("project/b", "b");
        let id = p.turn(Mode::Auto);
        p.put("project/*", "x");
        p.end(id);
        assert_eq!(p.1.jobs[id - 1].changed, ["*"]);
        // the owner's change since is to another file, which `*` would fit
        p.put("project/b", "mine");
        p.1.undo_all().unwrap();
        assert_eq!((p.text("project/b"), p.text("project/*")), ("mine".into(), "".into()));
    }

    #[test]
    fn a_folder_opened_to_a_turn_is_kept_when_it_is_opened() {
        let mut p = Place::new("opened");
        let rule = format!("Edit({}/**)", tree::spelled(&p.0.join("plain")));
        let id = p.turn(Mode::Auto);
        assert!(p.1.jobs[id - 1].elsewhere.kept.is_empty());
        // while it runs, as a yes for the session does; its commands then write there and say nothing of it
        p.1.allowed.insert(rule);
        p.1.pump();
        assert_eq!(p.1.jobs[id - 1].elsewhere.kept.len(), 1);
        p.put("plain/c", "changed");
        p.end(id);
        assert!(p.1.undo_all().unwrap().starts_with("undid #1: outside the project, "));
        assert_eq!(p.text("plain/c"), "c");

        // the next turn has it from the start; a helper's changes are those of the turn it helps
        let id = p.turn(Mode::Auto);
        let helper = p.turn(Mode::Auto);
        p.1.jobs[helper - 1].helper = Some(Helper::new(None));
        p.1.jobs[helper - 1].asked_by = Some((id, p.0.join("answer")));
        p.1.jobs[helper - 1].elsewhere = Places::default();
        p.put("plain/c", "by the helper");
        let named = p.0.join("plain/c").to_string_lossy().into_owned();
        p.1.tx.send(Event::Note(helper, Note::Touched(named))).unwrap();
        p.1.pump();
        p.end(helper);
        assert!(!p.1.jobs[helper - 1].can_be_undone());
        p.end(id);
        assert!(p.1.undo().unwrap().starts_with("undid #2: "));
        assert_eq!(p.text("plain/c"), "c");
    }

    #[test]
    fn two_turns_in_one_place_are_not_taken_back_and_what_is_not_kept_is_said() {
        let mut p = Place::new("two");
        let dir = tree::spelled(&p.0);
        let (one, two) = (p.turn(Mode::Full), p.turn(Mode::Full));
        p.call(one, &format!("run make -C {dir}/plain"));
        p.call(two, &format!("write {dir}/plain/c <<END\ntwo\nEND"));
        p.put("plain/c", "two");
        p.end(one);
        p.end(two);
        assert!(p.1.jobs.iter().all(|j| j.elsewhere.kept.is_empty()));
        let log: Vec<String> = p.1.jobs[one - 1].log.iter().cloned().collect();
        assert!(
            log.iter().any(|l| l.contains("changed while #2 worked there too")),
            "{log:?}"
        );

        let id = p.turn(Mode::Full);
        let large = fs::File::create(p.0.join("large")).unwrap();
        large.set_len(FILE + 1).unwrap();
        p.call(id, &format!("run rm {dir}/large"));
        let log: Vec<String> = p.1.jobs[id - 1].log.iter().cloned().collect();
        assert!(
            log.iter()
                .any(|l| l.contains("large is outside the project and not kept for /undo")),
            "{log:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_command_is_read_for_the_places_it_may_change() {
        let home = sight::home().unwrap();
        let of = |command: &str| named_in(command, Path::new("/work/a"));
        let at = |all: &[&str]| -> Vec<PathBuf> {
            let full = |p: &&str| p.strip_prefix("~/").map_or(PathBuf::from(p), |rest| home.join(rest));
            all.iter().map(full).collect()
        };
        // looking, and what is in the project, change nothing outside it
        for none in [
            "cat ~/x /etc/hosts | grep a",
            "cargo test > out.txt 2>&1",
            "/usr/bin/python3 a.py",
            "curl https://example.org/a",
            "cp a.txt /work/a/b.txt; rm -rf ./out",
            "echo ~/x",
        ] {
            assert_eq!(of(none), at(&[]), "{none}");
        }
        assert_eq!(of("cp a.txt ~/x/b.txt"), at(&["~/x/b.txt"]));
        assert_eq!(of("echo hi >> ~/.zshrc"), at(&["~/.zshrc"]));
        assert_eq!(of("cat a 2>/opt/x/log"), at(&["/opt/x/log"]));
        assert_eq!(of("rm -rf \"$HOME/my files\"/*.txt"), at(&["~/my files"]));
        assert_eq!(of("dd if=/opt/a of=/opt/b"), at(&["/opt/a", "/opt/b"]));
        assert_eq!(of("tool --out=/opt/x"), at(&["/opt/x"]));
        assert_eq!(of("mv ../b/c d"), at(&["/work/b/c"]));
        // after a `cd`, everything is there
        assert_eq!(of("cd ~/other && touch x && make"), at(&["~/other/x", "~/other"]));
        assert_eq!(of("(cd ../b; npm install)"), at(&["/work/b/install", "/work/b"]));
        assert_eq!(of("sudo tee /opt/x < a"), at(&["/opt/x"]));
    }

    #[cfg(windows)]
    #[test]
    fn a_command_is_read_for_the_paths_windows_has() {
        let of = |command: &str| named_in(command, Path::new(r"C:\work\a"));
        let at = |all: &[&str]| -> Vec<PathBuf> { all.iter().map(PathBuf::from).collect() };
        assert_eq!(of(r#"cp a.txt "C:\my files\b.txt""#), at(&[r"C:\my files\b.txt"]));
        assert_eq!(of("rm -rf d:/x /c/y/z"), at(&["D:/x", "C:/y/z"]));
        assert_eq!(of("mv ../b/c d; rm /c/work/a/x"), at(&["C:/work/b/c"]));
        assert_eq!(of(r"cp a '..\b\c'"), at(&["C:/work/b/c"]));
        assert_eq!(of("cd /d/other && make"), at(&["D:/other"]));
        assert_eq!(of("curl https://example.org/a > a.txt"), at(&[]));
    }

    #[test]
    fn a_file_is_put_back_as_it_was() {
        let dir = std::env::temp_dir().join(format!("ringo-outside-{}", task::request_id()));
        fs::create_dir_all(&dir).unwrap();
        let (file, copy) = (dir.join("f"), dir.join("copy"));
        fs::write(&file, "one").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&file, fs::Permissions::from_mode(0o750)).unwrap();
        }
        let was = image(&file, Some(&copy)).unwrap();
        fs::write(&file, "two").unwrap();
        assert_ne!(image(&file, None).unwrap(), was);
        put_back(&file, &was, &copy, &[]).unwrap();
        assert_eq!(
            (image(&file, None).unwrap(), fs::read_to_string(&file).unwrap().as_str()),
            (was, "one")
        );
        // a new file goes, with the folders that were made for it
        let new = dir.join("a/b/f");
        assert_eq!(image(&new, None).unwrap(), Image::Nothing);
        fs::create_dir_all(new.parent().unwrap()).unwrap();
        fs::write(&new, "x").unwrap();
        put_back(&new, &Image::Nothing, &copy, &[dir.join("a"), dir.join("a/b")]).unwrap();
        assert!(!dir.join("a").exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
