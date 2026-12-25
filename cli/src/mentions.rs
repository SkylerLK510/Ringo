//! `@file`, `@dir` and `@diff` in a line the owner typed. The path is sent, not the text, unless a line range or a
//! small diff asks for it. Only the owner's own words are expanded: never a reply, a `{#N}` handoff, or the text a
//! mention itself brought in.

use crate::snapshot::{STORE_BYTES, STORE_FILES, git_raw};
use crate::workbench::sight::is_secret;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Everything mentions add to one line stays under this.
pub const MAX_ADDED: usize = 32 * 1024;
/// A longer file is not read to its end to count its lines or find a range: the screen waits for this.
const MAX_READ: usize = 32 * 1024 * 1024;
/// The id of git's empty tree: what a repository without a commit is compared with.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
/// A folder listing names this many entries at most.
const DIR_NAMES: usize = 200;

#[derive(Debug)]
pub struct Expanded {
    /// The owner's line, unchanged, then what the mentions add. The line alone when nothing was mentioned.
    pub text: String,
    /// What to show under the message: what was added and its size. None when nothing was added.
    pub note: Option<String>,
}

/// Expand mentions in `prompt`. `agents` are names that always win over a file of the same name.
pub fn expand(prompt: &str, repo: &Path, git: bool, agents: &[&str]) -> Result<Expanded, String> {
    let tokens = tokens(prompt);
    if tokens.is_empty() {
        return Ok(Expanded {
            text: prompt.to_string(),
            note: None,
        });
    }
    let root = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let mut added = String::new();
    let mut named = Vec::new();
    let mut left_out = Vec::new();
    for token in tokens {
        if is_agent(&token.path, agents) {
            continue;
        }
        match resolve(&token, &root, git)? {
            None => {}
            Some(piece) => {
                let room = MAX_ADDED.saturating_sub(added.len());
                if piece.body.is_empty() || piece.body.len() > room {
                    left_out.push(piece.label.clone());
                    continue;
                }
                if !added.is_empty() {
                    added.push('\n');
                }
                added.push_str(&piece.body);
                named.push(format!("{} ({} bytes)", piece.label, piece.body.len()));
            }
        }
    }
    if added.is_empty() && left_out.is_empty() {
        return Ok(Expanded {
            text: prompt.to_string(),
            note: None,
        });
    }
    let mut text = prompt.to_string();
    if !added.is_empty() {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str("\n--- mentioned ---\n");
        text.push_str(&added);
        if !added.ends_with('\n') {
            text.push('\n');
        }
        text.push_str("---\n");
    }
    let mut note = if named.is_empty() {
        String::new()
    } else {
        format!("  mentions add {} bytes: {}", added.len(), named.join(", "))
    };
    if !left_out.is_empty() {
        if !note.is_empty() {
            note.push('\n');
        }
        note.push_str(&format!(
            "  mentions left out (too large to add): {}",
            left_out.join(", ")
        ));
    }
    Ok(Expanded { text, note: Some(note) })
}

struct Token {
    path: String,
    start: Option<usize>,
    end: Option<usize>,
}

struct Piece {
    label: String,
    body: String,
}

fn is_agent(path: &str, agents: &[&str]) -> bool {
    let name = path.trim_end_matches(PUNCT);
    name == "auto" || name == "all" || agents.contains(&name)
}

#[cfg(test)]
thread_local! {
    static SWAP: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn after_open() {
    SWAP.with(|slot| {
        if let Some(swap) = slot.borrow_mut().take() {
            swap();
        }
    });
}

/// `@` words that stand after a space or at the start, outside fenced code and inline code.
fn tokens(prompt: &str) -> Vec<Token> {
    let bytes = prompt.as_bytes();
    let mut found = Vec::new();
    let mut fence: Option<(u8, usize)> = None;
    let mut i = 0;
    let mut line_start = 0;
    while i < bytes.len() {
        if i == line_start || (i > 0 && bytes[i - 1] == b'\n') {
            let line_end = bytes[i..]
                .iter()
                .position(|b| *b == b'\n')
                .map_or(bytes.len(), |n| i + n);
            if let Some((c, n, bare)) = fence_of(&bytes[i..line_end]) {
                match fence {
                    None => fence = Some((c, n)),
                    Some((open, len)) if c == open && n >= len && bare => fence = None,
                    _ => {}
                }
                i = if line_end < bytes.len() {
                    line_end + 1
                } else {
                    bytes.len()
                };
                line_start = i;
                continue;
            }
            if fence.is_some() {
                i = if line_end < bytes.len() {
                    line_end + 1
                } else {
                    bytes.len()
                };
                line_start = i;
                continue;
            }
        }
        if bytes[i] == b'`' {
            i += 1;
            while i < bytes.len() && bytes[i] != b'`' && bytes[i] != b'\n' {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'@'
            && (i == 0 || bytes[i - 1].is_ascii_whitespace())
            && let Some((token, next)) = read_token(prompt, i)
        {
            found.push(token);
            i = next;
            continue;
        }
        i += 1;
    }
    found
}

fn fence_of(line: &[u8]) -> Option<(u8, usize, bool)> {
    let line = line.trim_ascii_end();
    let indent = line.iter().take_while(|b| **b == b' ').count();
    if indent > 3 {
        return None;
    }
    let rest = &line[indent..];
    let c = *rest.first().filter(|c| matches!(**c, b'`' | b'~'))?;
    let n = rest.iter().take_while(|b| **b == c).count();
    (n >= 3).then_some((c, n, rest.len() == n))
}

fn read_token(prompt: &str, at: usize) -> Option<(Token, usize)> {
    let rest = &prompt[at + 1..];
    if rest.is_empty() {
        return None;
    }
    let (raw, end) = if let Some(q) = rest.chars().next().filter(|c| *c == '"' || *c == '\'') {
        let close = rest[1..].find(q)?;
        (rest[1..1 + close].to_string(), at + 1 + 1 + close + 1)
    } else {
        let n = rest
            .char_indices()
            .find(|(_, c)| c.is_whitespace())
            .map_or(rest.len(), |(i, _)| i);
        if n == 0 {
            return None;
        }
        (rest[..n].to_string(), at + 1 + n)
    };
    let (path, start, end_line) = split_range(&raw);
    Some((
        Token {
            path,
            start,
            end: end_line,
        },
        end,
    ))
}

fn split_range(raw: &str) -> (String, Option<usize>, Option<usize>) {
    // a sentence can end right after the range: `@lib.rs:4-6,`
    let Some((path, range)) = raw.trim_end_matches(PUNCT).rsplit_once(':') else {
        return (raw.to_string(), None, None);
    };
    if path.is_empty() || range.is_empty() {
        return (raw.to_string(), None, None);
    }
    if let Some((a, b)) = range.split_once('-') {
        if let (Ok(start), Ok(end)) = (a.parse::<usize>(), b.parse::<usize>())
            && start > 0
            && end >= start
        {
            return (path.to_string(), Some(start), Some(end));
        }
    } else if let Ok(line) = range.parse::<usize>()
        && line > 0
    {
        return (path.to_string(), Some(line), Some(line));
    }
    (raw.to_string(), None, None)
}

const PUNCT: [char; 11] = ['.', ',', ';', ':', '!', '?', ')', ']', '}', '\'', '"'];

fn trim_punct(name: &str) -> String {
    name.trim_end_matches(PUNCT).to_string()
}

/// Whether `line` starts with a mention of something: `@diff`, or a file or folder in `repo`.
pub fn starts_with_one(line: &str, repo: &Path) -> bool {
    line.starts_with('@')
        && read_token(line, 0).is_some_and(|(token, _)| is_diff(&token.path) || find(&token.path, repo).is_some())
}

fn is_diff(path: &str) -> bool {
    path.trim_end_matches(PUNCT) == "diff"
}

/// What a mention names in the project, if it is there: the name and its path.
fn find(named: &str, root: &Path) -> Option<(String, PathBuf)> {
    [named.to_string(), trim_punct(named)]
        .into_iter()
        .filter(|name| !name.is_empty())
        .map(|name| (name.clone(), root.join(name)))
        .find(|(_, path)| path.exists() || path.is_symlink())
}

fn resolve(token: &Token, root: &Path, git: bool) -> Result<Option<Piece>, String> {
    if is_diff(&token.path) {
        return diff(root, git).map(Some);
    }
    let Some((named, candidate)) = find(&token.path, root) else {
        return Ok(None);
    };
    let opened = open_checked(&candidate, root)?;
    if opened.secret {
        return Err(format!("{} is a secret file, so it cannot be mentioned", token.path));
    }
    if opened.dir {
        if nested_git(&opened.real, root) {
            return Err(format!(
                "{} is a git project of its own, so it cannot be mentioned",
                token.path
            ));
        }
        return Ok(Some(list_dir(&opened, &named)?));
    }
    if !opened.is_file {
        return Err(format!("{named} is not a file or a folder"));
    }
    if nested_git(opened.real.parent().unwrap_or(root), root) {
        return Err(format!(
            "{named} is inside a git project of its own, so it cannot be mentioned"
        ));
    }
    let token = Token {
        path: named,
        start: token.start,
        end: token.end,
    };
    file_piece(opened, &token)
}

fn open_checked(path: &Path, root: &Path) -> Result<OpenedFile, String> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(_) if path.is_dir() => {
            // Windows cannot open a folder as a file; still resolve and check what the path names.
            let real = path.canonicalize().map_err(|e| format!("{}: {e}", path.display()))?;
            if !real.starts_with(root) {
                return Err(format!(
                    "{} resolves outside the project, so it cannot be mentioned",
                    path.display()
                ));
            }
            return Ok(OpenedFile {
                file: None,
                real: real.clone(),
                dir: true,
                is_file: false,
                secret: is_secret(&real),
            });
        }
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let meta = file.metadata().map_err(|e| e.to_string())?;
    #[cfg(test)]
    after_open();
    let real = real_path(&file, path)?;
    if !real.starts_with(root) {
        return Err(format!(
            "{} resolves outside the project, so it cannot be mentioned",
            path.file_name().unwrap_or(path.as_os_str()).to_string_lossy()
        ));
    }
    // Open first, then check what was opened: a link swapped after the open no longer names this inode.
    if let Ok(canon) = path.canonicalize()
        && let Ok(now) = fs::metadata(&canon)
        && !same_file(&meta, &now)
    {
        return Err(format!(
            "{} changed while it was being opened, so it cannot be mentioned",
            path.display()
        ));
    }
    Ok(OpenedFile {
        file: Some(file),
        real: real.clone(),
        dir: meta.is_dir(),
        is_file: meta.is_file(),
        secret: is_secret(&real),
    })
}

struct OpenedFile {
    /// None for a folder on Windows, which cannot be opened as a file.
    file: Option<File>,
    real: PathBuf,
    dir: bool,
    is_file: bool,
    secret: bool,
}

fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        a.len() == b.len() && a.modified().ok() == b.modified().ok()
    }
}

#[cfg_attr(windows, allow(unused_variables))]
fn real_path(file: &File, fallback: &Path) -> Result<PathBuf, String> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::io::AsRawFd;
        let mut buf = vec![0u8; libc::PATH_MAX as usize];
        let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) };
        if rc != -1 {
            let n = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
            if let Ok(s) = std::str::from_utf8(&buf[..n]) {
                return Ok(PathBuf::from(s));
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        if let Ok(p) = fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())) {
            return Ok(p);
        }
    }
    fallback
        .canonicalize()
        .map_err(|e| format!("{}: {e}", fallback.display()))
}

fn nested_git(path: &Path, root: &Path) -> bool {
    let mut cur = path.to_path_buf();
    loop {
        if cur != root && cur.join(".git").exists() {
            return true;
        }
        if cur == root || !cur.starts_with(root) {
            return false;
        }
        if !cur.pop() {
            return false;
        }
    }
}

fn file_piece(opened: OpenedFile, token: &Token) -> Result<Option<Piece>, String> {
    let Some(mut file) = opened.file else { return Ok(None) };
    let lines = match count_lines(&mut file)? {
        (lines, true) => format!("{lines} lines"),
        (lines, false) => format!("more than {lines} lines"),
    };
    let shown = token.path.trim_start_matches("./");
    if let (Some(start), Some(end)) = (token.start, token.end) {
        let Ok(text) = read_lines(&mut file, start, end) else {
            return Ok(Some(Piece {
                label: format!("{shown}:{start}-{end}"),
                body: String::new(),
            }));
        };
        let body = format!("The owner means {shown} lines {start}-{end} ({lines} in the file):\n{text}")
            .replace("[image:", "[image :");
        return Ok(Some(Piece {
            label: format!("{shown}:{start}-{end}"),
            body,
        }));
    }
    Ok(Some(Piece {
        label: shown.to_string(),
        body: format!("The owner means {shown} ({lines})."),
    }))
}

/// The lines in the file, and whether that is all of them.
fn count_lines(file: &mut File) -> Result<(usize, bool), String> {
    file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let mut buf = [0u8; 8192];
    let mut lines = 0usize;
    let mut read = 0usize;
    let mut last = b'\n';
    let mut any = false;
    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        any = true;
        lines += buf[..n].iter().filter(|b| **b == b'\n').count();
        last = buf[n - 1];
        read += n;
        if read >= MAX_READ {
            return Ok((lines, false));
        }
    }
    if any && last != b'\n' {
        lines += 1;
    }
    Ok((lines, true))
}

fn read_lines(file: &mut File, start: usize, end: usize) -> Result<String, String> {
    let text = read_lines_inner(file, start, end)?;
    if text.len() > MAX_ADDED {
        return Err("over the mention size limit".into());
    }
    Ok(text)
}

fn read_lines_inner(file: &mut File, start: usize, end: usize) -> Result<String, String> {
    file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    file.take((MAX_ADDED + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    // a huge file is not read whole: walk line by line with a cap on the slice we keep
    if buf.len() > MAX_ADDED {
        file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        return read_lines_stream(file, start, end);
    }
    let text = String::from_utf8_lossy(&buf);
    let mut out = String::new();
    for (i, line) in text.lines().enumerate() {
        let n = i + 1;
        if n >= start && n <= end {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(line);
        }
        if n > end {
            break;
        }
    }
    Ok(out)
}

fn read_lines_stream(file: &mut File, start: usize, end: usize) -> Result<String, String> {
    let mut buf = [0u8; 8192];
    let mut line = 1usize;
    let mut cur = Vec::new();
    let mut out = String::new();
    let mut kept = 0usize;
    let mut read = 0usize;
    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        read += n;
        if read > MAX_READ {
            return Err("too far into the file".into());
        }
        for &b in &buf[..n] {
            if b == b'\n' {
                if line >= start && line <= end {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    let piece = String::from_utf8_lossy(&cur);
                    kept += piece.len();
                    if kept > MAX_ADDED {
                        return Err("over the mention size limit".into());
                    }
                    out.push_str(&piece);
                }
                cur.clear();
                line += 1;
                if line > end {
                    return Ok(out);
                }
            } else if line >= start && line <= end {
                cur.push(b);
                if cur.len() > MAX_ADDED {
                    return Err("over the mention size limit".into());
                }
            }
        }
    }
    if !cur.is_empty() && line >= start && line <= end {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&String::from_utf8_lossy(&cur));
    }
    Ok(out)
}

fn list_dir(opened: &OpenedFile, shown: &str) -> Result<Piece, String> {
    let mut names = Vec::new();
    let mut extra = 0usize;
    let mut entries: Vec<_> = fs::read_dir(&opened.real)
        .map_err(|e| format!("{}: {e}", opened.real.display()))?
        .flatten()
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        if is_secret(&path) {
            continue;
        }
        if names.len() >= DIR_NAMES {
            extra += 1;
            continue;
        }
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    let mut body = format!("The owner means {shown}: {}", names.join(", "));
    if extra > 0 {
        body.push_str(&format!(" and {extra} more"));
    }
    Ok(Piece {
        label: shown.to_string(),
        body,
    })
}

fn diff(root: &Path, git: bool) -> Result<Piece, String> {
    if !git {
        return Err("@diff needs a git project".into());
    }
    let born = git_raw(root, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_ok();
    let base = if born { "HEAD" } else { EMPTY_TREE };
    // `--no-renames`: a renamed file is listed under its old name too, so a secret one is left out by it
    let names = git_raw(root, &["diff", "--no-renames", "--name-only", "-z", base])?;
    let mut skipped = Vec::new();
    for name in names.split(|b| *b == 0).filter(|n| !n.is_empty()) {
        let shown = String::from_utf8_lossy(name);
        if is_secret(&root.join(shown.as_ref())) {
            skipped.push(shown.into_owned());
        }
    }
    // The secret files are named, not the rest: a long list of changed files would not fit in a command line.
    let left_out: Vec<String> = skipped
        .iter()
        .map(|name| format!(":(top,exclude,literal){name}"))
        .collect();
    let mut diff_args = vec![
        "diff",
        "--no-renames",
        "--no-ext-diff",
        "--no-textconv",
        base,
        "--",
        ":/",
    ];
    diff_args.extend(left_out.iter().map(String::as_str));
    let patch = git_raw(root, &diff_args)?;
    let untracked = git_raw(root, &["ls-files", "-z", "--others", "--exclude-standard"]).unwrap_or_default();
    let untracked = untracked
        .split(|b| *b == 0)
        .filter(|n| !n.is_empty())
        .map(|n| String::from_utf8_lossy(n).into_owned())
        .filter(|n| !is_secret(&root.join(n)))
        .collect::<Vec<_>>()
        .join("\n");
    let mut body = String::new();
    if patch.len() + untracked.len() <= MAX_ADDED && std::str::from_utf8(&patch).is_ok() {
        body.push_str("The owner means the uncommitted changes:\n");
        body.push_str(&String::from_utf8_lossy(&patch));
        if !untracked.is_empty() {
            body.push_str("\nUntracked:\n");
            body.push_str(&untracked);
        }
    } else {
        body.push_str("The owner means the uncommitted changes (too large to include whole):\n");
        let stat = git_raw(root, &["diff", "--no-renames", "--numstat", base]).unwrap_or_default();
        body.push_str(&String::from_utf8_lossy(&stat));
        if !untracked.is_empty() {
            body.push_str("Untracked:\n");
            body.push_str(&untracked);
        }
    }
    if !skipped.is_empty() {
        body.push_str(&format!("\nSecret files left out: {}", skipped.join(", ")));
    }
    Ok(Piece {
        label: "@diff".into(),
        body: body.replace("[image:", "[image :"),
    })
}

/// Names the `@` menu can offer. Git projects use `git ls-files`; elsewhere the walk stops at the undo-store limit.
pub fn list_names(repo: &Path, git: bool) -> Vec<String> {
    let mut names = if git {
        git_raw(repo, &["ls-files", "-z", "--cached", "--others", "--exclude-standard"])
            .ok()
            .map(|b| {
                b.split(|c| *c == 0)
                    .filter(|n| !n.is_empty())
                    .map(|n| String::from_utf8_lossy(n).into_owned())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    } else {
        walk(repo)
    };
    names.retain(|n| !is_secret(&repo.join(n)));
    names.sort();
    names.dedup();
    names
}

fn walk(root: &Path) -> Vec<String> {
    let mut names = Vec::new();
    let mut files = 0u64;
    let mut bytes = 0u64;
    let mut todo = vec![root.to_path_buf()];
    while let Some(dir) = todo.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                if entry.file_name() == ".git" {
                    continue;
                }
                todo.push(path);
            } else if kind.is_file() {
                files += 1;
                bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
                if files > STORE_FILES || bytes > STORE_BYTES {
                    return names;
                }
                if let Ok(rel) = path.strip_prefix(root) {
                    names.push(rel.to_string_lossy().replace('\\', "/"));
                }
            }
        }
    }
    names
}

/// Menu rows for `@` after the agents: `@diff`, then files and folders that match.
pub fn menu_rows(word: &str, names: &[String]) -> Vec<(String, String, String)> {
    if !word.starts_with('@') {
        return Vec::new();
    }
    let prefix = &word[1..];
    let mut rows = Vec::new();
    if "diff".starts_with(prefix) || prefix == "diff" {
        rows.push(("@diff ".into(), "@diff".into(), "the uncommitted changes".into()));
    }
    for name in names {
        let shown = if name.contains(' ') {
            format!("@\"{name}\"")
        } else {
            format!("@{name}")
        };
        if shown[1..].starts_with(prefix) || name.starts_with(prefix) {
            rows.push((format!("{shown} "), shown, "a file or folder in this project".into()));
        }
        if rows.len() > 200 {
            break;
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn repo(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ringo-mentions-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn agents() -> [&'static str; 2] {
        ["claude", "codex"]
    }

    #[test]
    fn a_file_sends_its_path_and_line_count_not_its_text() {
        let r = repo("file");
        fs::write(r.join("lib.rs"), "one\ntwo\nthree\n").unwrap();
        let got = expand("look at @lib.rs please", &r, false, &agents()).unwrap();
        assert!(got.text.starts_with("look at @lib.rs please"));
        assert!(got.text.contains("The owner means lib.rs (3 lines)."));
        assert!(!got.text.contains("one\ntwo"));
        assert!(got.note.unwrap().contains("lib.rs"));
    }

    #[test]
    fn a_line_range_sends_those_lines() {
        let r = repo("range");
        let text: String = (1..=10).map(|n| format!("line {n}\n")).collect();
        fs::write(r.join("lib.rs"), text).unwrap();
        let got = expand("see @lib.rs:4-6", &r, false, &agents()).unwrap();
        assert!(got.text.contains("line 4\nline 5\nline 6"));
        assert!(!got.text.contains("line 3\n"));
        assert!(!got.text.contains("line 7"));
    }

    #[test]
    fn punctuation_after_a_mention_is_not_part_of_it() {
        let r = repo("punct");
        fs::write(r.join("lib.rs"), "one\ntwo\nthree\n").unwrap();
        let got = expand("see @lib.rs:1-2, then stop", &r, false, &agents()).unwrap();
        assert!(got.text.contains("lib.rs lines 1-2") && got.text.contains("one\ntwo"));
        assert!(!got.text.contains("three"));
        assert_eq!(
            expand("ask @codex, now", &r, false, &agents()).unwrap().text,
            "ask @codex, now"
        );
        // a name that ends so is found all the same
        fs::write(r.join("Copy (1)"), "x\n").unwrap();
        let got = expand("see @\"Copy (1)\"", &r, false, &agents()).unwrap();
        assert!(got.text.contains("The owner means Copy (1) (1 lines)."), "{}", got.text);
        // nothing is named: not the project's own folder
        assert_eq!(expand("a @, b", &r, false, &agents()).unwrap().text, "a @, b");
    }

    #[test]
    fn a_line_may_start_with_a_mention() {
        let r = repo("starts");
        fs::write(r.join("my file.rs"), "x\n").unwrap();
        fs::write(r.join("lib.rs"), "x\n").unwrap();
        for line in [
            "@\"my file.rs\" explain",
            "@lib.rs, explain",
            "@lib.rs:1-1 explain",
            "@diff ok?",
        ] {
            assert!(starts_with_one(line, &r), "{line}");
        }
        for line in ["@nobody explain", "@", "@, hi", "see @lib.rs"] {
            assert!(!starts_with_one(line, &r), "{line}");
        }
    }

    #[test]
    fn a_folder_lists_at_most_200_names() {
        let r = repo("dir");
        fs::create_dir(r.join("src")).unwrap();
        for n in 0..5 {
            fs::write(r.join(format!("src/f{n}.rs")), "x").unwrap();
        }
        let got = expand("in @src/", &r, false, &agents()).unwrap();
        assert!(got.text.contains("f0.rs") && got.text.contains("f4.rs"));
    }

    #[test]
    fn an_agent_name_wins_over_a_file_of_that_name() {
        let r = repo("agent");
        fs::write(r.join("codex"), "I am a file\n").unwrap();
        let got = expand("@codex look", &r, false, &agents()).unwrap();
        assert_eq!(got.text, "@codex look");
        assert!(got.note.is_none());
        let file = expand("see @./codex", &r, false, &agents()).unwrap();
        assert!(file.text.contains("The owner means ./codex") || file.text.contains("The owner means codex"));
    }

    #[test]
    fn emails_scoped_packages_and_annotations_stay_as_typed() {
        let r = repo("plain");
        fs::write(r.join("lib.rs"), "x\n").unwrap();
        for line in ["mail me@example.com", "use @types/node", "see @Override"] {
            let got = expand(line, &r, false, &agents()).unwrap();
            assert_eq!(got.text, line);
        }
        let missing = expand("see @no-such.rs", &r, false, &agents()).unwrap();
        assert_eq!(missing.text, "see @no-such.rs");
    }

    #[test]
    fn a_line_without_mentions_is_unchanged() {
        let r = repo("plain-line");
        let line = "fix the flaky test";
        let got = expand(line, &r, false, &agents()).unwrap();
        assert_eq!(got.text, line);
        assert!(got.note.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_out_of_the_project_is_refused() {
        let r = repo("out");
        let outside = repo("out-secret");
        fs::write(outside.join("secret.md"), "SECRET\n").unwrap();
        std::os::unix::fs::symlink(outside.join("secret.md"), r.join("link.md")).unwrap();
        let err = expand("see @link.md", &r, false, &agents()).unwrap_err();
        assert!(err.contains("outside"), "{err}");
        assert!(!err.contains("SECRET"));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_swapped_after_open_is_refused() {
        let r = repo("swap");
        fs::write(r.join("inside.md"), "inside\n").unwrap();
        let outside = repo("swap-secret");
        fs::write(outside.join("secret.md"), "SECRET\n").unwrap();
        let target = r.join("inside.md");
        let secret = outside.join("secret.md");
        super::SWAP.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let _ = fs::remove_file(&target);
                std::os::unix::fs::symlink(&secret, &target).unwrap();
            }));
        });
        let err = expand("see @inside.md", &r, false, &agents()).unwrap_err();
        assert!(err.contains("changed") || err.contains("outside"), "{err}");
        assert!(!err.contains("SECRET"));
    }

    #[test]
    fn a_huge_file_is_not_sent_whole() {
        let r = repo("huge");
        let big = fs::File::create(r.join("big.txt")).unwrap();
        big.set_len(2 * 1024 * 1024).unwrap();
        let got = expand("see @big.txt", &r, false, &agents()).unwrap();
        assert!(got.text.contains("The owner means big.txt"));
        assert!(got.text.len() < 500, "{}", got.text.len());
    }

    #[test]
    fn bytes_that_are_not_utf8_still_mention_the_file() {
        let r = repo("bytes");
        fs::write(r.join("bin.rs"), b"ok\n\xff\xfe\n").unwrap();
        let got = expand("see @bin.rs", &r, false, &agents()).unwrap();
        assert!(got.text.contains("The owner means bin.rs"));
        let ranged = expand("see @bin.rs:1-2", &r, false, &agents()).unwrap();
        assert!(ranged.text.contains("ok"));
    }

    #[test]
    fn a_name_with_spaces_is_quoted() {
        let r = repo("spaces");
        fs::write(r.join("my file.rs"), "a\nb\n").unwrap();
        let got = expand("see @\"my file.rs\"", &r, false, &agents()).unwrap();
        assert!(got.text.contains("my file.rs"));
        assert!(got.text.contains("2 lines"));
    }

    #[test]
    fn at_words_in_code_are_not_mentions() {
        let r = repo("code");
        fs::write(r.join("lib.rs"), "secret-body\n").unwrap();
        let line = "see `@lib.rs` and\n```\n@lib.rs\n```\n";
        let got = expand(line, &r, false, &agents()).unwrap();
        assert_eq!(got.text, line);
        assert!(!got.text.contains("The owner means"));
    }

    #[test]
    fn a_nested_git_folder_is_refused() {
        let r = repo("nested");
        fs::create_dir_all(r.join("vendor/lib/.git")).unwrap();
        fs::write(r.join("vendor/lib/a.rs"), "x\n").unwrap();
        let err = expand("see @vendor/lib/", &r, false, &agents()).unwrap_err();
        assert!(err.contains("git project"), "{err}");
    }

    #[test]
    fn fifty_thousand_names_filter_without_scanning_the_disk() {
        let names: Vec<String> = (0..50_000).map(|n| format!("src/f{n}.rs")).collect();
        let start = std::time::Instant::now();
        let rows = menu_rows("@src/f499", &names);
        assert!(
            start.elapsed() < std::time::Duration::from_millis(200),
            "{:?}",
            start.elapsed()
        );
        assert!(!rows.is_empty());
    }

    #[test]
    fn diff_in_a_git_project() {
        let r = repo("diff");
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&r)
                .output()
                .unwrap()
        };
        git(&["init"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "t"]);
        fs::write(r.join("a.rs"), "one\n").unwrap();
        git(&["add", "a.rs"]);
        let unborn = expand("see @diff", &r, true, &agents()).unwrap();
        assert!(unborn.text.contains("+one"), "{}", unborn.text);
        git(&["commit", "-m", "init"]);
        fs::write(r.join("a.rs"), "two\n").unwrap();
        let got = expand("see @diff", &r, true, &agents()).unwrap();
        assert!(got.text.contains("uncommitted"), "{}", got.text);
        assert!(got.text.contains("-one\n+two"), "{}", got.text);
        // a rename shows both names, so neither side hides behind the other
        fs::write(r.join("a.rs"), "one\n").unwrap();
        git(&["mv", "a.rs", "b.rs"]);
        let moved = expand("see @diff", &r, true, &agents()).unwrap();
        assert!(
            moved.text.contains("--- a/a.rs") && moved.text.contains("+++ b/b.rs"),
            "{}",
            moved.text
        );
    }
}
