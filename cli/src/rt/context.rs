//! Ported from `context.py`: review material from a git repository, the change plus the unchanged code it depends
//! on. Deterministic (the same commits and budget give the same bytes), read-only (git object reads only) and
//! offline (GIT_NO_LAZY_FETCH=1; an incomplete partial clone is refused).
//!
//! Material, in order: the PR description, the three-dot diff, every changed file at head, the README at head, the
//! '=== <path> (unchanged, at head) ===' context blocks, then the '=== context manifest ==='.
//!
//! `python_symbols` runs CPython's `ast` through `python3` (one process per `build`, for every Python file of the
//! change): neither rustpython-parser nor tree-sitter-python gave CPython's names and owners on the standard
//! library, and the design review allows a native parser only with zero disagreements.

#![cfg_attr(not(unix), allow(unused_imports, dead_code))]

use crate::rt::{Error, Exc, Result, py};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::LazyLock;

/// Bytes of material, including the change itself and the manifest.
pub const BUDGET: i64 = 400_000;
/// An unchanged file up to this size goes in whole; a larger one as windows around matches.
pub const WHOLE_FILE: i64 = 16_000;
/// Lines of context above and below each match in a windowed file.
pub const WINDOW: i64 = 15;
/// Manifest lines per list before it summarizes the rest.
pub const LISTED: usize = 200;
/// Lines above and below each changed line in a windowed changed file (to be tuned by measurement).
pub const CHANGED_WINDOW: i64 = 25;
/// Lines above and below each changed line scanned for intra-file referenced identifiers.
pub const DEP_REF_WINDOW: i64 = 3;
/// Initial line target per referenced intra-file definition in compact mode.
pub const DEP_MAX_LINES: i64 = 40;
/// Line cap per referenced definition; a longer one is cut there and the manifest says so.
pub const DEP_EXPAND_MAX_LINES: i64 = 120;
/// Maximum referenced intra-file definitions included per file; past it the manifest says so.
pub const DEP_MAX_DEFS: usize = 12;
/// Maximum transitive intra-file dependency hops in compact mode.
pub const DEP_MAX_HOPS: usize = 3;
/// Auto mode re-widens windowed changed files through these, then to the whole file.
pub const REFILL_STEPS: [i64; 2] = [60, 150];
/// In windowed mode a longer line is cut to this many characters.
pub const LONG_LINE: usize = 1000;
/// Outline lines of one windowed changed file before it summarizes the rest.
pub const OUTLINE_LISTED: usize = 200;
/// 'structured' is opt-in and experimental: never chosen by 'auto', and recall against 'full' is not measured.
pub const MODES: [&str; 5] = ["auto", "full", "windowed", "structured", "compact"];
const DIFF_ESCAPE: &str = "!RINGO_B64! ";
/// Structured mode: an enclosing unit longer than this is windowed instead (not tuned yet).
pub const UNIT_LINES: i64 = 400;
/// Lock files and generated files (windowed mode): no file block, no diff section, only a stat line.
const LOCK_NAMES: [&str; 12] = [
    "Cargo.lock",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "poetry.lock",
    "uv.lock",
    "Pipfile.lock",
    "composer.lock",
    "Gemfile.lock",
    "go.sum",
    "flake.lock",
];
const GENERATED_SUFFIXES: [&str; 3] = [".min.js", ".min.css", ".map"];
/// In a file's first five lines.
const GENERATED_MARKS: [&str; 2] = ["@generated", "DO NOT EDIT"];
pub const READMES: [&str; 4] = ["README.md", "README.rst", "README.txt", "README"];
/// Changed prose names no symbols ('the function above...').
pub const PROSE: [&str; 5] = [".md", ".markdown", ".rst", ".txt", ".adoc"];
/// GIT_LITERAL_PATHSPECS: a changed path such as 'pages/[id].tsx' or ':x' names that file, never a glob or magic.
pub const ENV: [(&str, &str); 4] = [
    ("GIT_NO_LAZY_FETCH", "1"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("GIT_LITERAL_PATHSPECS", "1"),
];

pub const IDENT: &str = "[A-Za-z_][A-Za-z0-9_]*";
pub const KEYWORDS: &[&str] = &[
    "return", "new", "else", "throw", "await", "yield", "case", "delete", "typeof", "if", "while", "for", "switch",
    "catch", "do", "goto", "sizeof", "not", "and", "or", "in", "is", "elif", "except", "with",
];
/// KEYWORDS plus these.
const MORE_COMMON: &[&str] = &[
    "self",
    "cls",
    "this",
    "super",
    "main",
    "init",
    "test",
    "setup",
    "run",
    "get",
    "set",
    "None",
    "True",
    "False",
    "null",
    "nil",
    "true",
    "false",
    "object",
    "string",
    "value",
    "data",
    "name",
    "type",
    "args",
    "kwargs",
    "result",
    "error",
    "list",
    "dict",
    "str",
    "int",
    "bool",
    "void",
    "const",
    "static",
    "public",
    "private",
    "protected",
    "def",
    "class",
    "function",
    "struct",
    "impl",
    "pub",
    "async",
    "var",
    "let",
    "val",
    "export",
    "default",
    "import",
    "from",
];
pub static COMMON: LazyLock<BTreeSet<&'static str>> =
    LazyLock::new(|| KEYWORDS.iter().chain(MORE_COMMON).copied().collect());
pub const KIND_ORDER: [&str; 4] = ["definition", "subclass", "reference", "test"];

/// A Python `re` pattern (str, no flags) in Rust syntax: `\w`, `\s` and `\b` are Python's (`\w` is str.isalnum()
/// or '_', `\s` is str.isspace(), which also counts U+001C..U+001F); everything else is passed through.
fn py_re(pattern: &str) -> String {
    use py::{SPACE as S, WORD as W};
    let boundary = format!("(?:(?<=[{W}])(?![{W}])|(?<![{W}])(?=[{W}]))");
    let mut out = String::new();
    let mut class = false;
    let mut it = pattern.chars();
    while let Some(c) = it.next() {
        match c {
            '\\' => match (it.next(), class) {
                (Some('w'), false) => out.push_str(&format!("[{W}]")),
                (Some('w'), true) => out.push_str(W),
                (Some('s'), false) => out.push_str(&format!("[{S}]")),
                (Some('s'), true) => out.push_str(S),
                (Some('b'), false) => out.push_str(&boundary),
                (Some(n), _) => {
                    out.push('\\');
                    out.push(n);
                }
                (None, _) => out.push('\\'),
            },
            '[' if !class => {
                class = true;
                out.push(c);
            }
            ']' if class => {
                class = false;
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

fn plain(pattern: &str) -> Regex {
    Regex::new(&py_re(pattern)).expect("a valid pattern")
}

#[inline]
fn is_py_word_boundary(text: &str, byte_idx: usize) -> bool {
    let left = text[..byte_idx].chars().next_back().is_some_and(py::is_word);
    let right = text[byte_idx..].chars().next().is_some_and(py::is_word);
    left != right
}

fn word_contains_in(line: &str, start: usize, end: usize, sym: &str) -> bool {
    if sym.is_empty() {
        return false;
    }
    line[start..end].match_indices(sym).any(|(rel, _)| {
        let abs = start + rel;
        is_py_word_boundary(line, abs) && is_py_word_boundary(line, abs + sym.len())
    })
}

fn ascii_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// A name being defined: def/class/fn/func (with an optional Go receiver)/struct/... NAME, or UPPER_CASE = ...
/// Boundary lookarounds are verified in Rust (`py::is_word`) so matching stays linear-time without `fancy-regex`.
pub static DEFINES: LazyLock<Regex> = LazyLock::new(|| {
    plain(&format!(
        r"(?:def|class|function|fn|func|struct|enum|trait|interface|type|module|record|object|protocol|const|static)\s+(?:\([^)]*\)\s*)?({IDENT})"
    ))
});
pub static CONSTANT: LazyLock<Regex> =
    LazyLock::new(|| plain(r"^\s*(?:export\s+)?([A-Z][A-Z0-9_]{2,})\s*(?::[^=]*)?="));
/// A C-family signature line: type tokens, then NAME(, ending in '{' (a definition, not a call statement).
/// Python's `$` (no MULTILINE) also matches before a final '\n', which `\s*` consumes here.
pub static SIGNATURE: LazyLock<Regex> =
    LazyLock::new(|| plain(&format!(r"^\s*(?:[\w<>\[\],*&:.]+\s+)+({IDENT})\s*\([^;]*\{{\s*\z")));
static HUNK: LazyLock<Regex> = LazyLock::new(|| plain(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@ ?(.*)"));
/// Names git prints unquoted.
static PLAIN: LazyLock<Regex> = LazyLock::new(|| plain(r#"^[^"\\\s\x00-\x1f\x7f]+\z"#));
/// A Python definition line, for the outline.
static PY_DEF: LazyLock<Regex> = LazyLock::new(|| plain(r"^\s*(?:async\s+)?(?:def|class)"));
static IDENT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(IDENT).expect("a valid pattern"));
static TEST_NAME: LazyLock<Regex> = LazyLock::new(|| plain(r"(_test|_spec|\.test|\.spec|Tests?)\.\w+\n?\z"));

fn visit_defines<'a>(text: &'a str, mut f: impl FnMut(&'a str) -> bool) {
    let mut pos = 0;
    while pos <= text.len() {
        let Some(c) = DEFINES.captures_at(text, pos) else {
            break;
        };
        let whole = c.get(0).expect("group 0");
        if is_py_word_boundary(text, whole.start()) {
            if let Some(name) = c.get(1)
                && f(name.as_str())
            {
                return;
            }
            pos = whole.end().max(whole.start() + 1);
        } else {
            let step = text[whole.start()..].chars().next().map_or(1, char::len_utf8);
            pos = whole.start() + step;
        }
    }
}

fn match_constant(text: &str) -> Option<&str> {
    let c = CONSTANT.captures(text)?;
    let whole = c.get(0)?;
    if text.as_bytes().get(whole.end()) == Some(&b'=') {
        return None;
    }
    c.get(1).map(|m| m.as_str())
}

fn match_local_binding(text: &str) -> Option<&str> {
    let c = LOCAL_BINDING.captures(text)?;
    let whole = c.get(0)?;
    if matches!(text.as_bytes().get(whole.end()), Some(b'=' | b'>')) {
        return None;
    }
    c.get(1).map(|m| m.as_str())
}

fn is_py_def(text: &str) -> bool {
    PY_DEF.find(text).is_some_and(|m| is_py_word_boundary(text, m.end()))
}

fn ctx(msg: impl Into<String>) -> Error {
    Error::new(Exc::Context, msg)
}

/// Python's `int()` of a `\d+` match: Unicode decimal digits count too. Line numbers past u64 saturate; no file
/// has that many lines, so no output changes.
fn digits(s: &str) -> u64 {
    s.chars().fold(0u64, |acc, c| {
        acc.saturating_mul(10)
            .saturating_add(py::decimal_digit(c).unwrap_or(0) as u64)
    })
}

fn decode(data: Vec<u8>) -> String {
    match String::from_utf8(data) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }
}

/// Run one read-only git command in repo with lazy fetching off; ContextError with git's message. `ok`: the exit
/// codes that count as success (a code in it still fails when git wrote to stderr).
pub fn git_binary_ok(repo: &Path, args: &[&str], ok: &[i32]) -> Result<Vec<u8>> {
    git_input_ok(repo, args, ok, None)
}

/// `git(repo, *args, binary=True, ok=ok, input=input)`: with input, git reads it on stdin (written from a thread,
/// so a large output cannot block it); without, stdin is inherited.
pub fn git_input_ok(repo: &Path, args: &[&str], ok: &[i32], input: Option<&[u8]>) -> Result<Vec<u8>> {
    #[cfg(not(unix))]
    {
        let _ = (repo, args, ok, input);
        Err(Error::os(crate::rt::NATIVE_ONLY))
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::process::ExitStatusExt;
        let mut child = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .envs(ENV)
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::inherit()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| Error::io(&e, Some("git")))?;
        let p = match input {
            None => child.wait_with_output().map_err(|e| Error::io(&e, Some("git")))?,
            Some(data) => {
                let (status, stdout, stderr) = std::thread::scope(|s| -> Result<_> {
                    use std::io::Read;
                    let writer = child.stdin.take().map(|mut pipe| {
                        s.spawn(move || {
                            let _ = pipe.write_all(data); // git stops reading at an error; its exit status says why
                        })
                    });
                    let out_pipe = child.stdout.take();
                    let err_pipe = child.stderr.take();
                    let out_handle = s.spawn(move || {
                        let mut buf = Vec::new();
                        if let Some(mut p) = out_pipe {
                            p.read_to_end(&mut buf)?;
                        }
                        std::io::Result::Ok(buf)
                    });
                    let mut stderr = Vec::new();
                    let err_res = match err_pipe {
                        Some(mut p) => p.read_to_end(&mut stderr).map_err(|e| Error::io(&e, Some("git"))),
                        None => Ok(0),
                    };
                    let out_res = out_handle
                        .join()
                        .unwrap_or_else(|_| Err(std::io::Error::other("stdout reader panicked")))
                        .map_err(|e| Error::io(&e, Some("git")));
                    let out_and_status = match (err_res, out_res) {
                        (Ok(_), Ok(stdout)) => child
                            .wait()
                            .map(|status| (status, stdout))
                            .map_err(|e| Error::io(&e, Some("git"))),
                        (Err(e), _) | (_, Err(e)) => Err(e),
                    };
                    if out_and_status.is_err() {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                    if let Some(w) = writer {
                        let _ = w.join();
                    }
                    let (status, stdout) = out_and_status?;
                    Ok((status, stdout, stderr))
                })?;
                std::process::Output { status, stdout, stderr }
            }
        };
        let code = p.status.code().unwrap_or_else(|| -p.status.signal().unwrap_or(0));
        // bytes.strip(): ASCII whitespace including \x0b, which trim_ascii keeps
        if !ok.contains(&code) || (code != 0 && p.stderr.iter().any(|c| !b" \t\n\r\x0b\x0c".contains(c))) {
            let text = decode(p.stderr);
            return Err(ctx(format!(
                "git {} failed: {}",
                args[0],
                py::head(py::strip(&text), 500)
            )));
        }
        Ok(p.stdout)
    }
}

/// `git(repo, *args)`: the output as text (invalid UTF-8 replaced).
pub fn git(repo: &Path, args: &[&str]) -> Result<String> {
    git_binary_ok(repo, args, &[0]).map(decode)
}

/// `git(repo, *args, binary=True)`.
pub fn git_binary(repo: &Path, args: &[&str]) -> Result<Vec<u8>> {
    git_binary_ok(repo, args, &[0])
}

/// `git(repo, *args, ok=ok)`.
pub fn git_ok(repo: &Path, args: &[&str], ok: &[i32]) -> Result<String> {
    git_binary_ok(repo, args, ok).map(decode)
}

/// Full commit id of rev; a leading '-' is refused so a revision can never become a git option.
pub fn commit(repo: &Path, rev: &str, what: &str) -> Result<String> {
    if rev.is_empty() || rev.starts_with('-') {
        return Err(ctx(format!("{what} must be a commit, not {}", py::repr(rev))));
    }
    match git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &format!("{rev}^{{commit}}"),
        ],
    ) {
        Ok(out) => Ok(py::strip(&out).to_string()),
        Err(e) if e.is(Exc::Context) => Err(ctx(format!(
            "{what} {} is not a commit in {}",
            py::repr(rev),
            repo.to_string_lossy()
        ))),
        Err(e) => Err(e),
    }
}

/// Refuse a partial clone that lacks objects of these commits' trees: with lazy fetching off, missing blobs would
/// otherwise show up as silently absent context. rev-list prints every object; missing ones start with '?'.
pub fn complete(repo: &Path, revs: &[&str]) -> Result<()> {
    let mut args = vec!["rev-list", "--objects", "--missing=print", "--no-walk"];
    args.extend(revs);
    let out = git(repo, &args)?;
    let missing: Vec<&str> = py::splitlines(&out, false)
        .into_iter()
        .filter_map(|l| l.strip_prefix('?'))
        .collect();
    if let Some(first) = missing.first() {
        return Err(ctx(format!(
            "the repository is an incomplete partial clone: {} object(s) of the base or head tree are missing \
             (first {first}). Fetch them first, for example `git fetch --refetch --no-filter origin <head>`; \
             Ringo never fetches.",
            missing.len()
        )));
    }
    Ok(())
}

/// (mode, type, object id) of path's tree entry at rev, or None if there is none. A submodule is a gitlink (mode
/// 160000, type commit) whose commit is not in this repository, so it has no text to read.
pub fn tree_entry(repo: &Path, rev: &str, path: &str) -> Result<Option<Vec<String>>> {
    let out = git(repo, &["ls-tree", "-z", rev, "--", path])?;
    let first = out.split('\0').next().unwrap_or("");
    if first.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        first
            .split_once('\t')
            .map_or(first, |(a, _)| a)
            .split(' ')
            .map(str::to_string)
            .collect(),
    ))
}

/// (type, bytes) of an object.
pub type Object = (String, Vec<u8>);

struct Batch {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

/// Every object read of one build through a single `git cat-file --batch`, each read once. A path containing a
/// newline cannot go through the line-based protocol, so it is read on its own.
pub struct Objects {
    repo: PathBuf,
    cache: HashMap<(String, String), Option<Object>>,
    proc: Option<Batch>,
}

impl Drop for Objects {
    fn drop(&mut self) {
        if let Some(Batch {
            mut child,
            stdin,
            stdout,
        }) = self.proc.take()
        {
            drop(stdin);
            drop(stdout);
            let _ = child.wait();
        }
    }
}

impl Objects {
    pub fn new(repo: &Path) -> Objects {
        Objects {
            repo: repo.to_path_buf(),
            cache: HashMap::new(),
            proc: None,
        }
    }

    /// (type, bytes) of rev:path, or None when it does not resolve to an object in this repository.
    pub fn read(&mut self, rev: &str, path: &str) -> Result<Option<Object>> {
        let key = (rev.to_string(), path.to_string());
        if let Some(found) = self.cache.get(&key) {
            return Ok(found.clone());
        }
        let found = if path.contains('\n') {
            self.single(rev, path)?
        } else {
            self.batch(rev, path)?
        };
        self.cache.insert(key, found.clone());
        Ok(found)
    }

    /// Python's `_single`: one `git cat-file blob` of its own.
    pub fn single(&self, rev: &str, path: &str) -> Result<Option<Object>> {
        match git_binary(&self.repo, &["cat-file", "blob", &format!("{rev}:{path}")]) {
            Ok(data) => Ok(Some(("blob".to_string(), data))),
            Err(e) if e.is(Exc::Context) => self.not_a_blob(rev, path),
            Err(e) => Err(e),
        }
    }

    fn not_a_blob(&self, rev: &str, path: &str) -> Result<Option<Object>> {
        Ok(tree_entry(&self.repo, rev, path)?
            .filter(|e| e[1] != "blob")
            .map(|e| (e[1].clone(), Vec::new())))
    }

    fn batch(&mut self, rev: &str, path: &str) -> Result<Option<Object>> {
        #[cfg(not(unix))]
        {
            let _ = (rev, path);
            Err(Error::os(crate::rt::NATIVE_ONLY))
        }
        #[cfg(unix)]
        {
            if self.proc.is_none() {
                let mut child = Command::new("git")
                    .arg("-C")
                    .arg(&self.repo)
                    .args(["cat-file", "--batch"])
                    .envs(ENV)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| Error::io(&e, Some("git")))?;
                let stdin = child.stdin.take().expect("piped");
                let stdout = BufReader::new(child.stdout.take().expect("piped"));
                self.proc = Some(Batch { child, stdin, stdout });
            }
            let b = self.proc.as_mut().expect("started");
            b.stdin.write_all(format!("{rev}:{path}\n").as_bytes())?;
            b.stdin.flush()?;
            let mut header = Vec::new();
            b.stdout.read_until(b'\n', &mut header)?;
            if header.last() != Some(&b'\n') {
                return Err(ctx(format!("git cat-file --batch stopped while reading {rev}:{path}")));
            }
            let fields: Vec<&[u8]> = header[..header.len() - 1].split(|c| *c == b' ').collect();
            let last = fields.last().copied().unwrap_or(b"");
            if last == b"missing" || last == b"ambiguous" || last == b"submodule" {
                // a gitlink's commit is not in this repository either; newer git answers 'submodule'
                return self.not_a_blob(rev, path);
            }
            let (Some(kind), Some(size)) = (fields.get(1), fields.get(2)) else {
                return Err(Error::new(Exc::Index, "list index out of range"));
            };
            let kind = String::from_utf8_lossy(kind).into_owned();
            let Some(size) = std::str::from_utf8(size).ok().and_then(|s| s.parse::<usize>().ok()) else {
                return Err(Error::value(format!(
                    "invalid literal for int() with base 10: b'{}'",
                    size.escape_ascii()
                )));
            };
            let mut data = Vec::with_capacity(size);
            (&mut b.stdout).take(size as u64).read_to_end(&mut data)?;
            let mut end = [0u8; 1];
            let got = b.stdout.read(&mut end)?;
            if data.len() != size || got != 1 || end[0] != b'\n' {
                // never accept a cut-off object
                return Err(ctx(format!(
                    "git cat-file --batch returned a truncated object for {rev}:{path}"
                )));
            }
            Ok(Some((kind, data)))
        }
    }
}

/// A file's text at rev, or None if it is binary, not UTF-8, or not a file (a submodule or a folder). objects: the
/// build's Objects reader; without one, the file is read by a git process of its own.
pub fn blob(repo: &Path, rev: &str, path: &str, objects: Option<&mut Objects>) -> Result<Option<String>> {
    let found = match objects {
        Some(o) => o.read(rev, path)?,
        None => Objects::new(repo).single(rev, path)?,
    };
    let Some((kind, data)) = found else {
        return Err(ctx(format!("git cat-file failed: {rev}:{path} does not exist")));
    };
    if kind != "blob" || data.contains(&0) {
        return Ok(None);
    }
    Ok(String::from_utf8(data).ok())
}

/// One change: (old path or None, new path or None).
pub type Pair = (Option<String>, Option<String>);

/// [(old_path or None, new_path or None)] for the three-dot change, in git's order, renames paired.
pub fn changes(repo: &Path, mb: &str, head: &str) -> Result<Vec<Pair>> {
    let out = git(
        repo,
        &[
            "-c",
            "core.quotePath=false",
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "-M",
            "--name-status",
            "-z",
            mb,
            head,
        ],
    )?;
    let fields: Vec<&str> = out.split('\0').collect();
    let at = |i: usize| fields.get(i).copied().unwrap_or("").to_string();
    let mut pairs = Vec::new();
    let mut i = 0;
    while i < fields.len() && !fields[i].is_empty() {
        let status = fields[i].chars().next();
        if matches!(status, Some('R' | 'C')) {
            pairs.push((
                if status == Some('R') { Some(at(i + 1)) } else { None },
                Some(at(i + 2)),
            ));
            i += 3;
        } else {
            let path = at(i + 1);
            pairs.push((
                if status == Some('A') { None } else { Some(path.clone()) },
                if status == Some('D') { None } else { Some(path) },
            ));
            i += 2;
        }
    }
    Ok(pairs)
}

/// (old changed line numbers, new changed line numbers, hunk header contexts, removed lines, added lines).
pub type Hunk = (BTreeSet<u64>, BTreeSet<u64>, Vec<String>, Vec<String>, Vec<String>);

/// hunks() of one pair. text: this pair's section of the whole -U0 diff, when it was read once for every pair.
pub fn hunks(
    repo: &Path,
    mb: &str,
    head: &str,
    old: Option<&str>,
    new: Option<&str>,
    text: Option<&str>,
) -> Result<Hunk> {
    let read;
    let text = match text {
        Some(t) => t,
        None => {
            read = pair_diff(repo, mb, head, old, new)?;
            &read
        }
    };
    let (mut olds, mut news, mut headers, mut minus, mut plus) =
        (BTreeSet::new(), BTreeSet::new(), vec![], vec![], vec![]);
    let mut started = false;
    for line in py::splitlines(text, false) {
        if let Some(m) = HUNK.captures(line) {
            started = true;
            let n = |i: usize, default: u64| m.get(i).map_or(default, |x| digits(x.as_str()));
            let (a, b, c, d) = (n(1, 0), n(2, 1), n(3, 0), n(4, 1));
            olds.extend(a..a.saturating_add(b));
            news.extend(c..c.saturating_add(d));
            headers.push(m.get(5).map_or("", |x| x.as_str()).to_string());
        } else if started && line.starts_with('-') {
            minus.push(line[1..].to_string());
        } else if started && line.starts_with('+') {
            plus.push(line[1..].to_string());
        }
    }
    Ok((olds, news, headers, minus, plus))
}

/// The -U0 diff of one changed pair, read on its own.
pub fn pair_diff(repo: &Path, mb: &str, head: &str, old: Option<&str>, new: Option<&str>) -> Result<String> {
    let mut args = vec![
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "-M",
        "-U0",
        mb,
        head,
        "--",
    ];
    for p in [old, new].into_iter().flatten() {
        if !p.is_empty() && !args[9..].contains(&p) {
            args.push(p);
        }
    }
    git(repo, &args)
}

fn diff_section_starts(text: &str) -> Vec<usize> {
    let mut starts = Vec::new();
    if text.starts_with("diff --git ") {
        starts.push(0);
    }
    starts.extend(text.match_indices("\ndiff --git ").map(|(i, _)| i + 1));
    starts
}

/// One 'diff --git' section of a whole diff per pair, or None if they do not line up with the pairs (count, or a plain
/// path missing from its header). git prints one section per entry of changes(), in the same order.
pub fn aligned_sections<'a>(text: &'a str, pairs: &[Pair]) -> Option<Vec<&'a str>> {
    // re.split(r'^(?=diff --git )', text, flags=re.M)[1:]
    let starts = diff_section_starts(text);
    let sections: Vec<&str> = starts
        .iter()
        .enumerate()
        .map(|(k, &a)| &text[a..starts.get(k + 1).copied().unwrap_or(text.len())])
        .collect();
    let lined_up = sections.len() == pairs.len()
        && pairs.iter().zip(&sections).all(|((old, new), section)| {
            let path = new
                .as_deref()
                .filter(|p| !p.is_empty())
                .or(old.as_deref())
                .unwrap_or("");
            !PLAIN.is_match(path) || section.split('\n').next().unwrap_or("").contains(&format!(" b/{path}"))
        });
    lined_up.then_some(sections)
}

/// The -U0 diff text of every pair from one git process instead of one per changed file; if the sections do not line
/// up with the pairs, every pair is read on its own.
pub fn diff_texts(repo: &Path, mb: &str, head: &str, pairs: &[Pair]) -> Result<Vec<String>> {
    let text = git(
        repo,
        &[
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "-M",
            "-U0",
            mb,
            head,
        ],
    )?;
    if let Some(sections) = aligned_sections(&text, pairs) {
        return Ok(sections.into_iter().map(str::to_string).collect());
    }
    pairs
        .iter()
        .map(|(old, new)| pair_diff(repo, mb, head, old.as_deref(), new.as_deref()))
        .collect()
}

fn all_hunks_with_texts(repo: &Path, mb: &str, head: &str, pairs: &[Pair], texts: &[String]) -> Result<Vec<Hunk>> {
    pairs
        .iter()
        .zip(texts)
        .map(|((old, new), text)| hunks(repo, mb, head, old.as_deref(), new.as_deref(), Some(text)))
        .collect()
}

/// hunks() of every pair (see diff_texts).
pub fn all_hunks(repo: &Path, mb: &str, head: &str, pairs: &[Pair]) -> Result<Vec<Hunk>> {
    let texts = diff_texts(repo, mb, head, pairs)?;
    all_hunks_with_texts(repo, mb, head, pairs, &texts)
}

/// (added, removed) line counts of a -U0 diff text. Unlike hunks(), a 'diff --git' line ends the hunk, so the
/// '--- a/x' and '+++ b/x' lines of a second section (a type change prints two) are not counted.
pub fn change_counts(text: &str) -> (usize, usize) {
    let (mut added, mut removed, mut started) = (0, 0, false);
    for line in py::splitlines(text, false) {
        if line.starts_with("diff --git ") {
            started = false;
        } else if HUNK.is_match(line) {
            started = true;
        } else if started && line.starts_with('-') {
            removed += 1;
        } else if started && line.starts_with('+') {
            added += 1;
        }
    }
    (added, removed)
}

/// The new-side lines a -U0 diff changes, one line for a pure deletion: the line that now sits where the deleted lines
/// were (hunks() has none for it, its new-side range is empty). Callers clamp them to the file.
pub fn new_points(text: &str) -> BTreeSet<u64> {
    let mut points = BTreeSet::new();
    for line in py::splitlines(text, false) {
        if let Some(m) = HUNK.captures(line) {
            let c = m.get(3).map_or(0, |x| digits(x.as_str()));
            let d = m.get(4).map_or(1, |x| digits(x.as_str()));
            if d > 0 {
                points.extend(c..c.saturating_add(d));
            } else {
                points.insert(c.saturating_add(1));
            }
        }
    }
    points
}

/// (names, owners) of one source, or None if it does not parse.
pub type Symbols = Option<(BTreeSet<String>, BTreeSet<String>)>;

/// context.py's python_symbols, verbatim.
macro_rules! python_symbols_source {
    () => {
        r#"def python_symbols(source, lines):
    """(names, owners): names of the innermost def/class around each changed line and UPPER_CASE constants assigned
    on one, a dunder method standing for its class; owners are the classes of changed methods, searched for
    subclasses only, since a subclass inherits a changed method without naming it. None if the source does not parse."""
    try:
        tree = ast.parse(source)
    except (SyntaxError, ValueError):
        return None
    from bisect import bisect_left, bisect_right
    defs = (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)
    const_re = re.compile(r'[A-Z][A-Z0-9_]{2,}')
    ordered = sorted(lines)
    found, owners = set(), set()

    def bounds(node):
        decs = getattr(node, 'decorator_list', None)
        start = min(node.lineno, *(d.lineno for d in decs)) if decs else node.lineno
        return start, node.end_lineno or node.lineno

    def slice_lines(start, end):
        lo = bisect_left(ordered, start)
        hi = bisect_right(ordered, end, lo)
        return ordered[lo:hi]

    def has_line(start, end):
        lo = bisect_left(ordered, start)
        return lo < len(ordered) and ordered[lo] <= end

    def walk(node, owner):
        for child in ast.iter_child_nodes(node):
            if isinstance(child, defs):
                start, end = bounds(child)
                own_list = slice_lines(start, end)
                if not own_list:
                    continue
                own = set(own_list)
                for inner in ast.walk(child):
                    if inner is not child and isinstance(inner, defs):
                        istart, iend = bounds(inner)
                        own.difference_update(slice_lines(istart, iend))
                        if not own:
                            break
                if own:  # some changed line belongs to child itself, not to a def nested in it
                    dunder = child.name.startswith('__') and child.name.endswith('__')
                    found.add(owner.name if dunder and isinstance(owner, ast.ClassDef) else child.name)
                    if isinstance(owner, ast.ClassDef):
                        owners.add(owner.name)
                walk(child, child)
                continue
            if isinstance(child, (ast.Assign, ast.AnnAssign)) and has_line(child.lineno, child.end_lineno or child.lineno):
                targets = child.targets if isinstance(child, ast.Assign) else [child.target]
                found.update(t.id for t in targets if isinstance(t, ast.Name) and const_re.fullmatch(t.id))
            walk(child, owner)

    walk(tree, tree)
    return found, owners
"#
    };
}

/// The Python function the subprocess runs (the gate checks it against context.py's).
pub const PYTHON_SYMBOLS: &str = python_symbols_source!();

/// One request per source; the results stop at the first exception, which ends the list as {'raised': [name, str]}.
/// The recursion limit is lowered by the 6 frames `python3 ringo.py review` has above python_symbols beyond these
/// 3, so a deeply nested source raises RecursionError exactly where the Python runtime does.
const SCRIPT: &str = concat!(
    "import ast, json, re, sys\nsys.setrecursionlimit(sys.getrecursionlimit() - 6)\n\n\n",
    python_symbols_source!(),
    r#"

def main():
    out = []
    for source, lines in json.loads(sys.stdin.buffer.read()):
        try:
            found = python_symbols(source, set(lines))
        except BaseException as exc:
            out.append({'raised': [type(exc).__name__, str(exc)]})
            break
        out.append(None if found is None else [sorted(found[0]), sorted(found[1])])
    sys.stdout.write(json.dumps(out))


main()
"#
);

/// python_symbols of every (source, lines) in one `python3` process; Err is the first exception CPython raised
/// (RecursionError, MemoryError, ...), its class named as Python names it.
pub fn python_symbols_many(requests: &[(&str, &BTreeSet<u64>)]) -> Result<Vec<Symbols>> {
    if requests.is_empty() {
        return Ok(Vec::new());
    }
    #[cfg(not(unix))]
    {
        Err(Error::os(crate::rt::NATIVE_ONLY))
    }
    #[cfg(unix)]
    {
        let input = serde_json::Value::Array(
            requests
                .iter()
                .map(|(source, lines)| serde_json::json!([source, lines.iter().collect::<Vec<_>>()]))
                .collect(),
        );
        let program = crate::python();
        let name = program.to_string_lossy().into_owned();
        let mut child = Command::new(&program)
            .args(["-P", "-c", SCRIPT])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit()) // ast.parse's SyntaxWarnings reach stderr, as in the Python runtime
            .spawn()
            .map_err(|e| Error::io(&e, Some(name.as_str())))?;
        let mut stdin = child.stdin.take().expect("piped");
        let written = stdin.write_all(input.to_string().as_bytes());
        drop(stdin);
        let mut out = Vec::new();
        let read = child.stdout.take().expect("piped").read_to_end(&mut out);
        let status = child.wait()?;
        written?;
        read?;
        let parsed = match std::str::from_utf8(&out)
            .ok()
            .filter(|_| status.success())
            .map(crate::rt::pyjson::loads)
        {
            Some(Ok(serde_json::Value::Array(items))) => Some(items),
            _ => None,
        };
        let Some(parsed) = parsed else {
            return Err(Error::os(format!("{name} could not run python_symbols ({status})")));
        };
        let set = |v: &serde_json::Value| -> BTreeSet<String> {
            v.as_array()
                .into_iter()
                .flatten()
                .filter_map(|s| s.as_str().map(str::to_string))
                .collect()
        };
        let mut results = Vec::new();
        for item in parsed {
            if let Some(raised) = item.get("raised") {
                let name = raised[0].as_str().unwrap_or("Exception");
                let msg = raised[1].as_str().unwrap_or("").to_string();
                return Err(Error::new(Exc::from_name(name), msg));
            }
            results.push(if item.is_null() {
                None
            } else {
                Some((set(&item[0]), set(&item[1])))
            });
        }
        Ok(results)
    }
}

/// (names, owners): names of the innermost def/class around each changed line and UPPER_CASE constants assigned on
/// one, a dunder method standing for its class; owners are the classes of changed methods. None if the source does
/// not parse. CPython's `ast`, through `python3`.
pub fn python_symbols(source: &str, lines: &BTreeSet<u64>) -> Result<Symbols> {
    Ok(python_symbols_many(&[(source, lines)])?.pop().flatten())
}

/// For each pure deletion of a -U0 diff, the new-side line just above where the deleted lines were (structured mode;
/// `new_points` has the one just below). context.py's deletion_neighbors.
pub fn deletion_neighbors(text: &str) -> BTreeSet<u64> {
    let mut points = BTreeSet::new();
    for line in text.lines() {
        if let Some(m) = HUNK.captures(line)
            && let Some(d) = m.get(4)
            && digits(d.as_str()) == 0
        {
            let c = digits(&m[3]);
            if c >= 1 {
                points.insert(c);
            }
        }
    }
    points
}

/// Structured-mode units of one source: sorted (start, end, name), or None if it does not parse.
pub type Units = Option<Vec<(i64, i64, String)>>;

/// context.py's python_units, verbatim (the gate checks it).
macro_rules! python_units_source {
    () => {
        r#"def python_units(source, points):
    """Structured mode: for each changed line, the complete unit that encloses it, as sorted [start, end, name]
    (decorators included in start): the outermost function or method around the line, whole with any defs nested in
    it; for a line in a class body outside its methods, the innermost class; nothing for a module-level line. None if
    the source does not parse (the caller falls back to plain windows)."""
    # AST treats lone CR as a newline; git and line_rows count LF only. Never mix those coordinates.
    if '\r' in source.replace('\r\n', ''):
        return None
    try:
        tree = ast.parse(source)
    except (SyntaxError, ValueError, RecursionError, MemoryError):
        return None
    funcs = (ast.FunctionDef, ast.AsyncFunctionDef)
    defs = funcs + (ast.ClassDef,)

    def span(node):
        return min([node.lineno, *(d.lineno for d in node.decorator_list)]), node.end_lineno or node.lineno

    children = {}

    def direct(node):
        """The defs under node that no other def under node encloses, in source order (iterative: no recursion)."""
        key = id(node)
        cached = children.get(key)
        if cached is not None:
            return cached
        out, stack = [], list(reversed(list(ast.iter_child_nodes(node))))
        while stack:
            child = stack.pop()
            if isinstance(child, defs):
                s, e = span(child)
                out.append((s, e, child))
            else:
                stack.extend(reversed(list(ast.iter_child_nodes(child))))
        children[key] = out
        return out

    found = set()
    for point in sorted(points):
        node, unit, uspan = tree, None, None
        while True:
            hit = next((item for item in direct(node) if item[0] <= point <= item[1]), None)
            if hit is None:
                break
            s, e, inner = hit
            if isinstance(inner, funcs):
                unit, uspan = inner, (s, e)  # the outermost function: nested defs are part of it
                break
            unit, uspan, node = inner, (s, e), inner  # a class: look for a method inside it
        if unit is not None:
            found.add((uspan[0], uspan[1], unit.name))
    return [list(u) for u in sorted(found)]
"#
    };
}

/// The Python function the structured-mode subprocess runs (the gate checks it against context.py's).
pub const PYTHON_UNITS: &str = python_units_source!();

const UNITS_SCRIPT: &str = concat!(
    "import ast, json, sys\nsys.setrecursionlimit(sys.getrecursionlimit() - 6)\n\n\n",
    python_units_source!(),
    r#"

def main():
    out = []
    for source, points in json.loads(sys.stdin.buffer.read()):
        try:
            found = python_units(source, set(points))
        except BaseException as exc:
            out.append({'raised': [type(exc).__name__, str(exc)]})
            break
        out.append(found)
    sys.stdout.write(json.dumps(out))


main()
"#
);

/// python_units of every (source, points) in one `python3` process (structured mode).
/// An exception is the answer of the source that raised it, and the last one: later sources are not looked at.
pub fn python_units_many(requests: &[(&str, &BTreeSet<u64>)]) -> Result<Vec<Result<Units>>> {
    if requests.is_empty() {
        return Ok(Vec::new());
    }
    #[cfg(not(unix))]
    {
        Err(Error::os(crate::rt::NATIVE_ONLY))
    }
    #[cfg(unix)]
    {
        let input = serde_json::Value::Array(
            requests
                .iter()
                .map(|(source, points)| serde_json::json!([source, points.iter().collect::<Vec<_>>()]))
                .collect(),
        );
        let program = crate::python();
        let name = program.to_string_lossy().into_owned();
        let mut child = Command::new(&program)
            .args(["-P", "-c", UNITS_SCRIPT])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| Error::io(&e, Some(name.as_str())))?;
        let mut stdin = child.stdin.take().expect("piped");
        let written = stdin.write_all(input.to_string().as_bytes());
        drop(stdin);
        let mut out = Vec::new();
        let read = child.stdout.take().expect("piped").read_to_end(&mut out);
        let status = child.wait()?;
        written?;
        read?;
        let parsed = match std::str::from_utf8(&out)
            .ok()
            .filter(|_| status.success())
            .map(crate::rt::pyjson::loads)
        {
            Some(Ok(serde_json::Value::Array(items))) => Some(items),
            _ => None,
        };
        let Some(parsed) = parsed else {
            return Err(Error::os(format!("{name} could not run python_units ({status})")));
        };
        let units = |value: &serde_json::Value| {
            if let Some(raised) = value.get("raised") {
                let exc = raised[0].as_str().unwrap_or("Exception");
                return Err(Error::new(
                    Exc::from_name(exc),
                    raised[1].as_str().unwrap_or("").to_string(),
                ));
            }
            if value.is_null() {
                return Ok(None);
            }
            let mut units = Vec::new();
            for item in value.as_array().into_iter().flatten() {
                let (Some(a), Some(b), Some(n)) = (item[0].as_i64(), item[1].as_i64(), item[2].as_str()) else {
                    return Err(Error::os(format!("{name} gave python_units an unexpected result")));
                };
                units.push((a, b, n.to_string()));
            }
            Ok(Some(units))
        };
        Ok(parsed.iter().map(units).collect())
    }
}

/// python_units of one source through `python3`.
pub fn python_units(source: &str, points: &BTreeSet<u64>) -> Result<Units> {
    python_units_many(&[(source, points)])?.pop().unwrap_or(Ok(None))
}

/// The lines whose enclosing units structured mode asks for: the changed ones, and for a deletion the line above it,
/// past blank lines (git may put the deleted lines after a blank one).
fn unit_points(raw: &[&str], points: &BTreeSet<u64>, neighbors: &BTreeSet<u64>) -> BTreeSet<u64> {
    let blank = |r: &str| r.trim_matches([' ', '\t', '\x0c']).is_empty();
    let mut asked = points.clone();
    for &n in neighbors {
        let top = n.min(raw.len() as u64);
        asked.insert((1..=top).rev().find(|&k| !blank(raw[(k - 1) as usize])).unwrap_or(n));
    }
    asked
}

/// Names on definition-like changed lines and in hunk headers, for any language.
pub fn text_symbols(headers: &[String], changed: &[String]) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for line in headers.iter().chain(changed) {
        visit_defines(line, |name| {
            found.insert(name.to_string());
            false
        });
        if let Some(name) = match_constant(line) {
            found.insert(name.to_string());
        }
        if let Some(m) = SIGNATURE.captures(line)
            && !KEYWORDS.contains(&py::split(line)[0])
        {
            found.insert(m[1].to_string());
        }
    }
    found
}

fn has_text_symbol_in(line: &str, wanted: &BTreeSet<String>) -> bool {
    let mut hit = false;
    visit_defines(line, |name| {
        if wanted.contains(name) {
            hit = true;
            return true;
        }
        false
    });
    if hit {
        return true;
    }
    if let Some(name) = match_constant(line)
        && wanted.contains(name)
    {
        return true;
    }
    SIGNATURE
        .captures(line)
        .is_some_and(|m| !KEYWORDS.contains(&py::split(line)[0]) && wanted.contains(&m[1]))
}

fn has_any_text_symbol(line: &str) -> bool {
    let mut hit = false;
    visit_defines(line, |_| {
        hit = true;
        true
    });
    hit || match_constant(line).is_some()
        || SIGNATURE
            .captures(line)
            .is_some_and(|_| !KEYWORDS.contains(&py::split(line)[0]))
}

/// PurePosixPath(path).parts for a relative path, as git prints them.
fn parts(path: &str) -> Vec<&str> {
    path.split('/').filter(|p| !p.is_empty() && *p != ".").collect()
}

/// PurePosixPath(path).suffix (Python 3.14: leading dots are not a suffix, a trailing one is).
fn suffix(path: &str) -> &str {
    let name = parts(path).last().copied().unwrap_or("");
    let name = name.trim_start_matches('.');
    name.rfind('.').map_or("", |i| &name[i..])
}

/// (changed symbol names, classes searched for subclasses only), each sorted, with common words and names under
/// three characters left out.
pub fn symbols(
    repo: &Path,
    mb: &str,
    head: &str,
    pairs: &[Pair],
    objects: Option<&mut Objects>,
) -> Result<(Vec<String>, Vec<String>)> {
    symbols_with_texts(repo, mb, head, pairs, objects, None)
}

fn symbols_with_texts(
    repo: &Path,
    mb: &str,
    head: &str,
    pairs: &[Pair],
    mut objects: Option<&mut Objects>,
    texts: Option<&[String]>,
) -> Result<(Vec<String>, Vec<String>)> {
    let all = match texts {
        Some(texts) => all_hunks_with_texts(repo, mb, head, pairs, texts)?,
        None => all_hunks(repo, mb, head, pairs)?,
    };
    let mut found = BTreeSet::new();
    let mut owners = BTreeSet::new();
    // Python sources go to one python3 process; a blob error stops the loop where Python's would stop, after
    // the python_symbols calls before it (whose own exception would have come first).
    // (source, changed lines, hunk headers, changed lines' text)
    type Source<'a> = (String, &'a BTreeSet<u64>, &'a [String], &'a [String]);
    let mut sources: Vec<Source> = Vec::new();
    let mut failed = None;
    'pairs: for ((old, new), (olds, news, headers, minus, plus)) in pairs.iter().zip(&all) {
        for (path, rev, lines, changed) in [(old, mb, olds, minus), (new, head, news, plus)] {
            let Some(path) = path.as_deref().filter(|p| !p.is_empty()) else {
                continue;
            };
            if lines.is_empty() || PROSE.contains(&suffix(path).to_lowercase().as_str()) {
                continue;
            }
            if path.ends_with(".py") {
                match blob(repo, rev, path, objects.as_deref_mut()) {
                    Ok(text) => sources.push((text.unwrap_or_default(), lines, headers, changed)),
                    Err(e) => {
                        failed = Some(e);
                        break 'pairs;
                    }
                }
            } else {
                found.extend(text_symbols(headers, changed));
            }
        }
    }
    let requests: Vec<(&str, &BTreeSet<u64>)> = sources.iter().map(|(s, l, _, _)| (s.as_str(), *l)).collect();
    for (names, (_, _, headers, changed)) in python_symbols_many(&requests)?.into_iter().zip(&sources) {
        match names {
            None => found.extend(text_symbols(headers, changed)),
            Some((names, classes)) => {
                found.extend(names);
                owners.extend(classes);
            }
        }
    }
    if let Some(e) = failed {
        return Err(e);
    }
    let keep = |s: &&String| py::len(s) >= 3 && !COMMON.contains(s.as_str()) && !s.bytes().all(|c| c == b'_');
    let syms = found.iter().filter(keep).cloned().collect();
    let owners = owners.difference(&found).filter(keep).cloned().collect();
    Ok((syms, owners))
}

const NOISE_DIRS: [&str; 7] = [
    "node_modules",
    "dist",
    "build",
    "vendor",
    "__snapshots__",
    ".venv",
    "venv",
];
const NOISE_FILES: [&str; 9] = [
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "Cargo.lock",
    "poetry.lock",
    "composer.lock",
    "Gemfile.lock",
    "uv.lock",
    "Pipfile.lock",
];
const NOISE_SUFFIXES: [&str; 4] = [".min.js", ".min.css", ".map", ".snap"];

pub fn is_noise(path: &str) -> bool {
    let parts = parts(path);
    let name = parts.last().copied().unwrap_or("");
    parts[..parts.len().saturating_sub(1)]
        .iter()
        .any(|p| NOISE_DIRS.contains(p))
        || NOISE_FILES.contains(&name)
        || NOISE_SUFFIXES.iter().any(|s| name.ends_with(s))
}

pub fn is_test(path: &str) -> bool {
    let parts = parts(path);
    let name = parts.last().copied().unwrap_or("");
    parts[..parts.len().saturating_sub(1)]
        .iter()
        .any(|p| ["test", "tests", "spec", "specs", "__tests__", "testing"].contains(p))
        || name.starts_with("test_")
        || TEST_NAME.is_match(name)
}

/// The six kind() patterns of one symbol, each compiled when a line first needs it (most symbols never need one).
struct KindRes {
    sym: String,
    res: [std::cell::OnceCell<Regex>; 6],
}

/// Literals every definition pattern needs (one of them).
const DEFINING: [&str; 13] = [
    "def",
    "class",
    "function",
    "fn",
    "func",
    "struct",
    "enum",
    "trait",
    "interface",
    "type",
    "const",
    "static",
    "protocol",
];

impl KindRes {
    fn new(sym: &str) -> KindRes {
        KindRes {
            sym: sym.to_string(),
            res: Default::default(),
        }
    }

    fn pattern(&self, i: usize) -> String {
        let s = regex::escape(&self.sym);
        match i {
            0 => format!(
                r"(?:def|class|function|fn|func|struct|enum|trait|interface|type|const|static|protocol)\s+(?:\([^)]*\)\s*)?{s}"
            ),
            1 => format!(r"^\s*(?:export\s+)?{s}\s*(?::[^=]*)?="),
            2 => format!(r"class\s+{IDENT}\s*(?:\[[^\]]*\])?\s*\(([^)]*)"),
            3 => r"(?:extends|implements)([^{]*)".to_string(),
            4 => format!(r"(?:class|struct|object)\s+{IDENT}[^{{(]*?:\s*([^{{]*)"),
            _ => format!(r"(impl)(?:<[^>]*>)?\s+(?:[\w:]+::)?({s})([^{{]*)"),
        }
    }

    /// Whether pattern i matches line; a line without the literals the pattern needs is not tried.
    fn hit(&self, i: usize, line: &str) -> bool {
        let has = |w: &str| line.contains(w);
        let possible = match i {
            0 => DEFINING.iter().any(|k| has(k)),
            1 => {
                has("=") && {
                    let rest = py::lstrip(line);
                    rest.starts_with("export") || rest.starts_with(self.sym.as_str())
                }
            }
            2 => has("class") && has("("),
            3 => has("extends") || has("implements"),
            4 => (has("class") || has("struct") || has("object")) && has(":"),
            _ => has("impl") && has("for"),
        };
        if !possible {
            return false;
        }
        let re = self.res[i].get_or_init(|| plain(&self.pattern(i)));
        let sym = self.sym.as_str();
        let mut pos = 0;
        while pos <= line.len() {
            match i {
                0 => {
                    let Some(m) = re.find_at(line, pos) else {
                        return false;
                    };
                    if is_py_word_boundary(line, m.start()) && is_py_word_boundary(line, m.end()) {
                        return true;
                    }
                    let step = line[m.start()..].chars().next().map_or(1, char::len_utf8);
                    pos = m.start() + step;
                }
                1 => {
                    return re
                        .find(line)
                        .is_some_and(|m| line.as_bytes().get(m.end()) != Some(&b'='));
                }
                2 | 4 => {
                    let Some(c) = re.captures_at(line, pos) else {
                        return false;
                    };
                    let whole = c.get(0).expect("group 0");
                    if is_py_word_boundary(line, whole.start())
                        && c.get(1)
                            .is_some_and(|tail| word_contains_in(line, tail.start(), tail.end(), sym))
                    {
                        return true;
                    }
                    let step = line[whole.start()..].chars().next().map_or(1, char::len_utf8);
                    pos = whole.start() + step;
                }
                3 => {
                    let Some(c) = re.captures_at(line, pos) else {
                        return false;
                    };
                    let whole = c.get(0).expect("group 0");
                    let tail = c.get(1).expect("group 1");
                    if is_py_word_boundary(line, whole.start())
                        && is_py_word_boundary(line, tail.start())
                        && word_contains_in(line, tail.start(), tail.end(), sym)
                    {
                        return true;
                    }
                    let step = line[whole.start()..].chars().next().map_or(1, char::len_utf8);
                    pos = whole.start() + step;
                }
                _ => {
                    let Some(c) = re.captures_at(line, pos) else {
                        return false;
                    };
                    let whole = c.get(0).expect("group 0");
                    let kw = c.get(1).expect("group 1");
                    let s_m = c.get(2).expect("group 2");
                    let tail = c.get(3).expect("group 3");
                    if is_py_word_boundary(line, kw.start())
                        && is_py_word_boundary(line, kw.end())
                        && is_py_word_boundary(line, s_m.end())
                        && word_contains_in(line, tail.start(), tail.end(), "for")
                    {
                        return true;
                    }
                    let step = line[whole.start()..].chars().next().map_or(1, char::len_utf8);
                    pos = whole.start() + step;
                }
            }
        }
        false
    }

    fn kind(&self, line: &str) -> &'static str {
        if self.hit(0, line) || self.hit(1, line) {
            "definition"
        } else if (2..6).any(|i| self.hit(i, line)) {
            "subclass"
        } else {
            "reference"
        }
    }
}

thread_local! {
    static KINDS: std::cell::RefCell<HashMap<String, std::rc::Rc<KindRes>>> = std::cell::RefCell::new(HashMap::new());
}

/// How a matching line relates to sym: it defines it, subclasses/implements it, or refers to it.
pub fn kind(line: &str, sym: &str) -> &'static str {
    let res = KINDS.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() >= 512 && !cache.contains_key(sym) {
            cache.clear(); // compiled patterns are cached as Python's re caches them, within a bound
        }
        cache
            .entry(sym.to_string())
            .or_insert_with(|| std::rc::Rc::new(KindRes::new(sym)))
            .clone()
    });
    res.kind(line)
}

/// `git grep` lines with a word match of any name at head: one PCRE2 alternation, or, for a git without PCRE or a
/// name outside [A-Za-z0-9_], one -F -w pattern per name, whose word rule is the same.
pub fn grep(repo: &Path, head: &str, names: &[String]) -> Result<String> {
    let common = ["grep", "-n", "-I", "-z", "--no-color", "--no-column"];
    if names
        .iter()
        .all(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'))
    {
        // git's PCRE refuses one alternation past about 31 KB: several patterns, one per stdin line (no argument-length
        // limit), print the same lines once each
        let mut patterns: Vec<String> = Vec::new();
        let mut group: Vec<&str> = Vec::new();
        let mut size = 0;
        for n in names {
            if !group.is_empty() && size + n.len() + 1 > GREP_CHUNK {
                patterns.push(format!("(?<![A-Za-z0-9_])(?:{})(?![A-Za-z0-9_])", group.join("|")));
                (group, size) = (Vec::new(), 0);
            }
            group.push(n);
            size += n.len() + 1;
        }
        patterns.push(format!("(?<![A-Za-z0-9_])(?:{})(?![A-Za-z0-9_])", group.join("|")));
        let mut args = common.to_vec();
        args.extend(["-P", "-f", "-", head, "--"]);
        match git_input_ok(repo, &args, &[0, 1], Some(patterns.join("\n").as_bytes())).map(decode) {
            Ok(out) => return Ok(out),
            Err(e) if e.is(Exc::Context) => {} // git built without PCRE, or a pattern too large for it
            Err(e) => return Err(e),
        }
    }
    let mut args = common.to_vec();
    args.extend(["-w", "-F", "-f", "-", head, "--"]);
    git_input_ok(repo, &args, &[0, 1], Some(names.join("\n").as_bytes())).map(decode)
}

enum Word {
    Ascii(Regex),
    Bounded(Regex),
}

impl Word {
    fn new(names: &[String]) -> Self {
        // Check the terminator inside the pattern so a failed ASCII boundary can
        // retry a longer name. Like Python, the first valid alternative wins.
        let alternation: Vec<String> = names.iter().map(|n| regex::escape(n)).collect();
        // Names of ASCII word characters only (the PCRE case): an ASCII word boundary is the same test as the
        // lookarounds; non-ASCII names check ASCII word-byte boundaries around each linear-time `regex` match.
        let ascii = names.iter().all(|n| !n.is_empty() && n.bytes().all(ascii_word_byte));
        if ascii {
            Word::Ascii(
                Regex::new(&format!(r"(?-u:\b)(?:{})(?-u:\b)", alternation.join("|"))).expect("a valid pattern"),
            )
        } else {
            Word::Bounded(
                Regex::new(&format!(r"({})(?:[^a-zA-Z0-9_]|\z)", alternation.join("|"))).expect("a valid pattern"),
            )
        }
    }

    fn visit<'a>(&self, text: &'a str, mut f: impl FnMut(&'a str)) {
        match self {
            Word::Ascii(re) => {
                for m in re.find_iter(text) {
                    f(m.as_str());
                }
            }
            Word::Bounded(re) => {
                let bytes = text.as_bytes();
                let mut pos = 0;
                while pos <= text.len() {
                    let Some(captures) = re.captures_at(text, pos) else {
                        break;
                    };
                    let m = captures.get(1).unwrap();
                    let left_ok = m.start() == 0 || !ascii_word_byte(bytes[m.start() - 1]);
                    if left_ok && !m.is_empty() {
                        f(m.as_str());
                        pos = m.end().max(m.start() + 1);
                    } else {
                        let step = text[m.start()..].chars().next().map_or(1, char::len_utf8);
                        pos = m.start() + step;
                    }
                }
            }
        }
    }
}

/// Bytes of names per PCRE pattern (git refuses one of about 31 KB).
const GREP_CHUNK: usize = 16_000;

/// One candidate file: the matched line numbers and the reasons ((kind, sym)).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Entry {
    pub lines: BTreeSet<u64>,
    pub why: BTreeSet<(&'static str, String)>,
}

/// {path: Entry} for word matches of syms at head outside exclude; an owner class counts only where a line
/// subclasses it.
pub fn matches(
    repo: &Path,
    head: &str,
    syms: &[String],
    owners: &[String],
    exclude: &BTreeSet<String>,
) -> Result<BTreeMap<String, Entry>> {
    let mut found: BTreeMap<String, Entry> = BTreeMap::new();
    if syms.is_empty() && owners.is_empty() {
        return Ok(found);
    }
    let names: Vec<String> = syms.iter().chain(owners).cloned().collect();
    let out = grep(repo, head, &names)?;
    let word = Word::new(&names);
    let only_subclass: BTreeSet<&str> = owners.iter().map(String::as_str).collect();
    let prefix = format!("{head}:");
    let mut last_path: Option<&str> = None;
    let mut last_skip = false;
    let mut last_test = false;
    for rec in out.split('\n') {
        let bits: Vec<&str> = rec.split('\0').collect();
        if bits.len() < 3 || !bits[0].starts_with(&prefix) {
            continue;
        }
        let path = &bits[0][prefix.len()..];
        let lineno: u64 = py::strip(bits[1])
            .parse()
            .map_err(|_| Error::value(format!("invalid literal for int() with base 10: {}", py::repr(bits[1]))))?;
        if last_path != Some(path) {
            last_path = Some(path);
            last_skip = exclude.contains(path) || is_noise(path);
            last_test = !last_skip && is_test(path);
        }
        if last_skip {
            continue;
        }
        let text: std::borrow::Cow<'_, str> = if bits.len() == 3 {
            std::borrow::Cow::Borrowed(bits[2])
        } else {
            std::borrow::Cow::Owned(bits[2..].join("\0"))
        };
        let mut why = BTreeSet::new();
        word.visit(&text, |sym| {
            let k = kind(&text, sym);
            if !only_subclass.contains(sym) || k == "subclass" {
                why.insert((if last_test { "test" } else { k }, sym.to_string()));
            }
        });
        if !why.is_empty() {
            let entry = found.entry(path.to_string()).or_default();
            entry.lines.insert(lineno);
            entry.why.extend(why);
        }
    }
    Ok(found)
}

/// A non-negative integer of any size, little-endian 64-bit limbs: rank's exact Fraction sums.
#[derive(Clone, PartialEq, Eq)]
struct Big(Vec<u64>);

impl Big {
    fn mul_small(&mut self, m: u64) {
        let mut carry = 0u128;
        for limb in &mut self.0 {
            let x = *limb as u128 * m as u128 + carry;
            *limb = x as u64;
            carry = x >> 64;
        }
        if carry > 0 {
            self.0.push(carry as u64);
        }
    }

    fn div_small(&self, d: u64) -> (Big, u64) {
        let mut q = vec![0u64; self.0.len()];
        let mut r = 0u128;
        for i in (0..self.0.len()).rev() {
            let x = (r << 64) | self.0[i] as u128;
            q[i] = (x / d as u128) as u64;
            r = x % d as u128;
        }
        while q.last() == Some(&0) {
            q.pop();
        }
        (Big(q), r as u64)
    }

    fn add(&mut self, o: &Big) {
        let mut carry = 0u128;
        for i in 0..self.0.len().max(o.0.len()) {
            if i == self.0.len() {
                self.0.push(0);
            }
            let x = self.0[i] as u128 + *o.0.get(i).unwrap_or(&0) as u128 + carry;
            self.0[i] = x as u64;
            carry = x >> 64;
        }
        if carry > 0 {
            self.0.push(carry as u64);
        }
    }
}

impl Ord for Big {
    fn cmp(&self, o: &Big) -> std::cmp::Ordering {
        self.0
            .len()
            .cmp(&o.0.len())
            .then_with(|| self.0.iter().rev().cmp(o.0.iter().rev()))
    }
}

impl PartialOrd for Big {
    fn partial_cmp(&self, o: &Big) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// Candidates in deterministic order: definitions, subclasses, references, then tests; inside each, files that touch
/// more and rarer changed symbols first (a match on a name found in n files weighs 1/n, summed exactly), then by path.
pub fn rank(found: BTreeMap<String, Entry>) -> Vec<(String, Entry)> {
    let syms = |e: &Entry| e.why.iter().map(|(_, s)| s.clone()).collect::<BTreeSet<String>>();
    let mut spread: HashMap<String, u64> = HashMap::new();
    for entry in found.values() {
        for sym in syms(entry) {
            *spread.entry(sym).or_default() += 1;
        }
    }
    // Every 1/n over the common denominator L = lcm of the spreads: L/n is exact.
    let mut l = Big(vec![1]);
    for &n in spread.values().collect::<BTreeSet<_>>() {
        let g = gcd(l.div_small(n).1, n);
        l.mul_small(n / g);
    }
    let share: HashMap<u64, Big> = spread.values().map(|&n| (n, l.div_small(n).0)).collect();
    let mut keyed: Vec<(usize, Big, String, Entry)> = found
        .into_iter()
        .map(|(path, entry)| {
            let best = entry
                .why
                .iter()
                .map(|(k, _)| KIND_ORDER.iter().position(|o| o == k).unwrap_or(0))
                .min()
                .unwrap_or(0);
            let mut score = Big(Vec::new());
            for sym in syms(&entry) {
                score.add(&share[&spread[&sym]]);
            }
            (best, score, path, entry)
        })
        .collect();
    keyed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)).then_with(|| a.2.cmp(&b.2)));
    keyed.into_iter().map(|(_, _, path, entry)| (path, entry)).collect()
}

/// A file's lines: split on '\n' only, as git grep -n counts them, without a trailing '\r' or a final empty line.
pub fn line_rows(text: &str) -> Vec<&str> {
    let mut rows: Vec<&str> = text.split('\n').map(|r| r.strip_suffix('\r').unwrap_or(r)).collect();
    if rows.last() == Some(&"") {
        rows.pop();
    }
    rows
}

/// (a, b) line spans of `window` lines above and below each line (of count lines), merged when they touch.
pub fn spans_around(count: i64, lines: &BTreeSet<u64>, window: i64) -> Vec<(i64, i64)> {
    let mut spans: Vec<(i64, i64)> = Vec::new();
    for &n in lines {
        let n = n.min(i64::MAX as u64 / 2) as i64;
        let (a, b) = (1.max(n.saturating_sub(window)), count.min(n.saturating_add(window)));
        match spans.last_mut() {
            Some(last) if a <= last.1.saturating_add(1) => last.1 = last.1.max(b),
            _ => spans.push((a, b)),
        }
    }
    spans
}

fn span_text<S: AsRef<str>>(rows: &[S], a: i64, b: i64) -> String {
    let mut part = format!("--- lines {a}-{b} ---\n");
    for i in a..=b {
        part.push_str(&format!("{i}: {}\n", rows[(i - 1) as usize].as_ref()));
    }
    part
}

/// Line-numbered windows around the matched lines, merged, as many as fit in room bytes counting each window's
/// 'a-b, ' in the manifest: (text, shown spans, total spans). Lines split on '\n' only, as git grep -n counts them.
pub fn windows(text: &str, lines: &BTreeSet<u64>, room: i64) -> (String, Vec<String>, usize) {
    let rows = line_rows(text);
    let spans = spans_around(rows.len() as i64, lines, WINDOW);
    let mut out: Vec<String> = Vec::new();
    let mut used = 0i64;
    for &(a, b) in &spans {
        let part = span_text(&rows, a, b);
        let cost = (part.len() + format!("{a}-{b}, ").len()) as i64;
        if used + cost > room {
            break;
        }
        out.push(part);
        used += cost;
    }
    let shown = spans[..out.len()].iter().map(|(a, b)| format!("{a}-{b}")).collect();
    (out.concat(), shown, spans.len())
}

/// A line over LONG_LINE characters, cut (minified code, data): it would fill the budget with one line.
pub fn cut_line(row: &str) -> String {
    let n = row.chars().count();
    if n <= LONG_LINE {
        return row.to_string();
    }
    let end = row.char_indices().nth(LONG_LINE).map_or(row.len(), |(i, _)| i);
    format!("{} \u{2026}[{} more characters cut]", &row[..end], n - LONG_LINE)
}

pub fn cut_long_lines(text: &str) -> String {
    text.split('\n').map(cut_line).collect::<Vec<_>>().join("\n")
}

/// The text says in its first five lines that it is generated.
pub fn has_mark(text: &str) -> bool {
    text.split('\n')
        .take(5)
        .any(|line| GENERATED_MARKS.iter().any(|m| line.contains(m)))
}

/// How a changed text file counts as generated, or None: 'lock' for a lock file or a minified or source-map file (by
/// name: the file block and the diff section become a stat line), 'marked' for a file whose first five lines say it
/// is generated (the file block becomes a stat line; the diff stays, since the marker is text the change itself can
/// add). text: the file at head, or at the merge base for a deletion; existed: the file existed at the merge base;
/// base_text: its text there, None if it was not readable text (binary, not UTF-8). A marker the change adds to an
/// existing file does not classify it, and neither does one on a file whose old version cannot be read.
pub fn generated_kind(
    path: &str,
    text: Option<&str>,
    base_text: Option<&str>,
    deleted: bool,
    existed: bool,
) -> Option<&'static str> {
    let text = text?;
    let name = parts(path).last().copied().unwrap_or("");
    if LOCK_NAMES.contains(&name) || GENERATED_SUFFIXES.iter().any(|s| name.ends_with(s)) || is_noise(path) {
        return Some("lock");
    }
    (!deleted && has_mark(text) && (!existed || base_text.is_some_and(has_mark))).then_some("marked")
}

/// generated_kind of one change: a deletion by its merge-base text, anything else by its text at head and, if the
/// file existed, at the merge base.
fn generated_kind_of(
    repo: &Path,
    mb: &str,
    head: &str,
    old: Option<&str>,
    new: Option<&str>,
    objects: &mut Objects,
) -> Result<Option<&'static str>> {
    let old = old.filter(|p| !p.is_empty());
    let new = new.filter(|p| !p.is_empty());
    let existed = old.is_some();
    let base_text = match old {
        Some(o) => match blob(repo, mb, o, Some(objects)) {
            Ok(t) => t,
            Err(e) if e.is(Exc::Context) => None,
            Err(e) => return Err(e),
        },
        None => None,
    };
    let text = match new {
        Some(n) => blob(repo, head, n, Some(objects))?,
        None => base_text.clone(),
    };
    Ok(generated_kind(
        new.or(old).unwrap_or(""),
        text.as_deref(),
        base_text.as_deref(),
        new.is_none(),
        existed,
    ))
}

/// The definition-like lines outside the spans, numbered, as the text after '--- outline ---'; text_symbols' own
/// detection (DEFINES, CONSTANT, SIGNATURE), plus def and class lines for Python.
pub fn outline(rows: &[String], spans: &[(i64, i64)], python: bool) -> String {
    let mut inside = vec![false; rows.len() + 1];
    for &(a, b) in spans {
        for i in a..=b {
            if let Some(slot) = inside.get_mut(i as usize) {
                *slot = true;
            }
        }
    }
    let found: Vec<usize> = (1..=rows.len())
        .filter(|&i| {
            let row = &rows[i - 1];
            !inside[i] && (has_any_text_symbol(row) || (python && is_py_def(row)))
        })
        .collect();
    let mut lines = vec!["--- outline ---".to_string()];
    lines.extend(
        found
            .iter()
            .take(OUTLINE_LISTED)
            .map(|&i| format!("{i}: {}", rows[i - 1])),
    );
    if found.len() > OUTLINE_LISTED {
        lines.push(format!("... and {} more", found.len() - OUTLINE_LISTED));
    }
    lines.join("\n") + "\n"
}

/// (block text after the label, shown spans 'a-b') of a large changed file: windows of +-width lines around each
/// changed line and the outline of the definitions outside them. rows are the file's lines, long ones already cut.
pub fn changed_windows(path: &str, rows: &[String], points: &BTreeSet<u64>, width: i64) -> (String, Vec<String>) {
    changed_windows_with_deps(path, rows, points, width, false)
}

/// Same as `changed_windows`, optionally including referenced intra-file definitions (compact mode).
pub fn changed_windows_with_deps(
    path: &str,
    rows: &[String],
    points: &BTreeSet<u64>,
    width: i64,
    include_deps: bool,
) -> (String, Vec<String>) {
    let (body, spans, _) = changed_windows_resolved(path, rows, points, width, include_deps);
    (body, spans)
}

fn changed_windows_resolved(
    path: &str,
    rows: &[String],
    points: &BTreeSet<u64>,
    width: i64,
    include_deps: bool,
) -> (String, Vec<String>, bool) {
    let count = rows.len() as i64;
    let clamped: BTreeSet<u64> = points.iter().map(|&n| n.max(1).min(count as u64)).collect();
    let base_spans = spans_around(count, &clamped, width);
    let (deps, deps_cut) = if include_deps {
        resolve_intra_file_dependencies(path, rows, &clamped, &base_spans)
    } else {
        (Vec::new(), false)
    };
    let (spans, mut text) = if !deps.is_empty() {
        let mut combined = base_spans;
        combined.extend(deps.iter().copied());
        let merged = merge_spans(combined);
        let head = format!(
            "(windowed: {count} lines at head; shown: \u{b1}{width} lines around each change, {} referenced intra-file definition(s), and the outline below; other lines are unchanged since the merge base)\n",
            deps.len()
        );
        (merged, head)
    } else {
        let head = format!(
            "(windowed: {count} lines at head; shown: \u{b1}{width} lines around each change and the outline below; other lines are unchanged since the merge base)\n"
        );
        (base_spans, head)
    };
    for &(a, b) in &spans {
        text.push_str(&span_text(rows, a, b));
    }
    text.push_str(&outline(rows, &spans, path.ends_with(".py")));
    (text, spans.iter().map(|(a, b)| format!("{a}-{b}")).collect(), deps_cut)
}

// Match compact dependencies without adding every local to the global symbol index or outline.
static LOCAL_BINDING: LazyLock<Regex> = LazyLock::new(|| {
    plain(&format!(
        r"^\s*(?:(?:let(?:\s+mut)?|var|const)\s+)?({IDENT})\s*(?::[^=]*)?="
    ))
});

fn strip_literals_and_comments(row: &str, python: bool) -> String {
    let bytes = row.as_bytes();
    let mut out = String::with_capacity(row.len());
    let mut i = 0;
    let mut plain_start = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if (b == b'\'' || b == b'"') && i + 2 < bytes.len() && bytes[i + 1] == b && bytes[i + 2] == b {
            out.push_str(&row[plain_start..i]);
            let mut j = i + 3;
            let mut closed = false;
            while j + 2 < bytes.len() {
                if bytes[j] == b && bytes[j + 1] == b && bytes[j + 2] == b {
                    i = j + 3;
                    closed = true;
                    break;
                }
                j += 1;
            }
            if !closed {
                i = bytes.len();
            }
            plain_start = i;
            continue;
        }
        if b == b'\'' || b == b'"' {
            let mut j = i + 1;
            let mut closed = false;
            while j < bytes.len() {
                if bytes[j] == b'\\' && j + 1 < bytes.len() {
                    let next = bytes[j + 1];
                    j += if next < 0x80 {
                        2
                    } else if next < 0xE0 {
                        3
                    } else if next < 0xF0 {
                        4
                    } else {
                        5
                    };
                    continue;
                }
                if bytes[j] == b {
                    closed = true;
                    j += 1;
                    break;
                }
                j += 1;
            }
            if closed {
                out.push_str(&row[plain_start..i]);
                i = j;
                plain_start = i;
                continue;
            }
            i += 1;
            continue;
        }
        if b == b'#' {
            if !python {
                return if plain_start == 0 {
                    row.to_string()
                } else {
                    out.push_str(&row[plain_start..]);
                    out
                };
            }
            out.push_str(&row[plain_start..i]);
            return out;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            if python {
                return if plain_start == 0 {
                    row.to_string()
                } else {
                    out.push_str(&row[plain_start..]);
                    out
                };
            }
            out.push_str(&row[plain_start..i]);
            return out;
        }
        i += 1;
    }
    if plain_start == 0 {
        row.to_string()
    } else {
        out.push_str(&row[plain_start..]);
        out
    }
}

fn sig_delta_code(code: &str) -> i64 {
    let opens = code.bytes().filter(|&b| b == b'(' || b == b'[').count() as i64;
    let closes = code.bytes().filter(|&b| b == b')' || b == b']').count() as i64;
    opens - closes
}

fn sig_delta(row: &str, python: bool) -> i64 {
    sig_delta_code(&strip_literals_and_comments(row, python))
}

/// Whether `code` has a `;` outside () and [] when it starts `depth` brackets deep: `key: [u8; 32],` is still a
/// signature, `fn f(x: u8);` ends one (mirrors context.py `_semi_outside_brackets`).
fn semi_outside_brackets(code: &str, mut depth: i64) -> bool {
    for ch in code.chars() {
        match ch {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = (depth - 1).max(0),
            ';' if depth == 0 => return true,
            _ => {}
        }
    }
    false
}

fn binding_continues(row: &str, python: bool) -> bool {
    let code = strip_literals_and_comments(row, python);
    code.trim_end().ends_with('\\')
        || [('(', ')'), ('[', ']'), ('{', '}')]
            .iter()
            .any(|&(a, b)| code.matches(a).count() > code.matches(b).count())
}

fn ident_tokens(line: &str) -> BTreeSet<String> {
    IDENT_RE
        .find_iter(line)
        .map(|m| m.as_str())
        .filter(|s| s.len() >= 3 && !COMMON.contains(*s) && !s.bytes().all(|b| b == b'_'))
        .map(str::to_string)
        .collect()
}

fn definition_span(rows: &[String], line_no: i64, python: bool, max_lines: i64) -> ((i64, i64), bool) {
    let count = rows.len() as i64;
    let row = &rows[(line_no - 1) as usize];
    let mut start = line_no;
    for _ in 0..5 {
        if start <= 1 {
            break;
        }
        let prev = rows[(start - 2) as usize].trim_start_matches([' ', '\t']);
        if (python && prev.starts_with('@')) || (!python && prev.starts_with("#[")) {
            start -= 1;
        } else {
            break;
        }
    }
    let limit = count.min(line_no + max_lines - 1);
    let mut truncated = false;
    let end = if python {
        let base_indent = row.len() - row.trim_start_matches([' ', '\t']).len();
        let mut sig_depth = sig_delta(row, true).max(0);
        let mut last_nonblank = line_no;
        let mut closed = false;
        for j in (line_no + 1)..=limit {
            let r = &rows[(j - 1) as usize];
            if r.trim_matches([' ', '\t']).is_empty() {
                continue;
            }
            if sig_depth > 0 {
                sig_depth = (sig_depth + sig_delta(r, true)).max(0);
                last_nonblank = j;
                continue;
            }
            let indent = r.len() - r.trim_start_matches([' ', '\t']).len();
            if indent <= base_indent {
                closed = true;
                break;
            }
            last_nonblank = j;
        }
        if !closed && limit < count {
            if sig_depth > 0 {
                truncated = true;
            } else {
                for j in (limit + 1)..=count {
                    let r = &rows[(j - 1) as usize];
                    if r.trim_matches([' ', '\t']).is_empty() {
                        continue;
                    }
                    let indent = r.len() - r.trim_start_matches([' ', '\t']).len();
                    if indent > base_indent {
                        truncated = true;
                    }
                    break;
                }
            }
        }
        last_nonblank
    } else if row.contains('{') {
        let mut depth =
            row.bytes().filter(|&b| b == b'{').count() as i64 - row.bytes().filter(|&b| b == b'}').count() as i64;
        let mut end = line_no;
        if depth > 0 {
            for j in (line_no + 1)..=limit {
                let r = &rows[(j - 1) as usize];
                depth +=
                    r.bytes().filter(|&b| b == b'{').count() as i64 - r.bytes().filter(|&b| b == b'}').count() as i64;
                end = j;
                if depth <= 0 {
                    break;
                }
            }
            if depth > 0 {
                truncated = true;
            }
        }
        end
    } else if line_no < limit {
        let prev_code = strip_literals_and_comments(row, false);
        if semi_outside_brackets(&prev_code, 0) {
            return ((start, line_no), false);
        }
        let mut sig_depth = sig_delta_code(&prev_code).max(0);
        let prev_trim = prev_code.trim_end();
        let mut in_sig =
            sig_depth > 0 || prev_trim.ends_with(',') || prev_trim.ends_with("->") || prev_trim.ends_with("where");
        let mut saw_sig_line = in_sig;
        let mut open_line = None;
        let mut semi_line = None;
        for k in (line_no + 1)..=limit {
            let r = &rows[(k - 1) as usize];
            let r_code = strip_literals_and_comments(r, false);
            let r_trim = r_code.trim();
            if r_trim.is_empty() {
                if !in_sig {
                    break;
                }
                continue;
            }
            if !in_sig {
                if (k == line_no + 1 && r_code.contains('{')) || (saw_sig_line && r_trim.starts_with('{')) {
                    open_line = Some(k);
                    break;
                }
                if r_trim.starts_with("where") || r_trim.starts_with("->") {
                    in_sig = true;
                } else {
                    break;
                }
            }
            if r_code.contains('{') {
                open_line = Some(k);
                break;
            }
            if semi_outside_brackets(&r_code, sig_depth) {
                semi_line = Some(k);
                break;
            }
            sig_depth = (sig_depth + sig_delta_code(&r_code)).max(0);
            saw_sig_line = true;
            in_sig = sig_depth > 0 || r_trim.ends_with(',') || r_trim.ends_with("->") || r_trim.ends_with("where");
        }
        if let Some(open) = open_line {
            let r0 = &rows[(open - 1) as usize];
            let mut depth =
                r0.bytes().filter(|&b| b == b'{').count() as i64 - r0.bytes().filter(|&b| b == b'}').count() as i64;
            let mut end = open;
            if depth > 0 {
                for j in (open + 1)..=limit {
                    let r = &rows[(j - 1) as usize];
                    depth += r.bytes().filter(|&b| b == b'{').count() as i64
                        - r.bytes().filter(|&b| b == b'}').count() as i64;
                    end = j;
                    if depth <= 0 {
                        break;
                    }
                }
                if depth > 0 {
                    truncated = true;
                }
            }
            end
        } else if let Some(semi) = semi_line {
            semi
        } else if in_sig && limit < count {
            truncated = true;
            limit
        } else {
            line_no
        }
    } else {
        line_no
    };
    ((start, end), truncated)
}

/// Transitive intra-file referenced definitions (up to DEP_MAX_HOPS) plus whether any were cut: a referenced
/// definition longer than DEP_EXPAND_MAX_LINES (kept as its first lines), or more than DEP_MAX_DEFS of them.
pub fn resolve_intra_file_dependencies(
    path: &str,
    rows: &[String],
    points: &BTreeSet<u64>,
    base_spans: &[(i64, i64)],
) -> (Vec<(i64, i64)>, bool) {
    let count = rows.len() as i64;
    if count == 0 || points.is_empty() {
        return (Vec::new(), false);
    }
    let mut displayed = vec![false; rows.len() + 1];
    for &(a, b) in base_spans {
        for i in a..=b {
            if let Some(slot) = displayed.get_mut(i as usize) {
                *slot = true;
            }
        }
    }
    let mut frontier = BTreeSet::new();
    for &p in points {
        let p = p as i64;
        for k in 1.max(p - DEP_REF_WINDOW)..=count.min(p + DEP_REF_WINDOW) {
            frontier.extend(ident_tokens(&rows[(k - 1) as usize]));
        }
    }
    if frontier.is_empty() {
        return (Vec::new(), false);
    }
    let python = path.ends_with(".py");
    let mut dep_spans = Vec::new();
    let mut cut = false;
    let mut visited_defs = BTreeSet::new();
    let mut seen_refs = BTreeSet::new();
    for _ in 0..DEP_MAX_HOPS {
        if frontier.is_empty() {
            break;
        }
        let mut next_refs = BTreeSet::new();
        for i in 1..=count {
            if visited_defs.contains(&i) {
                continue;
            }
            let row = &rows[(i - 1) as usize];
            let local_ref = match_local_binding(row).is_some_and(|name| frontier.contains(name));
            if local_ref || has_text_symbol_in(row, &frontier) {
                visited_defs.insert(i);
                let ((a, b), truncated) = definition_span(rows, i, python, DEP_EXPAND_MAX_LINES);
                let already_displayed = (a..=b).all(|k| displayed.get(k as usize).copied().unwrap_or(false));
                if !already_displayed {
                    if dep_spans.len() >= DEP_MAX_DEFS {
                        return (dep_spans, true);
                    }
                    dep_spans.push((a, b));
                    for k in a..=b {
                        if let Some(slot) = displayed.get_mut(k as usize) {
                            *slot = true;
                        }
                    }
                }
                // Indentation alone cannot establish the end of a continued expression: such a binding counts as cut.
                cut |= truncated || (local_ref && binding_continues(row, python));
                for k in a..=b {
                    next_refs.extend(ident_tokens(&rows[(k - 1) as usize]));
                }
            }
        }
        seen_refs.extend(frontier);
        frontier = next_refs.difference(&seen_refs).cloned().collect();
    }
    (dep_spans, cut)
}

/// Referenced unchanged definitions elsewhere in the same large changed file (compact mode).
pub fn intra_file_dependency_spans(
    path: &str,
    rows: &[String],
    points: &BTreeSet<u64>,
    base_spans: &[(i64, i64)],
) -> Vec<(i64, i64)> {
    resolve_intra_file_dependencies(path, rows, points, base_spans).0
}

/// (a, b) spans sorted and merged when they touch, as spans_around merges its own.
pub fn merge_spans(mut spans: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    spans.sort();
    let mut out: Vec<(i64, i64)> = Vec::new();
    for (a, b) in spans {
        match out.last_mut() {
            Some(last) if a <= last.1.saturating_add(1) => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// Structured mode: (block text after the label, shown spans 'a-b', units too long to keep whole, units kept whole
/// but with lines cut) of a large changed Python file: each changed line's whole enclosing unit (python_units) of at
/// most UNIT_LINES lines, and +-width lines around every changed line, merged, then the outline of the definitions
/// outside them. cut: the line numbers cut_line shortened; a unit with one is every line of it, not its exact text,
/// and the manifest says so.
pub fn structured_windows(
    rows: &[String],
    points: &BTreeSet<u64>,
    width: i64,
    units: &[(i64, i64, String)],
    cut: &BTreeSet<i64>,
) -> (String, Vec<String>, Vec<String>, Vec<String>) {
    let count = rows.len() as i64;
    let clamped: BTreeSet<u64> = points.iter().map(|&n| n.max(1).min(count as u64)).collect();
    let mut spans = spans_around(count, &clamped, width);
    let (mut long_units, mut clipped) = (Vec::new(), Vec::new());
    for (a, b, name) in units {
        let (a, b) = (1.max(*a), count.min(*b));
        if b - a + 1 > UNIT_LINES {
            long_units.push(format!("{name} lines {a}-{b}"));
        } else {
            spans.push((a, b));
            let over = cut.range(a..=b.max(a)).filter(|&&n| n <= b).count();
            if over > 0 {
                clipped.push(format!(
                    "{name} lines {a}-{b}: {over} line(s) over {LONG_LINE} characters cut"
                ));
            }
        }
    }
    let spans = merge_spans(spans);
    let mut text = format!(
        "(structured: {count} lines at head; shown: every line of the function, method or class around each change (decorators included, up to {UNIT_LINES} lines; a line over {LONG_LINE} characters is cut) and \u{b1}{width} lines around each change, then the outline below; other lines are unchanged since the merge base)\n"
    );
    for &(a, b) in &spans {
        text.push_str(&span_text(rows, a, b));
    }
    text.push_str(&outline(rows, &spans, true));
    (
        text,
        spans.iter().map(|(a, b)| format!("{a}-{b}")).collect(),
        long_units,
        clipped,
    )
}

pub fn describe(why: &BTreeSet<(&'static str, String)>) -> String {
    let order = |k: &str| KIND_ORDER.iter().position(|o| *o == k).unwrap_or(0);
    let word = |k: &str| match k {
        "definition" => "defines",
        "subclass" => "subclasses or implements",
        "reference" => "refers to",
        _ => "tests or uses",
    };
    let mut items: Vec<&(&str, String)> = why.iter().collect();
    items.sort_by(|a, b| order(a.0).cmp(&order(b.0)).then_with(|| a.1.cmp(&b.1)));
    items
        .iter()
        .map(|(k, s)| format!("{} {s}", word(k)))
        .collect::<Vec<_>>()
        .join("; ")
}

pub fn listing(items: &[String]) -> Vec<String> {
    let mut shown: Vec<String> = items.iter().take(LISTED).map(|x| format!("- {x}")).collect();
    if items.len() > LISTED {
        shown.push(format!("- ... and {} more", items.len() - LISTED));
    }
    if shown.is_empty() {
        shown.push("- none".to_string());
    }
    shown
}

/// The review material for base...head in repo, as one string of at most `budget` UTF-8 bytes unless the change
/// itself (PR text, diff, changed files, README) is already larger; then it has no context blocks. Mode auto (what
/// context.py's build defaults to): see `build_mode`.
pub fn build(repo: &Path, base: &str, head: &str, pr_text: Option<&str>, budget: i64) -> Result<String> {
    build_mode(repo, base, head, pr_text, budget, "auto", CHANGED_WINDOW)
}

/// `build` with a mode: 'full' sends every changed file whole (the control of any comparison); 'windowed' sends a
/// changed file over WHOLE_FILE as windows of +-changed_window lines around its changes plus an outline, and lock and
/// generated files as a stat line; 'auto' builds 'full' and, only if the change alone is over the budget, 'windowed'
/// instead, then spends what the budget has left re-widening the windows. 'compact' uses windowed context and
/// keeps the full diff, using it in place of duplicate file blocks for verified whole new text files.
pub fn build_mode(
    repo: &Path,
    base: &str,
    head: &str,
    pr_text: Option<&str>,
    budget: i64,
    mode: &str,
    changed_window: i64,
) -> Result<String> {
    let repo = py::path(repo);
    if budget <= 0 {
        return Err(ctx("the context budget must be a positive number of bytes"));
    }
    if !MODES.contains(&mode) {
        return Err(ctx(format!(
            "the context mode must be auto, full, windowed, structured or compact, not {}",
            py::repr(mode)
        )));
    }
    if changed_window < 0 {
        return Err(ctx("the changed window must be a non-negative number of lines"));
    }
    if !repo.is_dir() {
        return Err(ctx(format!("{} is not a folder", repo.to_string_lossy())));
    }
    let mut objects = Objects::new(&repo);
    let how = |windowed, auto_need| How {
        windowed,
        structured: false,
        compact: false,
        window: changed_window,
        auto_need,
    };
    let auto_dedupe_min = std::env::var("RINGO_AUTO_DEDUPE_MIN_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(1024);
    let auto_post_dedupe = std::env::var("RINGO_AUTO_POST_DEDUPE_NEED")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"));
    if mode == "auto" {
        let (material, need) = _build(&repo, base, head, pr_text, budget, &mut objects, how(false, None))?;
        if need <= budget {
            return Ok(material);
        }
        if auto_post_dedupe {
            let compact_how = How {
                windowed: false,
                structured: false,
                compact: true,
                window: changed_window,
                auto_need: None,
            };
            let (deduped, deduped_need) = _build(&repo, base, head, pr_text, budget, &mut objects, compact_how)?;
            if deduped_need <= budget && material.len().saturating_sub(deduped.len()) >= auto_dedupe_min {
                return Ok(deduped);
            }
        }
        let windowed = _build(&repo, base, head, pr_text, budget, &mut objects, how(true, Some(need)))?.0;
        if windowed.len() as i64 <= budget {
            return Ok(windowed);
        }
        // Windows are meant to make the change fit. If they still do not, send whichever is smaller of full and the
        // plain windowed build (what mode='windowed' gives, without auto's explanation and refill); a tie: full.
        let plain = _build(&repo, base, head, pr_text, budget, &mut objects, how(true, None))?.0;
        return Ok(if plain.len() < material.len() { plain } else { material });
    }
    let structured = mode == "structured";
    let compact = mode == "compact";
    let how = How {
        structured,
        compact,
        ..how(mode == "windowed" || structured || compact, None)
    };
    Ok(_build(&repo, base, head, pr_text, budget, &mut objects, how)?.0)
}

struct Added {
    block: String,
    note: String,
    skip: String,
}

/// How a build sends changed files. auto_need: set when auto mode chose windowed because the full change needed that
/// many bytes; windowed changed files are then re-widened.
struct How {
    windowed: bool,
    /// with windowed: large changed Python files keep their changed lines' enclosing units whole
    structured: bool,
    compact: bool,
    window: i64,
    auto_need: Option<i64>,
}

/// A windowed changed file: its lines (long ones cut), its changed lines, where its block sits in the change, and
/// the block as it stands (windows of `width` lines, or the whole file once `whole`).
struct Wide {
    path: String,
    text: String,
    rows: Vec<String>,
    points: BTreeSet<u64>,
    index: usize,
    whole: bool,
    block: String,
    spans: Vec<String>,
    width: i64,
    /// structured mode: the enclosing units of its changed lines (None: plain windows)
    units: Units,
    long: Vec<String>,
    clipped: Vec<String>,
    /// line numbers cut_line shortened
    cut: BTreeSet<i64>,
    /// compact mode: include referenced intra-file definitions outside the changed windows
    include_deps: bool,
    /// compact mode: a referenced definition was cut at DEP_EXPAND_MAX_LINES, or there were over DEP_MAX_DEFS
    deps_cut: bool,
}

fn whole_block(entry: &Wide) -> String {
    format!("=== {} (after the change) ===\n{}", entry.path, entry.text)
}

/// Set a windowed changed file's block, spans and width: windows of +-width lines around its changes. A block that is
/// not smaller in bytes than the whole file (a new file, or windows covering nearly all of it, with their line
/// numbers and outline) is the whole file instead: windowing never sends more than full mode does. In compact mode the
/// windows also hold referenced definitions, within their caps (the manifest lists files cut by them).
fn wide(entry: &mut Wide, width: i64) {
    let (body, spans) = match &entry.units {
        Some(units) => {
            let (body, spans, long, clipped) = structured_windows(&entry.rows, &entry.points, width, units, &entry.cut);
            entry.long = long;
            entry.clipped = clipped;
            (body, spans)
        }
        None => {
            let (body, spans, deps_cut) =
                changed_windows_resolved(&entry.path, &entry.rows, &entry.points, width, entry.include_deps);
            entry.deps_cut = deps_cut;
            (body, spans)
        }
    };
    let block = format!("=== {} (after the change) ===\n{body}", entry.path);
    entry.spans = spans;
    entry.width = width;
    let whole = whole_block(entry);
    if block.len() >= whole.len() {
        entry.block = whole;
        entry.whole = true;
    } else {
        entry.block = block;
    }
}

/// (diff, matched): the diff with the section of each lock file cut to its 'diff --git' line and a stat line, and the
/// set of change indices that were. stats is {change index: (added, deleted)}. A section belongs to a change by its
/// header, 'diff --git a/OLD b/NEW' with plain names, and may have several (a type change prints a deletion and an
/// addition): all of a change's sections become one header line and one stat line. A header that two changes share, or
/// an unusual name, cannot be matched, so those sections stay in the diff.
pub fn replace_generated(
    diff: &str,
    pairs: &[Pair],
    stats: &BTreeMap<usize, (usize, usize)>,
) -> (String, BTreeSet<usize>) {
    // re.split(r'^(?=diff --git )', diff, flags=re.M)
    let starts = diff_section_starts(diff);
    let first = &diff[..starts.first().copied().unwrap_or(diff.len())];
    let sections: Vec<&str> = starts
        .iter()
        .enumerate()
        .map(|(k, &a)| &diff[a..starts.get(k + 1).copied().unwrap_or(diff.len())])
        .collect();
    let mut expected: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, (old, new)) in pairs.iter().enumerate() {
        let (a, b) = (
            old.as_deref()
                .filter(|p| !p.is_empty())
                .or(new.as_deref())
                .unwrap_or(""),
            new.as_deref()
                .filter(|p| !p.is_empty())
                .or(old.as_deref())
                .unwrap_or(""),
        );
        if PLAIN.is_match(a) && PLAIN.is_match(b) {
            expected.entry(format!("diff --git a/{a} b/{b}")).or_default().push(i);
        }
    }
    let mut hits: HashMap<usize, Vec<usize>> = HashMap::new();
    for (k, section) in sections.iter().enumerate() {
        if let Some(owners) = expected
            .get(section.split('\n').next().unwrap_or(""))
            .filter(|o| o.len() == 1)
        {
            hits.entry(owners[0]).or_default().push(k);
        }
    }
    let matched: BTreeSet<usize> = stats
        .keys()
        .copied()
        .filter(|i| hits.get(i).is_some_and(|h| !h.is_empty()))
        .collect();
    let cut: HashMap<usize, (usize, usize)> = matched.iter().map(|i| (hits[i][0], stats[i])).collect();
    let dropped: BTreeSet<usize> = matched.iter().flat_map(|i| hits[i][1..].iter().copied()).collect();
    let mut out = first.to_string();
    for (k, section) in sections.iter().enumerate() {
        match cut.get(&k) {
            Some((a, d)) => {
                out.push_str(section.split('\n').next().unwrap_or(""));
                out.push_str(&format!("\n(generated or lock file: +{a} -{d} lines; not shown)\n"));
            }
            None if dropped.contains(&k) => {}
            None => out.push_str(section),
        }
    }
    (out, matched)
}

/// Render Git's exact patch as UTF-8, encoding only invalid lines or literal marker lines when needed.
fn render_compact_diff(raw: Vec<u8>) -> (String, bool) {
    let invalid = match String::from_utf8(raw) {
        Ok(diff) => return (diff, false),
        Err(invalid) => invalid.into_bytes(),
    };
    let mut diff = String::with_capacity(invalid.len());
    for row in invalid.split_inclusive(|&b| b == b'\n') {
        if let Ok(line) = std::str::from_utf8(row)
            && !line.starts_with(DIFF_ESCAPE)
        {
            diff.push_str(line);
        } else {
            diff.push_str(DIFF_ESCAPE);
            STANDARD.encode_string(row, &mut diff);
            diff.push('\n');
        }
    }
    (diff, true)
}

/// Byte bounds of unique diff sections for ordinary added paths. Git's fixed hunk prefixes keep source lines
/// distinct from section headers. The PR description and other material never enter this parser.
fn added_sections<'a>(diff: &str, pairs: &'a [Pair]) -> HashMap<&'a str, Option<(usize, usize)>> {
    static HEADER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^diff --git [^\n]*").unwrap());
    let expected: HashMap<String, &str> = pairs
        .iter()
        .filter_map(|(old, new)| old.is_none().then_some(new.as_deref()).flatten())
        .filter(|path| {
            !path.is_empty()
                && path.bytes().all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b))
                && !is_noise(path)
                && !READMES.contains(&path.rsplit('/').next().unwrap_or(""))
        })
        .map(|path| (format!("diff --git a/{path} b/{path}"), path))
        .collect();
    let mut sections = HashMap::new();
    let mut headers = HEADER.find_iter(diff).peekable();
    while let Some(header) = headers.next() {
        if let Some(&path) = expected.get(header.as_str()) {
            let end = headers.peek().map_or(diff.len(), |next| next.start());
            sections
                .entry(path)
                .and_modify(|section| *section = None)
                .or_insert(Some((header.start(), end)));
        }
    }
    sections
}

/// Number of source lines iff this single new-file hunk represents the validated UTF-8 blob exactly.
fn added_diff_lines(section: &str, path: &str, text: &str) -> Option<usize> {
    static INDEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^index 0{4,64}\.\.[0-9a-f]{4,64}$").unwrap());
    let (_, body) = section.split_once('\n')?;
    let mut fields = body.splitn(6, '\n');
    if fields.next()? != "new file mode 100644"
        || !INDEX.is_match(fields.next()?)
        || fields.next()? != "--- /dev/null"
        || fields.next()? != format!("+++ b/{path}")
        || text.is_empty()
    {
        return None;
    }
    let ended = text.ends_with('\n');
    let lines = text.bytes().filter(|&b| b == b'\n').count() + usize::from(!ended);
    let range = if lines == 1 { String::new() } else { format!(",{lines}") };
    if fields.next()? != format!("@@ -0,0 +1{range} @@") {
        return None;
    }
    let mut body = fields.next()?;
    for row in text.split_inclusive('\n') {
        body = body.strip_prefix('+')?.strip_prefix(row)?;
    }
    let tail = if ended { "" } else { "\n\\ No newline at end of file\n" };
    (body == tail).then_some(lines)
}

/// (material, bytes of the change alone: PR text, diff, changed files, README).
fn _build(
    repo: &Path,
    base: &str,
    head: &str,
    pr_text: Option<&str>,
    budget: i64,
    objects: &mut Objects,
    how: How,
) -> Result<(String, i64)> {
    let How {
        windowed,
        structured,
        compact,
        window,
        auto_need,
    } = how;
    let base_id = commit(repo, base, "base")?;
    let head_id = commit(repo, head, "head")?;
    let mb = py::strip(&git(repo, &["merge-base", &base_id, &head_id])?).to_string();
    let mut revs: Vec<&str> = Vec::new();
    for r in [head_id.as_str(), mb.as_str(), base_id.as_str()] {
        if !revs.contains(&r) {
            revs.push(r);
        }
    }
    complete(repo, &revs)?;
    let mut diff_args = vec![
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "-M",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ];
    if compact {
        diff_args.extend([
            "--output-indicator-new=+",
            "--output-indicator-old=-",
            "--output-indicator-context= ",
        ]);
    }
    let revisions = format!("{base_id}...{head_id}");
    diff_args.push(&revisions);
    let (diff, diff_escaped) = if compact {
        render_compact_diff(git_binary(repo, &diff_args)?)
    } else {
        (git(repo, &diff_args)?, false)
    };
    let pairs = changes(repo, &mb, &head_id)?;
    let sections = if compact {
        added_sections(&diff, &pairs)
    } else {
        HashMap::new()
    };
    let changed: Vec<String> = pairs
        .iter()
        .filter_map(|(_, new)| new.clone().filter(|n| !n.is_empty()))
        .collect();
    // windowed, by change index: (added, removed) line counts, new-side changed lines, and how it counts as generated
    let mut stats: BTreeMap<usize, (usize, usize)> = BTreeMap::new();
    let mut points: HashMap<usize, BTreeSet<u64>> = HashMap::new();
    let mut kinds: BTreeMap<usize, &'static str> = BTreeMap::new();
    let mut neighbors: HashMap<usize, BTreeSet<u64>> = HashMap::new();
    let mut u0_texts: Option<Vec<String>> = None;
    if windowed {
        let texts = diff_texts(repo, &mb, &head_id, &pairs)?;
        for (i, ((old, new), text)) in pairs.iter().zip(&texts).enumerate() {
            stats.insert(i, change_counts(text));
            points.insert(i, new_points(text));
            if structured {
                neighbors.insert(i, deletion_neighbors(text));
            }
            if !(compact && new.as_deref().is_some_and(|path| READMES.contains(&path)))
                && let Some(kind) = generated_kind_of(repo, &mb, &head_id, old.as_deref(), new.as_deref(), objects)?
            {
                kinds.insert(i, kind);
            }
        }
        u0_texts = Some(texts);
    }
    let pair_of: HashMap<&str, usize> = pairs
        .iter()
        .enumerate()
        .filter_map(|(i, (_, new))| new.as_deref().filter(|n| !n.is_empty()).map(|n| (n, i)))
        .collect();
    let mut parts: Vec<String> = Vec::new();
    if let Some(pr) = pr_text {
        parts.push(format!("=== PR description ===\n{pr}"));
    }
    let diff_at = parts.len();
    let diff_label = "=== change.diff ===\n";
    let diff_start = if compact {
        parts.iter().map(|part| part.len() + 1).sum::<usize>() + diff_label.len()
    } else {
        0
    };
    parts.push(format!("{diff_label}{diff}"));
    let mut submodules = Vec::new();
    let mut wfiles: Vec<Wide> = Vec::new(); // windowed changed files, in change order
    let mut fallbacks: Vec<String> = Vec::new(); // structured mode: large changed files windowed without structure, and why
    let (mut compact_count, mut compact_saved) = (0, 0);
    let mut units_of: Option<HashMap<usize, Result<Units>>> = None; // by place in `changed`, asked for in one go
    for (idx, path) in changed.iter().enumerate() {
        let text = blob(repo, &head_id, path, Some(objects))?;
        let label = format!("=== {path} (after the change) ===\n");
        let coverage = sections
            .get(path.as_str())
            .and_then(|section| *section)
            .filter(|_| !kinds.contains_key(&pair_of[path.as_str()]))
            .zip(text.as_deref())
            .and_then(|((start, end), text)| {
                added_diff_lines(&diff[start..end], path, text).map(|lines| (start, end, lines))
            });
        let mut wide_entry = None;
        let block = match text {
            Some(_) if windowed && kinds.contains_key(&pair_of[path.as_str()]) => {
                let (added, deleted) = stats[&pair_of[path.as_str()]];
                parts.push(format!(
                    "=== {path} (generated or lock file; not shown) ===\n+{added} -{deleted} lines\n"
                ));
                continue;
            }
            Some(text)
                if windowed && text.len() > WHOLE_FILE as usize && !(compact && READMES.contains(&path.as_str())) =>
            {
                let raw = line_rows(&text);
                let cut: BTreeSet<i64> = raw
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| r.chars().count() > LONG_LINE)
                    .map(|(n, _)| n as i64 + 1)
                    .collect();
                let at = pair_of[path.as_str()];
                let mut units = None;
                if structured && path.ends_with(".py") {
                    if units_of.is_none() {
                        // Every large Python file from here on goes to one python3. A file that cannot be read ends the
                        // list: its own turn in this loop reports it, after the errors of the files before it.
                        let mut asked = vec![(idx, text.clone(), unit_points(&raw, &points[&at], &neighbors[&at]))];
                        for (later, path) in changed.iter().enumerate().skip(idx + 1) {
                            let at = pair_of[path.as_str()];
                            if !path.ends_with(".py")
                                || kinds.contains_key(&at)
                                || (compact && READMES.contains(&path.as_str()))
                            {
                                continue;
                            }
                            let Ok(source) = blob(repo, &head_id, path, Some(objects)) else {
                                break;
                            };
                            if let Some(source) = source.filter(|s| s.len() > WHOLE_FILE as usize) {
                                let wanted = unit_points(&line_rows(&source), &points[&at], &neighbors[&at]);
                                asked.push((later, source, wanted));
                            }
                        }
                        let requests: Vec<_> = asked.iter().map(|(_, s, p)| (s.as_str(), p)).collect();
                        let found = python_units_many(&requests)?;
                        units_of = Some(asked.iter().map(|(n, ..)| *n).zip(found).collect());
                    }
                    units = units_of
                        .as_mut()
                        .and_then(|found| found.remove(&idx))
                        .unwrap_or_else(|| Err(Error::os(format!("python_units gave no answer for {path}"))))?;
                    if units.is_none() {
                        let reason = if text.replace("\r\n", "").contains('\r') {
                            "lone CR makes AST and git line coordinates differ"
                        } else {
                            "does not parse as Python"
                        };
                        fallbacks.push(format!("{path}: {reason}; windowed"));
                    }
                } else if structured {
                    fallbacks.push(format!("{path}: no structure parser for this language; windowed"));
                }
                let mut entry = Wide {
                    path: path.clone(),
                    rows: raw.into_iter().map(cut_line).collect(),
                    text,
                    points: points[&at].clone(),
                    index: parts.len(),
                    whole: false,
                    block: String::new(),
                    spans: Vec::new(),
                    width: window,
                    units,
                    long: Vec::new(),
                    clipped: Vec::new(),
                    cut,
                    include_deps: compact,
                    deps_cut: false,
                };
                wide(&mut entry, window);
                let block = entry.block.clone();
                wide_entry = Some(entry);
                block
            }
            Some(text) => format!("{label}{text}"),
            None => match tree_entry(repo, &head_id, path)? {
                Some(e) if e[1] == "commit" => {
                    submodules.push(format!("{path} at {}", e[2]));
                    format!(
                        "{label}(submodule at commit {}; its contents are not in this repository and are not shown)\n",
                        e[2]
                    )
                }
                _ => format!("{label}(binary or not UTF-8 text; not shown)\n"),
            },
        };
        if let Some((start, end, lines)) = coverage {
            let reference = format!(
                "{label}(Complete source in change.diff, new-file hunk, lines 1-{lines}. File patch at byte offset {}, length {}.)\n",
                diff_start + start,
                end - start,
            );
            if reference.len() < block.len() {
                compact_count += 1;
                compact_saved += (block.len() - reference.len()) as i64;
                parts.push(reference);
                continue;
            }
        }
        wfiles.extend(wide_entry);
        parts.push(block);
    }
    let locks: BTreeMap<usize, (usize, usize)> = kinds
        .iter()
        .filter(|(_, k)| **k == "lock")
        .map(|(i, _)| (*i, stats[i]))
        .collect();
    let mut matched = BTreeSet::new();
    if !locks.is_empty() && !compact {
        let (cut, m) = replace_generated(&diff, &pairs, &locks);
        parts[diff_at] = format!("=== change.diff ===\n{cut}");
        matched = m;
    }
    let mut readme = None;
    for r in READMES {
        if !changed.iter().any(|c| c == r) && objects.read(&head_id, r)?.is_some_and(|(kind, _)| kind == "blob") {
            readme = Some(r);
            break;
        }
    }
    if let Some(r) = readme
        && let Some(text) = blob(repo, &head_id, r, Some(objects))?
    {
        parts.push(format!("=== {r} ===\n{text}"));
    }
    let mut required = parts.join("\n");
    let change_bytes = required.len() as i64;
    let (syms, owners) = symbols_with_texts(repo, &mb, &head_id, &pairs, Some(objects), u0_texts.as_deref())?;
    let mut exclude: BTreeSet<String> = changed.iter().cloned().collect();
    exclude.extend(readme.map(str::to_string));
    let found = matches(repo, &head_id, &syms, &owners, &exclude)?;

    let names = |list: &[String]| {
        let mut s = list.iter().take(LISTED).cloned().collect::<Vec<_>>().join(", ");
        if s.is_empty() {
            s = "none".to_string();
        }
        if list.len() > LISTED {
            s.push_str(&format!(", ... and {} more", list.len() - LISTED));
        }
        s
    };
    let always = [
        pr_text.map(|_| "the PR description".to_string()),
        Some("the three-dot diff".to_string()),
        Some(format!("{} changed file(s) at head", changed.len())),
        readme.map(str::to_string),
    ];
    let always = always.into_iter().flatten().collect::<Vec<_>>().join(", ");
    let (mut cut_notes, mut kept_notes): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    for (&i, &kind) in &kinds {
        let name = pairs[i]
            .1
            .as_deref()
            .filter(|n| !n.is_empty())
            .or(pairs[i].0.as_deref())
            .unwrap_or("");
        let (a, d) = stats[&i];
        if kind == "lock" && matched.contains(&i) {
            cut_notes.push(format!("{name}: +{a} -{d} lines"));
        } else if kind == "lock" && !compact {
            kept_notes.push(format!(
                "{name}: generated or lock file; diff kept (could not be matched)"
            ));
        } else if kind == "lock" {
            kept_notes.push(format!("{name}: +{a} -{d} lines; full diff kept"));
        } else {
            kept_notes.push(format!(
                "{name}: +{a} -{d} lines; file block shown as a stat line (marked generated); diff kept"
            ));
        }
    }
    let manifest = |added: &[Added], skipped: &[String], unreadable: &[String], wfiles: &[Wide]| -> String {
        let mut lines = vec![
            "=== context manifest ===".to_string(),
            format!(
                "Built by Ringo from git objects, read-only: base {base_id}, head {head_id}, merge-base {mb}; budget {budget} bytes{}.",
                if compact {
                    "; changed files: compact"
                } else if structured {
                    "; changed files: structured"
                } else if windowed {
                    "; changed files: windowed"
                } else {
                    ""
                }
            ),
        ];
        if let Some(need) = auto_need {
            lines.push(format!(
                "(auto mode: windowed because the change alone is {need} bytes, over the {budget}-byte budget)"
            ));
        }
        lines.push(format!("Always included: {always}."));
        if compact {
            lines.push(format!(
                "Complete added files covered by the diff: {compact_count}; saved {compact_saved} file-block bytes."
            ));
        }
        if diff_escaped {
            lines.push(format!(
                "Diff at byte offset {diff_start}, length {}. Decode each {} line from base64, including its original line ending.",
                diff.len(),
                DIFF_ESCAPE.trim_end(),
            ));
        }
        if windowed {
            let wnotes: Vec<String> = wfiles
                .iter()
                .filter(|w| !w.whole)
                .map(|w| {
                    if w.spans.is_empty() {
                        format!("{}: no changed lines of {}", w.path, w.rows.len())
                    } else {
                        format!("{}: lines {} of {}", w.path, w.spans.join(", "), w.rows.len())
                    }
                })
                .collect();
            lines.push("Changed files sent as windows:".to_string());
            lines.extend(listing(&wnotes));
            let deps_cut: Vec<String> = wfiles
                .iter()
                .filter(|w| w.deps_cut && !w.whole)
                .map(|w| w.path.clone())
                .collect();
            if !deps_cut.is_empty() {
                lines.push(format!(
                    "Changed files whose referenced definitions were cut ({DEP_EXPAND_MAX_LINES}-line or {DEP_MAX_DEFS}-definition cap):"
                ));
                lines.extend(listing(&deps_cut));
            }
            lines.push("Generated or lock files shown as a stat line (file block and diff):".to_string());
            lines.extend(listing(&cut_notes));
            lines.push("Generated or lock files whose diff was kept:".to_string());
            lines.extend(listing(&kept_notes));
        }
        if structured {
            let each = |pick: fn(&Wide) -> &Vec<String>| -> Vec<String> {
                wfiles
                    .iter()
                    .filter(|w| !w.whole)
                    .flat_map(|w| pick(w).iter().map(move |u| format!("{}: {u}", w.path)))
                    .collect()
            };
            lines.push(format!(
                "Enclosing units over {UNIT_LINES} lines, windowed instead of whole:"
            ));
            lines.extend(listing(&each(|w| &w.long)));
            lines.push("Enclosing units shown line by line with long lines cut (not their exact text):".to_string());
            lines.extend(listing(&each(|w| &w.clipped)));
            lines.push("Large changed files windowed without structure:".to_string());
            lines.extend(listing(&fallbacks));
        }
        lines.extend([
            format!(
                "Changed symbols searched with word matches at head ({}): {}.",
                syms.len(),
                names(&syms)
            ),
            format!(
                "Classes of changed methods, searched for subclasses only ({}): {}.",
                owners.len(),
                names(&owners)
            ),
            "Added as unchanged context, in order:".to_string(),
        ]);
        lines.extend(listing(&added.iter().map(|a| a.note.clone()).collect::<Vec<_>>()));
        lines.push("Left out for the byte budget:".to_string());
        lines.extend(listing(skipped));
        lines.push("Left out as binary or not UTF-8:".to_string());
        lines.extend(listing(unreadable));
        if !submodules.is_empty() {
            lines.push("Changed submodules, shown only as their commit:".to_string());
            lines.extend(listing(&submodules));
        }
        lines.push(
            "Everything else in the repository was not included; a claim that rests on it is still a question."
                .to_string(),
        );
        lines.join("\n") + "\n"
    };
    // bytes a manifest line adds; lines past LISTED are summarized, so they cost nothing
    let note = |items: &mut Vec<String>, line: String| -> i64 {
        let cost = format!("- {line}\n").len() as i64;
        items.push(line);
        if items.len() <= LISTED { cost } else { 0 }
    };
    let (mut added, mut skipped, mut unreadable): (Vec<Added>, Vec<String>, Vec<String>) = (vec![], vec![], vec![]);
    // Bytes so far: the change, the empty manifest, and slack for the '... and N more' lines. Exact check at the end.
    let mut used = required.len() as i64 + 1 + manifest(&added, &skipped, &unreadable, &wfiles).len() as i64 + 3 * 40;
    // Leave the removed bytes out of the unchanged-context allowance instead of refilling it.
    let selection_budget = budget - compact_saved;
    for (path, entry) in rank(found) {
        let why = describe(&entry.why);
        let label = format!("=== {path} (unchanged, at head) ===\n");
        let room = selection_budget
            - used
            - 1
            - label.len() as i64
            - format!("- {path}: lines ; {why}\n").len() as i64
            - " (partial: 000 of 000 windows)".len() as i64;
        if room <= 0 {
            used += note(&mut skipped, format!("{path}: {why}"));
            continue;
        }
        let text = match blob(repo, &head_id, &path, Some(objects)) {
            Ok(text) => text,
            Err(e) if e.is(Exc::Context) => None,
            Err(e) => return Err(e),
        };
        let Some(mut text) = text else {
            used += note(&mut unreadable, path);
            continue;
        };
        if windowed {
            text = cut_long_lines(&text);
        }
        let (block, line) = if (text.len() as i64) <= WHOLE_FILE.min(room) {
            (label + &text, format!("{path}: whole file; {why}"))
        } else {
            let (shown, spans, count) = windows(&text, &entry.lines, room);
            if shown.is_empty() {
                used += note(&mut skipped, format!("{path}: {why}"));
                continue;
            }
            let partial = if spans.len() == count {
                String::new()
            } else {
                format!(" (partial: {} of {count} windows)", spans.len())
            };
            (
                label + &shown,
                format!("{path}: lines {}{partial}; {why}", spans.join(", ")),
            )
        };
        let cost = 1 + block.len() as i64;
        added.push(Added {
            block,
            note: line.clone(),
            skip: format!("{path}: {why}"),
        });
        used += cost
            + if added.len() <= LISTED {
                format!("- {line}\n").len() as i64
            } else {
                0
            };
    }
    let material =
        |required: &str, added: &[Added], skipped: &[String], unreadable: &[String], wfiles: &[Wide]| -> String {
            let mut all = vec![required];
            all.extend(added.iter().map(|a| a.block.as_str()));
            let m = manifest(added, skipped, unreadable, wfiles);
            all.push(&m);
            all.join("\n")
        };
    while !added.is_empty()
        && material(&required, &added, &skipped, &unreadable, &wfiles).len() as i64 > selection_budget
    {
        // only if the estimate above was short
        let last = added.pop().expect("not empty");
        skipped.insert(0, last.skip);
    }
    if skipped.len() > 1
        && (compact || (required.len() as i64) < budget)
        && budget < material(&required, &added, &skipped, &unreadable, &wfiles).len() as i64
    {
        let summary = format!("{} unchanged file(s) that reference the change", skipped.len());
        if !compact || summary.len() + 3 < listing(&skipped).iter().map(|line| line.len() + 1).sum::<usize>() {
            skipped = vec![summary];
        }
    }
    if auto_need.is_some() {
        // Auto mode: the windows were the price of fitting; the context blocks are placed, so spend what is left on
        // wider windows. Steps in order: every file at 60 lines, then at 150, then whole; a file takes a step only if
        // the whole material still fits the budget.
        let steps: Vec<Option<i64>> = REFILL_STEPS
            .iter()
            .filter(|&&s| s > window)
            .map(|&s| Some(s))
            .chain([None])
            .collect();
        for step in steps {
            for k in 0..wfiles.len() {
                if wfiles[k].whole {
                    continue;
                }
                let before = (
                    wfiles[k].block.clone(),
                    wfiles[k].spans.clone(),
                    wfiles[k].width,
                    wfiles[k].whole,
                );
                match step {
                    None => {
                        wfiles[k].block = whole_block(&wfiles[k]);
                        wfiles[k].whole = true;
                    }
                    Some(width) => wide(&mut wfiles[k], width),
                }
                let index = wfiles[k].index;
                let was_part = std::mem::replace(&mut parts[index], wfiles[k].block.clone());
                let was = std::mem::replace(&mut required, parts.join("\n"));
                if material(&required, &added, &skipped, &unreadable, &wfiles).len() as i64 > budget {
                    (wfiles[k].block, wfiles[k].spans, wfiles[k].width, wfiles[k].whole) = before;
                    parts[index] = was_part;
                    required = was;
                }
            }
        }
    }
    let result = material(&required, &added, &skipped, &unreadable, &wfiles);
    let excess = result.len() as i64 - budget;
    if excess > 0 {
        // the change itself (PR text, diff, changed files, README) is over budget: context blocks were dropped
        // first; the manifest says by how much instead of sending oversized material silently. Mirrors context.py.
        let overflow = format!(
            "Over the budget by {excess} bytes before this notice: required material and its manifest do not fit. Additional context \
             may have been omitted. A claim that rests on what is not shown is still a question."
        );
        let mut out = String::new();
        out.push_str(&required);
        for a in &added {
            out.push('\n');
            out.push_str(&a.block);
        }
        out.push('\n');
        out.push_str(&manifest(&added, &skipped, &unreadable, &wfiles));
        out.push_str(&overflow);
        out.push('\n');
        return Ok((out, change_bytes));
    }
    Ok((result, change_bytes))
}

#[cfg(test)]
mod compact_binding_tests {
    use super::*;
    #[test]
    fn compact_follows_local_values_and_marks_unfinished_expressions_cut() {
        let mut rows = vec![String::new(); 200];
        rows[1] = "    rate: float = 0.25 if premium else 0.05".into();
        rows[199] = "    return price * (1 - rate / 100)".into();
        let points = BTreeSet::from([200]);
        let (body, _, cut) = changed_windows_resolved("price.py", &rows, &points, 5, true);
        assert!(body.contains("0.25 if premium") && !cut);
        rows[1] = r#"    rate = "("  # ["#.into();
        assert!(!changed_windows_resolved("price.py", &rows, &points, 5, true).2);
        // A continued expression is reported as cut; the file is still windowed, never sent whole.
        rows[1] = "    rate = (".into();
        let (body, spans, cut) = changed_windows_resolved("price.py", &rows, &points, 5, true);
        assert!(cut && body.contains("rate = ("));
        assert!(!spans.contains(&"1-200".to_string()), "{spans:?}");
    }

    #[test]
    fn definition_span_ignores_brackets_in_triple_quoted_strings_and_array_types() {
        let mut help_rows = vec![r#"HELP = """Usage (see docs"#.to_string()];
        help_rows.extend((0..200).map(|i| format!("line {i} (x")));
        help_rows.push(r#"""""#.to_string());
        assert_eq!(
            definition_span(&help_rows, 1, true, DEP_EXPAND_MAX_LINES),
            ((1, 1), false)
        );
        assert_eq!(strip_literals_and_comments("x = '''a(b''' + f(", true), "x =  + f(");
        let rs_rows: Vec<String> = [
            "pub fn new(",
            "    key: [u8; 32],",
            "    n: usize,",
            ") -> Self {",
            "    Self { key, n }",
            "}",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(
            definition_span(&rs_rows, 1, false, DEP_EXPAND_MAX_LINES),
            ((1, 6), false)
        );
        let decl_rows: Vec<String> = ["fn f(a: u8,", "   b: u8);", "fn g() {}"].map(String::from).to_vec();
        assert_eq!(
            definition_span(&decl_rows, 1, false, DEP_EXPAND_MAX_LINES),
            ((1, 2), false)
        );
    }

    #[test]
    fn compact_multiline_signatures_include_function_bodies() {
        let mut py_rows = vec![String::new(); 120];
        py_rows[0] = "def compute_price(".into();
        py_rows[1] = "    base: float,".into();
        py_rows[2] = "    discount: float,".into();
        py_rows[3] = ") -> float:".into();
        py_rows[4] = "    return base * (1.0 - discount)".into();
        py_rows[5] = "def unrelated():".into();
        py_rows[6] = "    return 0".into();
        py_rows[119] = "total = compute_price(100.0, 0.2)".into();
        let (py_body, _, py_cut) = changed_windows_resolved("pricing.py", &py_rows, &BTreeSet::from([120]), 5, true);
        assert!(py_body.contains("return base * (1.0 - discount)"), "{py_body}");
        assert!(!py_cut);

        let mut rs_rows = vec![String::new(); 120];
        rs_rows[0] = "pub fn compute_total<T>(".into();
        rs_rows[1] = "    subtotal: T,".into();
        rs_rows[2] = "    tax_rate: T,".into();
        rs_rows[3] = ") -> T".into();
        rs_rows[4] = "where".into();
        rs_rows[5] = "    T: Copy + std::ops::Add<Output = T>".into();
        rs_rows[6] = "{".into();
        rs_rows[7] = "    subtotal + tax_rate".into();
        rs_rows[8] = "}".into();
        rs_rows[119] = "let total = compute_total(10, 2);".into();
        let (rs_body, _, rs_cut) = changed_windows_resolved("pricing.rs", &rs_rows, &BTreeSet::from([120]), 5, true);
        assert!(rs_body.contains("subtotal + tax_rate"), "{rs_body}");
        assert!(!rs_cut);
    }

    #[test]
    fn word_boundaries_and_literal_scanner_match_edge_cases() {
        assert_eq!(kind("def x\u{301} ", "x\u{301}"), "reference");
        assert_eq!(kind("def x\u{301}a", "x\u{301}"), "definition");
        assert_eq!(kind("class Sub(Base):", "Base"), "subclass");
        assert_eq!(kind("class Foo : public Base, public ns::Other {", "Base"), "subclass");
        let words = Word::new(&["load".into(), "load_config".into(), "café".into()]);
        let mut seen = Vec::new();
        words.visit("x = load_config(); café(load)", |s| seen.push(s));
        assert_eq!(seen, ["load_config", "café", "load"]);
        let words = Word::new(&["caf".into(), "café".into()]);
        seen.clear();
        words.visit("café()", |s| seen.push(s));
        assert_eq!(seen, ["caf"]);
        assert_eq!(kind("class C extends FooBar Baz {", "Foo"), "reference");
        assert_eq!(kind("impl<T> mod::MyTrait for Item {", "MyTrait"), "subclass");
        assert_eq!(match_constant("LIMIT = 10"), Some("LIMIT"));
        assert_eq!(match_constant("LIMIT == 10"), None);
        assert_eq!(match_local_binding("let val = 1"), Some("val"));
        assert_eq!(match_local_binding("val => 1"), None);
        assert_eq!(match_local_binding("val == 1"), None);
        assert_eq!(
            strip_literals_and_comments("a = 'unclosed + (x)", true),
            "a = 'unclosed + (x)"
        );
        assert_eq!(
            strip_literals_and_comments(r#"s = "a\"b" + f() # drop"#, true),
            "s =  + f() "
        );
        assert_eq!(
            strip_literals_and_comments("x = 1 # keep // drop", false),
            "x = 1 # keep // drop"
        );
        assert_eq!(strip_literals_and_comments("x = 1 // drop", false), "x = 1 ");
    }
}
