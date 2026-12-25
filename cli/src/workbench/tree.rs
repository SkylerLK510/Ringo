//! The files a script can see: listed as git sees them, read in parallel, confined to the workspace. Nothing is
//! indexed ahead or kept between calls, so an answer is never stale.

use super::code::{self, Lang, Symbol};
use super::sight::Sight;
use regex::bytes::Regex;
use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// A larger file is not searched; `show` still reads its lines.
const MAX_SEARCHED: u64 = 4 << 20;
const MAX_READ: usize = 64 << 20;
const MAX_FILES: usize = 200_000;
const SKIPPED_DIRS: &[&str] = &["node_modules", "target", "dist", "build", "__pycache__", "venv"];

/// `std::fs::canonicalize` in the form git and the owner's rules use: Windows answers with a `\\?\` in front.
pub fn canonical(path: &Path) -> std::io::Result<PathBuf> {
    let real = std::fs::canonicalize(path)?;
    Ok(match real.to_str() {
        Some(text) if cfg!(windows) => PathBuf::from(&*crate::snapshot::git_path_text(text)),
        _ => real,
    })
}

/// A path in the one spelling that rules, files and the agent's text have: Windows has two separators and a long form.
pub fn spelled(path: &Path) -> String {
    let path = path.to_string_lossy();
    match cfg!(windows) {
        true => crate::snapshot::git_path_text(&path).replace('\\', "/"),
        false => path.into_owned(),
    }
}

/// Where a path leads through links, in the letter case the disk has. A file yet to be made has no real path of its
/// own, but a folder above it does.
pub fn real(path: &Path) -> Option<PathBuf> {
    path.ancestors().find_map(|above| {
        let below = path.strip_prefix(above).ok()?;
        let above = canonical(above).ok()?;
        // joined with nothing, a path gains a slash
        Some(if below.as_os_str().is_empty() {
            above
        } else {
            above.join(below)
        })
    })
}

/// Whether a name is a path from the top, in the spelling `outside` gives it: `/x`, on Windows `C:/x`.
pub fn is_full(path: &str) -> bool {
    match cfg!(windows) {
        true => drive(path).is_some(),
        false => path.starts_with('/'),
    }
}

/// A path on a Windows drive as `C:/x`; git's shell writes `/c/x` for it. `None` for anything else, which no step
/// reaches: a device, a share, and a name that Windows takes for another (`a.txt::$DATA`, `a.txt.`).
pub fn drive(name: &str) -> Option<String> {
    let name = crate::snapshot::git_path_text(name).replace('\\', "/");
    let (letter, rest) = match *name.as_bytes() {
        [letter, b':', b'/', ..] | [b'/', letter, b'/', ..] => (letter, &name[3..]),
        [b'/', letter] => (letter, ""),
        _ => return None,
    };
    let another = |part: &str| part.contains(':') || part.ends_with(['.', ' ']) && part != "." && part != "..";
    (letter.is_ascii_alphabetic() && !rest.split('/').any(another))
        .then(|| format!("{}:/{rest}", char::from(letter.to_ascii_uppercase())))
}

/// Where a name that leads out of `root` points, as an absolute path worked out from its words alone (`~`, `..`), so
/// that whoever judges the path and whoever opens it mean the same one. `None` for a name inside.
pub fn outside(root: &Path, name: &str) -> Option<String> {
    use std::path::Component;
    let name = name.trim();
    let below_home = (name == "~").then_some("").or_else(|| name.strip_prefix("~/"));
    let path = match below_home {
        Some(rest) => {
            let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
            PathBuf::from(home).join(rest)
        }
        None if cfg!(windows) => PathBuf::from(drive(name).unwrap_or_else(|| name.into())),
        None => PathBuf::from(name),
    };
    let climbs = path.components().any(|c| c == Component::ParentDir);
    if !(path.is_absolute() || climbs) {
        return None;
    }
    let mut plain = PathBuf::new();
    for part in root.join(&path).components() {
        match part {
            Component::ParentDir => {
                plain.pop();
            }
            Component::CurDir => {}
            part => plain.push(part),
        }
    }
    // the links every Mac has at its root
    if cfg!(target_os = "macos") && ["/tmp", "/var", "/etc"].iter().any(|p| plain.starts_with(p)) {
        plain = Path::new("/private").join(plain.strip_prefix("/").ok()?);
    }
    if plain.starts_with(root) || real(&plain).is_some_and(|r| r.starts_with(root)) {
        return None;
    }
    let path = plain.to_string_lossy();
    match cfg!(windows) {
        true => drive(&path),
        false => Some(path.into_owned()),
    }
}

/// An outside path's place on disk. A link on the way is refused: it was judged as it was written.
pub fn unlinked(path: &str) -> Result<PathBuf, String> {
    let named = PathBuf::from(path);
    match real(&named) {
        Some(real) if real != named => Err(format!("it goes through a link; name it as {}", spelled(&real))),
        _ => Ok(named),
    }
}

/// The files under a folder outside the workspace, each with `prefix` before it.
fn listed(dir: &Path, prefix: &str) -> Vec<String> {
    let args = [
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
        "--deduplicate",
    ];
    // a project elsewhere may name a program in its settings for git to ask about its files
    let args = [&["-c", "core.fsmonitor=false"][..], &args].concat();
    let Ok(out) = crate::snapshot::git_raw(dir, &args) else {
        return walk(dir, prefix);
    };
    let files = out.split(|b| *b == 0).filter(|p| !p.is_empty()).take(MAX_FILES);
    files
        .map(|p| format!("{prefix}{}", String::from_utf8_lossy(p)))
        .collect()
}

pub struct File {
    pub path: String,
    pub text: String,
    pub lang: Lang,
    starts: Vec<usize>,
    masked: OnceLock<Vec<u8>>,
    symbols: OnceLock<Vec<Symbol>>,
}

impl File {
    pub fn new(path: &str, text: String) -> Self {
        let mut starts = vec![0];
        starts.extend(
            text.bytes()
                .enumerate()
                .filter(|(_, b)| *b == b'\n')
                .map(|(i, _)| i + 1),
        );
        if starts.len() > 1 && starts.last() == Some(&text.len()) {
            starts.pop();
        }
        Self {
            path: path.into(),
            lang: Lang::of(path),
            text,
            starts,
            masked: OnceLock::new(),
            symbols: OnceLock::new(),
        }
    }

    pub fn len(&self) -> usize {
        if self.text.is_empty() { 0 } else { self.starts.len() }
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Line `n` (1-based) without its newline; empty past the end.
    pub fn line(&self, n: usize) -> &str {
        let Some(&from) = n.checked_sub(1).and_then(|i| self.starts.get(i)) else {
            return "";
        };
        let to = self.starts.get(n).copied().unwrap_or(self.text.len());
        self.text[from..to].trim_end_matches(['\n', '\r'])
    }

    /// The bytes of lines `a..=b`, their newlines included.
    pub fn span(&self, a: usize, b: usize) -> std::ops::Range<usize> {
        let from = self.starts.get(a.saturating_sub(1)).copied().unwrap_or(self.text.len());
        let to = self.starts.get(b).copied().unwrap_or(self.text.len());
        from..to.max(from)
    }

    pub fn line_at(&self, offset: usize) -> usize {
        self.starts.partition_point(|&s| s <= offset)
    }

    pub fn masked(&self) -> &[u8] {
        self.masked.get_or_init(|| code::mask(&self.text, self.lang))
    }

    pub fn symbols(&self) -> &[Symbol] {
        self.symbols
            .get_or_init(|| code::symbols(&self.text, self.masked(), self.lang))
    }

    pub fn label(&self, symbol: usize) -> String {
        code::qualified(self.symbols(), symbol, self.lang)
    }

    pub fn is_test(&self, line: usize) -> bool {
        if is_test_path(&self.path) {
            return true;
        }
        let symbols = self.symbols();
        let mut at = code::enclosing(symbols, line);
        while let Some(i) = at {
            if (symbols[i].kind == "mod" && symbols[i].name.starts_with("test")) || symbols[i].name.starts_with("test_")
            {
                return true;
            }
            at = symbols[i].parent;
        }
        false
    }
}

pub fn is_test_path(path: &str) -> bool {
    path.split('/')
        .any(|p| matches!(p, "tests" | "test" | "__tests__" | "spec" | "testdata" | "fixtures"))
        || path.rsplit('/').next().is_some_and(|name| {
            let stem = name.split('.').next().unwrap_or(name);
            name.contains(".test.")
                || name.contains(".spec.")
                || stem.starts_with("test_")
                || stem.ends_with("_test")
                || stem == "tests"
        })
}

pub fn is_doc_path(path: &str) -> bool {
    matches!(Lang::of(path), Lang::Markdown) || path.ends_with(".txt") || path.ends_with(".rst")
}

/// What a name in a script turned out to be.
pub enum Found {
    File(String),
    Dir(String),
    Many(Vec<String>),
}

pub type Hidden = dyn Fn(&str) -> bool + Send + Sync;

pub struct Tree<'a> {
    pub root: &'a Path,
    /// Whether an absolute path may lead out of the root: only where each call was put to the owner's shell first.
    pub outside: bool,
    hidden: Option<&'a Hidden>,
    /// What this turn may see of the owner's things, where it is held to that.
    pub sight: Option<Sight>,
    list: OnceCell<Arc<Vec<String>>>,
    loaded: RefCell<HashMap<String, Arc<File>>>,
}

impl<'a> Tree<'a> {
    pub fn new(root: &'a Path, hidden: Option<&'a Hidden>) -> Self {
        Self {
            root,
            outside: false,
            hidden,
            sight: None,
            list: OnceCell::new(),
            loaded: RefCell::default(),
        }
    }

    /// Forgets what was read: a command or an edit may have changed it.
    pub fn refresh(&mut self) {
        self.list = OnceCell::new();
        self.loaded.borrow_mut().clear();
    }

    pub fn is_hidden(&self, path: &str) -> bool {
        path_is_hidden(self.root, self.hidden, path) || self.is_private(path)
    }

    /// Whether a path, as `relative` gives it, is the owner's own business.
    fn is_private(&self, path: &str) -> bool {
        self.sight.as_ref().is_some_and(|s| !s.is_open(&self.root.join(path)))
    }

    /// Why a hidden path is not read.
    pub fn prohibited(&self, path: &str) -> String {
        match self.is_private(path) {
            true => format!(
                "'{path}' is private: it is the owner's and not part of this project. Send it in a call of its own, or \
                 ask them to name it in a message"
            ),
            false => format!("the user prohibited reading '{path}'"),
        }
    }

    /// Tracked files and untracked ones git does not ignore, relative to the root; every file outside a git project.
    pub fn list(&self) -> Arc<Vec<String>> {
        self.list
            .get_or_init(|| {
                let args = [
                    "ls-files",
                    "-z",
                    "--cached",
                    "--others",
                    "--exclude-standard",
                    "--deduplicate",
                ];
                let mut files: Vec<String> = match crate::snapshot::git_raw(self.root, &args) {
                    Ok(out) => out
                        .split(|b| *b == 0)
                        .filter(|p| !p.is_empty())
                        .filter_map(|p| String::from_utf8(p.to_vec()).ok())
                        .collect(),
                    Err(_) => walk(self.root, ""),
                };
                // where a link stands now in place of a tracked folder, git still names the files that were under it
                let mut linked = HashMap::from([(String::new(), false)]);
                files.retain(|f| !self.is_hidden(f) && !self.under_link(f, &mut linked));
                files.truncate(MAX_FILES);
                files.sort();
                Arc::new(files)
            })
            .clone()
    }

    /// Whether a folder on the way to `path` is a link. `linked` remembers each folder's answer.
    fn under_link(&self, path: &str, linked: &mut HashMap<String, bool>) -> bool {
        let dir = path.rsplit_once('/').map_or("", |(dir, _)| dir);
        if let Some(&known) = linked.get(dir) {
            return known;
        }
        let is = self.under_link(dir, linked)
            || std::fs::symlink_metadata(self.root.join(dir)).is_ok_and(|m| m.file_type().is_symlink());
        linked.insert(dir.into(), is);
        is
    }

    /// Whether a path, as `relative` gives it, is one outside the root.
    pub fn is_outside(&self, path: &str) -> bool {
        self.outside && is_full(path)
    }

    /// A path as the workspace names it: an absolute one inside the root loses the root, and one outside is given in
    /// full where it may be named.
    pub fn relative(&self, name: &str) -> String {
        if !self.outside {
            return self.inside(name);
        }
        if let Some(path) = outside(self.root, name) {
            return path;
        }
        // `outside` alone says what lies outside, to the one who judges a call too: what it takes for a name inside
        // (`.//etc/hosts`, `./~/x`) must not read as the other kind here, or when it is looked at again
        let inside = self.inside(name);
        match is_full(&inside) || outside(self.root, &inside).is_some() {
            true => format!("./{inside}"),
            false => inside,
        }
    }

    fn inside(&self, name: &str) -> String {
        use std::path::Component;
        let on_drive = cfg!(windows).then(|| drive(name.trim())).flatten();
        let name = on_drive.as_deref().unwrap_or(name.trim());
        let path = Path::new(name);
        if path.is_absolute() {
            let real = real(path);
            for p in [Some(path), real.as_deref()].into_iter().flatten() {
                if let Ok(rel) = p.strip_prefix(self.root) {
                    let rel = rel.to_string_lossy();
                    return if rel.is_empty() {
                        ".".into()
                    } else {
                        rel.replace('\\', "/")
                    };
                }
            }
        }
        let parts: Option<Vec<_>> = path
            .components()
            .filter(|c| *c != Component::CurDir)
            .map(|c| match c {
                Component::Normal(part) => part.to_str(),
                Component::ParentDir => Some(".."),
                _ => None,
            })
            .collect();
        match parts {
            Some(parts) if parts.is_empty() => ".".into(),
            Some(parts) => parts.join("/"),
            None => name.trim_end_matches('/').into(),
        }
    }

    /// What a path that leads nowhere may have meant: `src/pkg/a.py` where there is `pkg/a.py`, or `tests/` for `test/`.
    fn guess(&self, rel: &str) -> Option<Found> {
        let alt = match rel.split_once('/') {
            Some(("src" | "lib" | "pkg" | "app", rest)) if !rest.is_empty() => rest.to_string(),
            Some(("tests", rest)) if !rest.is_empty() => format!("test/{rest}"),
            Some(("test", rest)) if !rest.is_empty() => format!("tests/{rest}"),
            None if rel == "tests" => "test".into(),
            None if rel == "test" => "tests".into(),
            _ => return None,
        };
        let full = crate::local_agent::confine_path(self.root, &alt).ok()?;
        if full.is_file() {
            return Some(Found::File(alt));
        }
        full.is_dir().then_some(Found::Dir(alt))
    }

    /// The file or folder a name means. A name that is not a path is looked for at the end of the listed ones, so
    /// `local_agent.rs` finds `cli/src/local_agent.rs` when there is only one.
    pub fn resolve(&self, name: &str) -> Option<Found> {
        let rel = self.relative(name);
        if rel == "." {
            return Some(Found::Dir(".".into()));
        }
        if self.is_outside(&rel) {
            return match std::fs::metadata(&rel).ok()? {
                m if m.is_dir() => Some(Found::Dir(rel)),
                m if m.is_file() => Some(Found::File(rel)),
                _ => None,
            };
        }
        if rel.contains(['*', '?']) {
            let re = glob(&rel);
            let hits: Vec<String> = self
                .list()
                .iter()
                .filter(|f| re.is_match(f.as_bytes()))
                .cloned()
                .collect();
            return (!hits.is_empty()).then_some(Found::Many(hits));
        }
        if let Ok(full) = crate::local_agent::confine_path(self.root, &rel) {
            if full.is_file() {
                return Some(Found::File(rel));
            }
            if full.is_dir() {
                return Some(Found::Dir(rel));
            }
        }
        if !rel.contains(['/', '.']) {
            return self.guess(&rel);
        }
        let tail = format!("/{rel}");
        let mut hits: Vec<String> = self.list().iter().filter(|f| f.ends_with(&tail)).cloned().collect();
        match hits.len() {
            0 => {
                if rel.contains('/') {
                    let mid = format!("/{rel}/");
                    let mut dirs: Vec<String> = self
                        .list()
                        .iter()
                        .filter_map(|f| f.find(&mid).map(|i| f[..i + mid.len() - 1].to_string()))
                        .collect();
                    dirs.sort();
                    dirs.dedup();
                    if dirs.len() == 1 {
                        return dirs.pop().map(Found::Dir);
                    }
                }
                self.guess(&rel)
            }
            1 => hits.pop().map(Found::File),
            _ => Some(Found::Many(hits)),
        }
    }

    /// Reads one named file. It must be UTF-8 text inside the workspace.
    pub fn load(&self, path: &str) -> Result<Arc<File>, String> {
        if let Some(file) = self.loaded.borrow().get(path) {
            return Ok(file.clone());
        }
        let file = Arc::new(File::new(path, self.read(path)?));
        self.loaded.borrow_mut().insert(path.into(), file.clone());
        Ok(file)
    }

    /// The folder a path is held to, and the path in it.
    fn based<'p>(&'p self, path: &'p str) -> Result<(&'p Path, &'p str), String> {
        if !self.is_outside(path) {
            return Ok((self.root, path));
        }
        unlinked(path)?;
        let (top, rest) = path.split_at(if cfg!(windows) { "C:/".len() } else { "/".len() });
        Ok((Path::new(top), rest))
    }

    /// The file itself, held to the workspace as `read` is: checked on the open file, not on its name.
    pub fn open(&self, path: &str) -> Result<std::fs::File, String> {
        use crate::local_agent::ConfinedRead;
        let (root, path) = self.based(path)?;
        crate::local_agent::open_confined_regular_file(root, path)
            .map(|(_, file)| file)
            .map_err(|why| match why {
                ConfinedRead::Denied(why) | ConfinedRead::NotFound(why) | ConfinedRead::Failed(why) => why,
                _ => "it cannot be read".into(),
            })
    }

    /// The file's text as it is on disk now.
    pub fn read(&self, path: &str) -> Result<String, String> {
        use crate::local_agent::ConfinedRead;
        if self.is_hidden(path) {
            return Err(self.prohibited(path));
        }
        let (root, path) = self.based(path)?;
        match crate::local_agent::read_confined_regular_file(root, path, Some(MAX_READ)) {
            ConfinedRead::Ok { content, .. } => Ok(content),
            ConfinedRead::Oversized => Err(format!("{path} is larger than {} MB", MAX_READ >> 20)),
            ConfinedRead::Denied(why) | ConfinedRead::NotFound(why) | ConfinedRead::Failed(why) => {
                Err(why.trim_start_matches("error reading ").to_string())
            }
        }
    }

    /// The listed files a scope names (all of them when it is empty). A path git ignores is read when it is named.
    pub fn scope(&self, names: &[String]) -> Result<Vec<String>, String> {
        if names.is_empty() {
            return Ok(self.list().to_vec());
        }
        let mut out = Vec::new();
        for name in names {
            match self.resolve(name) {
                Some(Found::File(f)) if self.is_hidden(&f) => return Err(self.prohibited(&f)),
                Some(Found::Dir(d)) if self.is_outside(&d) && self.is_hidden(&d) => return Err(self.prohibited(&d)),
                Some(Found::File(f)) => out.push(f),
                Some(Found::Many(f)) => out.extend(f),
                Some(Found::Dir(d)) if d == "." => out.extend(self.list().iter().cloned()),
                Some(Found::Dir(d)) if self.is_outside(&d) => {
                    let prefix = format!("{}/", d.trim_end_matches('/'));
                    let files = listed(&unlinked(&d)?, &prefix);
                    out.extend(files.into_iter().filter(|f| !self.is_hidden(f)));
                }
                Some(Found::Dir(d)) => {
                    let prefix = format!("{d}/");
                    let listed: Vec<String> = self.list().iter().filter(|f| f.starts_with(&prefix)).cloned().collect();
                    if listed.is_empty() {
                        out.extend(
                            walk(&self.root.join(&d), &prefix)
                                .into_iter()
                                .filter(|f| !self.is_hidden(f)),
                        );
                    } else {
                        out.extend(listed);
                    }
                }
                None => return Err(format!("no path '{name}'{}", self.nearest(name))),
            }
        }
        out.sort();
        out.dedup();
        Ok(out)
    }

    /// Why a path names nothing here: `Err` when nothing could be made there either.
    pub fn missing(&self, name: &str) -> Result<String, String> {
        let rel = self.relative(name);
        if self.is_outside(&rel) {
            return Ok("no such file".into());
        }
        if Path::new(&rel)
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_) | std::path::Component::CurDir))
        {
            return Err("it is outside the folder worked in, and only what is under that can be reached".into());
        }
        Ok(format!("no such file{}", self.nearest(name)))
    }

    /// Up to three listed files a wrong path may have meant, as `; close: a, b`.
    pub fn nearest(&self, name: &str) -> String {
        let want = name.rsplit('/').next().unwrap_or(name).to_lowercase();
        let stem = want.split('.').next().unwrap_or(&want).to_string();
        let list = self.list();
        let mut close: Vec<(usize, &String)> = list
            .iter()
            .filter_map(|f| {
                let base = f.rsplit('/').next().unwrap_or(f).to_lowercase();
                let score = if base == want {
                    0
                } else if stem.len() > 2 && base.contains(&stem) {
                    1
                } else if super::misspelt(base.split('.').next().unwrap_or(&base), &stem) {
                    2
                } else {
                    return None;
                };
                Some((score, f))
            })
            .collect();
        close.sort();
        match close.len() {
            0 => String::new(),
            _ => {
                let names: Vec<&str> = close.iter().take(3).map(|(_, f)| f.as_str()).collect();
                format!("; close: {}", names.join(", "))
            }
        }
    }

    /// Runs `f` over the text files in `paths` on every core and keeps what it returns, in path order.
    pub fn scan<T: Send>(&self, paths: &[String], f: impl Fn(&str, &[u8]) -> Option<T> + Sync) -> Vec<T> {
        let workers = std::thread::available_parallelism().map_or(4, |n| n.get()).min(16);
        let (root, hidden) = (self.root, self.hidden);
        let next = std::sync::atomic::AtomicUsize::new(0);
        let mut out: Vec<(usize, T)> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..workers.min(paths.len().div_ceil(8)).max(1))
                .map(|_| {
                    scope.spawn(|| {
                        let mut kept = Vec::new();
                        loop {
                            let from = next.fetch_add(16, std::sync::atomic::Ordering::Relaxed);
                            if from >= paths.len() {
                                return kept;
                            }
                            for (i, path) in paths.iter().enumerate().skip(from).take(16) {
                                // the text of a PDF is not in its bytes
                                if super::view::is_pdf(path) || path_is_hidden(root, hidden, path) {
                                    continue;
                                }
                                let full = root.join(path);
                                // a link is not followed: it could lead outside the workspace
                                let plain = std::fs::symlink_metadata(&full)
                                    .is_ok_and(|m| m.file_type().is_file() && m.len() <= MAX_SEARCHED);
                                if !plain {
                                    continue;
                                }
                                let Ok(bytes) = std::fs::read(&full) else { continue };
                                if bytes.iter().take(4096).any(|b| *b == 0) {
                                    continue;
                                }
                                if let Some(t) = f(path, &bytes) {
                                    kept.push((i, t));
                                }
                            }
                        }
                    })
                })
                .collect();
            handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
        });
        out.sort_by_key(|(i, _)| *i);
        out.into_iter().map(|(_, t)| t).collect()
    }

    /// Every match in `paths`: the file, and the byte offset of each match.
    pub fn grep(&self, re: &Regex, paths: &[String]) -> Vec<(File, Vec<usize>)> {
        self.scan(paths, |path, bytes| {
            let first = re.find(bytes)?.start();
            let text = String::from_utf8(bytes.to_vec()).ok()?;
            let mut hits = vec![first];
            hits.extend(re.find_iter(text.as_bytes()).skip(1).map(|m| m.start()));
            Some((File::new(path, text), hits))
        })
    }

    /// Files that declare `name` (`go`, `Foo::go`), with the matching symbols.
    pub fn defining(&self, name: &str, paths: &[String]) -> Vec<(File, Vec<usize>)> {
        let last = name.rsplit(['.', ':']).next().unwrap_or(name).trim_end_matches("()");
        if last.is_empty() {
            return Vec::new();
        }
        let re = word(last);
        self.scan(paths, |path, bytes| {
            if matches!(Lang::of(path), Lang::Other | Lang::Markdown | Lang::Yaml | Lang::Toml) || !re.is_match(bytes) {
                return None;
            }
            let file = File::new(path, String::from_utf8(bytes.to_vec()).ok()?);
            let hits = code::named(file.symbols(), name);
            (!hits.is_empty()).then_some((file, hits))
        })
    }
}

fn path_is_hidden(root: &Path, hidden: Option<&Hidden>, path: &str) -> bool {
    let Some(h) = hidden else {
        return false;
    };
    let norm = path.trim().replace('\\', "/");
    let norm = norm.trim_start_matches("./");
    if h(path) || (norm != path && h(norm)) {
        return true;
    }
    let Some(resolved) = real(&root.join(path)) else {
        return false;
    };
    let rel = resolved.strip_prefix(root).ok().map(Path::to_path_buf).or_else(|| {
        canonical(root)
            .ok()
            .and_then(|canon| resolved.strip_prefix(&canon).ok().map(Path::to_path_buf))
    });
    rel.is_some_and(|r| {
        let spelled = r.to_string_lossy().replace('\\', "/");
        !spelled.is_empty() && h(&spelled)
    })
}

/// `name` as a whole word.
pub fn word(name: &str) -> Regex {
    let edge = |c: Option<char>| {
        if c.is_some_and(|c| c.is_alphanumeric() || c == '_') {
            r"\b"
        } else {
            ""
        }
    };
    let re = format!(
        "{}{}{}",
        edge(name.chars().next()),
        regex::escape(name),
        edge(name.chars().next_back())
    );
    Regex::new(&re).unwrap_or_else(|_| Regex::new("$^").expect("a pattern that matches nothing"))
}

fn glob(pattern: &str) -> Regex {
    let mut re = String::from("^");
    // a bare `*.rs` means one anywhere, as a search tool takes it
    if !pattern.contains('/') {
        re.push_str("(?:.*/)?");
    }
    let mut rest = pattern;
    while let Some(c) = rest.chars().next() {
        if let Some(r) = rest.strip_prefix("**/") {
            re.push_str("(?:.*/)?");
            rest = r;
            continue;
        }
        if let Some(r) = rest.strip_prefix("**") {
            re.push_str(".*");
            rest = r;
            continue;
        }
        match c {
            '*' => re.push_str("[^/]*"),
            '?' => re.push_str("[^/]"),
            c => re.push_str(&regex::escape(c.encode_utf8(&mut [0; 4]))),
        }
        rest = &rest[c.len_utf8()..];
    }
    re.push('$');
    Regex::new(&re).unwrap_or_else(|_| Regex::new("$^").expect("a pattern that matches nothing"))
}

fn walk(dir: &Path, prefix: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut todo: Vec<(PathBuf, String)> = vec![(dir.to_path_buf(), prefix.to_string())];
    while let Some((dir, prefix)) = todo.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if kind.is_dir() && !name.starts_with('.') && !SKIPPED_DIRS.contains(&name.as_str()) {
                todo.push((entry.path(), format!("{prefix}{name}/")));
            } else if kind.is_file() {
                out.push(format!("{prefix}{name}"));
            }
            if out.len() >= MAX_FILES {
                return out;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_and_spans() {
        let f = File::new("a.txt", "one\ntwo\r\n\nfour".into());
        assert_eq!(
            (f.len(), f.line(2), f.line(3), f.line(4), f.line(5)),
            (4, "two", "", "four", "")
        );
        assert_eq!(&f.text[f.span(2, 3)], "two\r\n\n");
        assert_eq!(&f.text[f.span(4, 9)], "four");
        assert_eq!((f.line_at(0), f.line_at(4), f.line_at(10)), (1, 2, 4));
        assert_eq!(File::new("a", "x\n".into()).len(), 1);
        assert_eq!(File::new("a", String::new()).len(), 0);
    }

    #[test]
    fn globs() {
        let ok = |g: &str, p: &str| glob(g).is_match(p.as_bytes());
        assert!(ok("*.rs", "cli/src/a.rs") && ok("cli/**/*.rs", "cli/a.rs") && ok("cli/**/*.rs", "cli/src/x/a.rs"));
        assert!(!ok("cli/*.rs", "cli/src/a.rs") && !ok("*.rs", "a.rsx"));
    }

    #[test]
    fn test_paths() {
        assert!(is_test_path("cli/tests/a.rs") && is_test_path("src/test_a.py") && is_test_path("a/b.test.ts"));
        assert!(!is_test_path("src/latest.rs") && !is_test_path("src/contest_a.py"));
    }

    #[cfg(unix)]
    #[test]
    fn hidden_matches_symlinks_non_normalized_paths_and_case_aliases() {
        let dir = std::env::temp_dir().join(format!("ringo-tree-hidden-{}", crate::task::request_id()));
        std::fs::create_dir_all(dir.join("secrets")).unwrap();
        std::fs::write(dir.join("public.txt"), "visible\n").unwrap();
        std::fs::write(dir.join("secret.txt"), "hidden-alpha\n").unwrap();
        std::fs::write(dir.join("secrets/token.txt"), "hidden-beta\n").unwrap();
        std::os::unix::fs::symlink("secret.txt", dir.join("alias.txt")).unwrap();
        std::os::unix::fs::symlink("secrets", dir.join("dir_alias")).unwrap();

        std::os::unix::fs::symlink("secret.txt", dir.join(" alias ")).unwrap();
        let root = canonical(&dir).unwrap();
        let hidden = |p: &str| p == "secret.txt" || p.starts_with("secrets/");
        let tree = Tree::new(&root, Some(&hidden));

        assert!(!tree.is_hidden("public.txt"));
        for path in [
            "secret.txt",
            "./secret.txt",
            "alias.txt",
            " alias ",
            "secrets/./token.txt",
            "secrets//token.txt",
            "dir_alias/token.txt",
        ] {
            assert!(tree.is_hidden(path), "expected hidden: {path}");
        }
        if dir.join("SECRET.TXT").exists() {
            assert!(tree.is_hidden("SECRET.TXT"), "expected case alias to be hidden");
        }

        let scanned = tree.scan(
            &[
                "public.txt".into(),
                "./secret.txt".into(),
                "secrets/./token.txt".into(),
                "dir_alias/token.txt".into(),
            ],
            |path, _| Some(path.to_string()),
        );
        assert_eq!(scanned, vec!["public.txt".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_handles_guessed_prefixes_test_dir_swap_and_nested_dir() {
        let dir = std::env::temp_dir().join(format!("ringo-tree-resolve-{}", crate::task::request_id()));
        std::fs::create_dir_all(dir.join("pkg")).unwrap();
        std::fs::create_dir_all(dir.join("test")).unwrap();
        std::fs::create_dir_all(dir.join("apps/web/components")).unwrap();
        std::fs::write(dir.join("pkg/app.py"), "x = 1\n").unwrap();
        std::fs::write(dir.join("test/test_app.py"), "def test_x(): pass\n").unwrap();
        std::fs::write(dir.join("apps/web/components/btn.ts"), "export const b = 1;\n").unwrap();
        let root = canonical(&dir).unwrap();
        let tree = Tree::new(&root, None);

        // Guessed `src/` prefix stripped when `pkg/app.py` exists
        assert!(matches!(tree.resolve("src/pkg/app.py"), Some(Found::File(p)) if p == "pkg/app.py"));
        // `tests/` swapped to `test/`
        assert!(matches!(tree.resolve("tests/test_app.py"), Some(Found::File(p)) if p == "test/test_app.py"));
        assert!(matches!(tree.resolve("tests"), Some(Found::Dir(d)) if d == "test"));
        // a file whose path ends in the name is a better match than a guess
        std::fs::create_dir_all(dir.join("cli/src")).unwrap();
        std::fs::write(dir.join("cli/src/main.py"), "").unwrap();
        std::fs::write(dir.join("main.py"), "").unwrap();
        let tree = Tree::new(&root, None);
        assert!(matches!(tree.resolve("src/main.py"), Some(Found::File(p)) if p == "cli/src/main.py"));
        // Unique nested directory suffix match
        assert!(matches!(tree.resolve("web/components"), Some(Found::Dir(d)) if d == "apps/web/components"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
