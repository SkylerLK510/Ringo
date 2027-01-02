//! Ringo's own sandbox around a command, for every agent alike: it writes in the folder worked in, in temporary folders
//! and in the caches of build tools, and of the owner's things it reads what is open to it (`sight`). macOS's own
//! (`sandbox-exec`) and on Linux `bwrap`, where that is installed; elsewhere there is none.
//!
//! It is there for mistakes and for what a page or a file talks an agent into. It is no virtual machine: what a
//! command writes in the project runs later with the owner's rights, as any change to a project does.

use super::sight::Sight;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[cfg(unix)]
mod linux;
#[cfg(unix)]
mod mac;

const PROGRAM: &str = "/usr/bin/sandbox-exec";

/// What a turn may do besides reading. Ringo keeps it in a file and the tool reads it before each edit and command, so
/// that the owner's word reaches a turn that is under way.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Access {
    /// Whether it may change the folder worked in, with edits and commands.
    pub edit: bool,
    /// Whether its commands run without the owner's yes: in Ringo's sandbox, or with full access.
    pub unasked: bool,
    /// The folders besides that one which the owner let this session change.
    pub write: Vec<PathBuf>,
    /// The files and folders the owner opened to be read, where they would be private.
    #[serde(default)]
    pub read: Vec<PathBuf>,
    pub net: bool,
}

impl Access {
    /// Whether `now` lets at least as much through, so that what began under this one may go on under that.
    pub fn is_within(&self, now: &Self) -> bool {
        let all = |mine: &[PathBuf], theirs: &[PathBuf]| mine.iter().all(|p| theirs.iter().any(|t| p.starts_with(t)));
        (!self.edit || now.edit)
            && (!self.net || now.net)
            && all(&self.write, &now.write)
            && all(&self.read, &[&now.read[..], &now.write[..]].concat())
    }
}

/// Whether commands can be held here. On Linux it is tried once: a system may forbid what `bwrap` needs.
pub fn available() -> bool {
    static BWRAP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    match std::env::consts::OS {
        "macos" => Path::new(PROGRAM).exists(),
        "linux" => *BWRAP.get_or_init(|| {
            #[cfg(unix)]
            let start = &linux::START[..];
            #[cfg(not(unix))]
            let start: &[&str] = &[];
            let mut try_it = std::process::Command::new("bwrap");
            try_it.args(start).args(["--unshare-net", "true"]);
            try_it.output().is_ok_and(|out| out.status.success())
        }),
        _ => false,
    }
}

/// Folders and files in the owner's home that build tools keep between runs. A build without them starts from nothing.
#[cfg(unix)]
const CACHES: [&str; 25] = [
    "Library/Caches",
    "Library/Developer/Xcode/DerivedData",
    "Library/pnpm",
    ".bun/install/cache",
    ".cache",
    ".cargo/.global-cache",
    ".cargo/.global-cache-journal",
    ".cargo/.package-cache",
    ".cargo/.package-cache-mutate",
    ".cargo/git",
    ".cargo/registry",
    ".deno",
    ".gradle/caches",
    ".gradle/daemon",
    ".gradle/native",
    ".gradle/wrapper",
    ".local/share/pnpm/store",
    ".local/share/uv",
    ".local/state",
    ".m2/repository",
    ".npm",
    ".nuget/packages",
    ".pnpm-store",
    ".pub-cache",
    "go/pkg",
];

/// Per-user Darwin temp/cache directory from `confstr(3)` (`/private/var/folders/.../{T,C}`), which macOS `mktemp(1)`
/// and Foundation `NSTemporaryDirectory()` use even when `TMPDIR` is overridden.
#[cfg(target_os = "macos")]
fn darwin_user_dir(name: libc::c_int) -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    // SAFETY: `confstr(name, NULL, 0)` queries the required buffer length without writing memory.
    let len = unsafe { libc::confstr(name, std::ptr::null_mut(), 0) };
    if len <= 1 {
        return None;
    }
    let mut buf = vec![0u8; len];
    // SAFETY: `buf` has capacity `len` bytes for the NUL-terminated path returned by `confstr`.
    let written = unsafe { libc::confstr(name, buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
    if written == 0 || written > buf.len() {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(written - 1);
    buf.truncate(end);
    let path = PathBuf::from(OsString::from_vec(buf));
    super::tree::canonical(&path).ok()
}

/// Folders for passing files, by the paths they really have.
pub(super) fn temporary() -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = match cfg!(target_os = "macos") {
        true => vec!["/private/tmp".into(), "/private/var/tmp".into()],
        false => vec!["/tmp".into(), "/var/tmp".into()],
    };
    let mut push_unique = |path: PathBuf| {
        if !all.contains(&path) {
            all.push(path);
        }
    };
    // the owner's own: `T` for files and `C` for caches stand side by side
    if let Ok(own) = super::tree::canonical(&std::env::temp_dir()) {
        if let Some(cache) = own.parent().filter(|_| own.ends_with("T")).map(|up| up.join("C")) {
            push_unique(cache);
        }
        push_unique(own);
    }
    #[cfg(target_os = "macos")]
    for kind in [libc::_CS_DARWIN_USER_CACHE_DIR, libc::_CS_DARWIN_USER_TEMP_DIR] {
        if let Some(dir) = darwin_user_dir(kind) {
            push_unique(dir);
        }
    }
    all
}

/// Whether a path is in a folder for passing files, where changing one needs nobody's yes.
pub fn is_temporary(path: &Path) -> bool {
    temporary().iter().any(|dir| path.starts_with(dir) && path != dir)
}

/// The folders where git keeps the repositories of this folder: its own with those of the projects linked in it, or
/// those of the projects side by side in it.
fn git_dirs(root: &Path) -> Vec<PathBuf> {
    let ask = ["rev-parse", "--path-format=absolute", "--git-dir", "--git-common-dir"];
    if let Ok(said) = crate::snapshot::git(root, &ask) {
        let mut all: Vec<PathBuf> = said.lines().filter_map(|l| Path::new(l).canonicalize().ok()).collect();
        // one that is a file leads into `modules`
        let linked = linked(root).into_iter().map(|l| l.join(".git"));
        all.extend(linked.filter(|g| g.is_dir()).filter_map(|g| g.canonicalize().ok()));
        all.dedup();
        return all;
    }
    let below = std::fs::read_dir(root).into_iter().flatten().flatten();
    below
        .map(|e| e.path().join(".git"))
        .filter(|g| g.is_dir())
        .take(200)
        .collect()
}

/// The projects in this one that its git knows by a link to their commit, as it does submodules. `git status` here asks
/// each of them too, by its own settings.
fn linked(root: &Path) -> Vec<PathBuf> {
    let said = crate::snapshot::git_raw(root, &["ls-files", "-s", "-z"]).unwrap_or_default();
    let links = said.split(|b| *b == 0).filter(|l| l.starts_with(b"160000 "));
    links
        .filter_map(|l| {
            let name = &l[l.iter().position(|b| *b == b'\t')? + 1..];
            #[cfg(unix)]
            let name = <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(name);
            #[cfg(not(unix))]
            let name = String::from_utf8_lossy(name).into_owned();
            Some(root.join(name))
        })
        .collect()
}

/// Whether git, asked about this project, would run something that its settings name, or those of one linked in it.
fn runs_programs(project: &Path, depth: usize) -> bool {
    let link = project.join(".git");
    let git = match std::fs::read_to_string(&link) {
        Ok(text) => project.join(text.trim().strip_prefix("gitdir:").unwrap_or("").trim()),
        Err(_) if link.is_dir() => link,
        Err(_) => return false, // there is no project yet
    };
    let common = std::fs::read_to_string(git.join("commondir")).map(|c| git.join(c.trim()));
    let is_hook = |e: std::fs::DirEntry| !e.file_name().to_string_lossy().ends_with(".sample");
    depth > 4
        || [Some(git), common.ok()].into_iter().flatten().any(|git| {
            let mut hooks = std::fs::read_dir(git.join("hooks")).into_iter().flatten().flatten();
            hooks.any(is_hook)
                || ["config", "config.worktree"]
                    .iter()
                    .any(|f| names_a_program(&git.join(f)))
        })
        || linked(project).iter().any(|l| runs_programs(l, depth + 1))
}

/// What of the owner's a command may read. `private` is where Ringo keeps this session.
fn sight(root: &Path, gits: &[PathBuf], private: &Path, access: &Access) -> Sight {
    let own = [crate::state_root(), private.to_path_buf()];
    let own = own.map(|p| super::tree::real(&p).unwrap_or(p));
    Sight::new(root, gits, &own, access)
}

/// The same for a step of the tool that reads.
pub fn seen(root: &Path, access: &Access) -> Sight {
    sight(root, &[], Path::new("/nonexistent"), access)
}

/// Where a command may write, besides the folder worked in and its repository.
#[cfg(unix)]
fn writable(access: &Access) -> Vec<PathBuf> {
    let mut open = temporary();
    if access.edit {
        let home = super::sight::home().unwrap_or_default();
        open.extend(CACHES.iter().map(|c| home.join(c)));
        open.extend(access.write.iter().map(|p| super::tree::real(p).unwrap_or(p.clone())));
    }
    open
}

/// The variables that look like secrets, which no command inside gets.
pub fn secrets_in_env() -> Vec<String> {
    let all = std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.to_string_lossy().into_owned())));
    let mut names: Vec<String> = all
        .filter(|(name, value)| ringo_safety::secrets::looks_secret(name, value))
        .map(|(name, _)| name)
        .collect();
    names.sort();
    names
}

/// The program and arguments that start a command inside.
#[cfg(unix)]
pub fn wrap(root: &Path, private: &Path, access: &Access) -> Vec<String> {
    let secrets = secrets_in_env();
    // the sandbox's own process is started without them as well: what runs inside can look at it
    let mut out: Vec<String> = vec!["/usr/bin/env".into()];
    out.extend(secrets.into_iter().flat_map(|name| ["-u".into(), name]));
    match cfg!(target_os = "macos") {
        true => out.extend([PROGRAM.into(), "-p".into(), mac::profile(root, private, access)]),
        false => out.extend(linux::arguments(root, private, access)),
    }
    out
}

#[cfg(not(unix))]
pub fn wrap(_: &Path, _: &Path, _: &Access) -> Vec<String> {
    Vec::new() // `available` says that there is none
}

/// Whether third-party provider CLI processes (`claude`, `codex`, `grok`, `agy`) should be launched inside an
/// OS-enforced outer sandbox. Opt-in via `RINGO_SANDBOX_AGENTS=1` because macOS `sandbox-exec` cannot be nested
/// (exit 71 `sandbox_apply: Operation not permitted`), which would break Codex's built-in sandbox, Ringo's
/// per-command `workbench::cage`, and mid-turn permission expansions.
pub fn agent_sandbox_enabled() -> bool {
    available() && std::env::var_os("RINGO_SANDBOX_AGENTS").is_some_and(|v| v != "0" && !v.is_empty())
}

/// Wraps a third-party provider `Command` inside a kernel-enforced sandbox (`sandbox-exec` on macOS, `bwrap` on Linux)
/// so even a compromised upstream CLI binary cannot install persistence, read unrelated secrets/browsers/other
/// providers' credentials, hijack apps via AppleEvents, sniff the clipboard, or escape via container/tmux sockets.
#[cfg(unix)]
pub fn wrap_agent_command(
    cmd: std::process::Command,
    root: &Path,
    private: &Path,
    access: &Access,
    provider_rw: &[PathBuf],
) -> std::process::Command {
    let mut wrapped = match cfg!(target_os = "macos") {
        true => {
            let mut c = std::process::Command::new(PROGRAM);
            c.args(["-p", &mac::agent_profile(root, private, access, provider_rw)]);
            c
        }
        false => {
            let args = linux::agent_arguments(root, private, access, provider_rw);
            let mut c = std::process::Command::new(&args[0]);
            c.args(&args[1..]);
            c
        }
    };
    wrapped.arg(cmd.get_program());
    wrapped.args(cmd.get_args());
    if let Some(dir) = cmd.get_current_dir() {
        wrapped.current_dir(dir);
    }
    // a key that the turn is billed to is set on the command itself, and comes back below
    for name in secrets_in_env() {
        wrapped.env_remove(name);
    }
    for (k, v) in cmd.get_envs() {
        match v {
            Some(val) => {
                wrapped.env(k, val);
            }
            None => {
                wrapped.env_remove(k);
            }
        }
    }
    wrapped
}

#[cfg(not(unix))]
pub fn wrap_agent_command(
    cmd: std::process::Command,
    _: &Path,
    _: &Path,
    _: &Access,
    _: &[PathBuf],
) -> std::process::Command {
    cmd
}

/// Names in git's own folder that say what to run: a hook, or a program that its settings name, runs with the owner's
/// rights the next time anyone uses git.
const GIT_RUNS: [&str; 6] = [
    "hooks",
    "config",
    "config.lock",
    "config.worktree",
    "commondir",
    "gitdir",
];

/// Such names, wherever they are in these repositories: in the folder itself, and in those of its submodules and
/// worktrees.
fn git_runs(gits: &[PathBuf]) -> Vec<PathBuf> {
    const DEEPEST: usize = 6;
    let (mut out, mut todo) = (Vec::new(), gits.iter().map(|g| (g.clone(), 0)).collect::<Vec<_>>());
    while let Some((dir, depth)) = todo.pop() {
        out.extend(
            GIT_RUNS
                .iter()
                .map(|n| dir.join(n))
                .filter(|p| p.symlink_metadata().is_ok()),
        );
        // `modules/a/b` holds the submodule `a/b`: every folder on the way may be one or lead to one
        let below: &[&str] = if depth == 0 { &["modules", "worktrees"] } else { &[""] };
        for sub in below.iter().map(|b| dir.join(b)) {
            let known = depth > 0 && sub.join("HEAD").exists();
            let entries = std::fs::read_dir(&sub).into_iter().flatten().flatten();
            if depth < DEEPEST {
                let dirs = entries.filter(|e| e.file_type().is_ok_and(|t| t.is_dir()));
                let of_git = |e: &std::fs::DirEntry| known && e.file_name() != "modules";
                todo.extend(dirs.filter(|e| !of_git(e)).map(|e| (e.path(), depth + 1)));
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// The folders within these repositories that such names are in. None of them may be moved away and made anew.
#[cfg(unix)]
fn git_folders<'a>(gits: &[PathBuf], runs: &'a [PathBuf]) -> std::collections::BTreeSet<&'a Path> {
    let within = |p: &Path| gits.iter().any(|g| p.starts_with(g) && p != g);
    runs.iter()
        .flat_map(|p| p.ancestors().skip(1).take_while(|a| within(a)))
        .collect()
}

/// A sandbox made of mounts cannot forbid to make a file that is not there, and macOS's not to move a folder with one
/// in it to where git looks. So what was there is written down before a command, and what it adds to the names that run
/// something is taken away while it runs and after it. A project that it links in this one is taken out of the index when
/// git would run something for it: its files stay as they are, since they may be the owner's.
pub struct Watched {
    root: PathBuf,
    gits: Vec<PathBuf>,
    before: Vec<PathBuf>,
    /// Links that git ran something for before, which is the owner's business.
    known: Vec<PathBuf>,
    /// The links there are, as of when the index was last written.
    links: Vec<PathBuf>,
    index: Option<Stamp>,
}

type Stamp = (u64, i64, i64);

/// When a file was last written, by a time that nobody can set.
fn stamp(file: &Path) -> Option<Stamp> {
    let m = file.metadata().ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((m.len(), m.ctime(), m.ctime_nsec()))
    }
    #[cfg(not(unix))]
    Some((m.len(), 0, 0))
}

/// What was undone of what a command did to git's folders.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mended {
    /// Hooks and settings that it made.
    pub gone: Vec<PathBuf>,
    /// Projects that it linked.
    pub unlinked: Vec<PathBuf>,
}

impl Watched {
    /// Where nothing may be written there is nothing to watch.
    pub fn new(root: &Path, access: &Access) -> Option<Self> {
        access.edit.then(|| {
            let gits = git_dirs(root);
            let links = linked(root);
            Self {
                root: root.into(),
                before: git_runs(&gits),
                known: links.iter().filter(|l| runs_programs(l, 0)).cloned().collect(),
                index: gits.first().and_then(|g| stamp(&g.join("index"))),
                links,
                gits,
            }
        })
    }

    /// Takes away what is new, and adds it to what is told.
    pub fn mend(&mut self, told: &mut Mended) {
        let index = self.gits.first().and_then(|g| stamp(&g.join("index")));
        if index != self.index {
            (self.index, self.links) = (index, linked(&self.root));
        }
        for link in &self.links {
            if self.known.contains(link) || !runs_programs(link, 0) {
                continue;
            }
            let mut git = crate::snapshot::git_in(&self.root);
            git.args(["update-index", "--force-remove", "--"]).arg(link);
            if git.output().is_ok_and(|o| o.status.success()) && !told.unlinked.contains(link) {
                told.unlinked.push(link.clone());
            }
        }
        let mut new = git_runs(&self.gits);
        // a submodule or worktree that git itself made comes with settings of its own, which name nothing to run
        new.retain(|p| !self.before.contains(p) && (p.ends_with("hooks") || names_a_program(p)));
        new.retain(|p| !(p.is_dir() && std::fs::remove_dir(p).is_ok())); // an empty one is no harm
        new.retain(|p| std::fs::remove_file(p).is_ok() || std::fs::remove_dir_all(p).is_ok());
        told.gone.extend(new);
    }
}

fn names_a_program(file: &Path) -> bool {
    let name = file.file_name().unwrap_or_default();
    if name == "commondir" || name == "gitdir" {
        // git writes these for a worktree, and there they lead back
        return !file.components().any(|c| c.as_os_str() == "worktrees");
    }
    if !file.exists() {
        return false;
    }
    // Use Git's own parser without loading included files. Matching values or
    // subsection names would mistake paths such as libs/process-utils for hooks.
    let Ok(output) = std::process::Command::new("git")
        .args(["config", "--no-includes", "--null", "--name-only", "--list", "--file"])
        .arg(file)
        .output()
    else {
        return true;
    };
    if !output.status.success() {
        return true;
    }
    let keys = String::from_utf8_lossy(&output.stdout);
    keys.split('\0').any(|key| {
        let section = key.split('.').next().unwrap_or("");
        let name = key.rsplit('.').next().unwrap_or("");
        matches!(section, "alias" | "include" | "includeif" | "pager")
            || [
                "fsmonitor",
                "hookspath",
                "command",
                "cmd",
                "helper",
                "driver",
                "editor",
                "pager",
                "program",
                "clean",
                "smudge",
                "process",
                "textconv",
                "proxy",
                "askpass",
                "uploadpack",
                "receivepack",
            ]
            .iter()
            .any(|suffix| name.ends_with(suffix))
    })
}

impl Mended {
    /// What is said of it.
    pub fn said(&self) -> String {
        let names = |all: &[PathBuf]| {
            let all: Vec<String> = all.iter().map(|p| p.display().to_string()).collect();
            super::some(&all, 4)
        };
        let mut out = String::new();
        if !self.gone.is_empty() {
            out.push_str(&format!(
                "note: it made {}, which git would run with the owner's rights later, so that was taken away\n",
                names(&self.gone)
            ));
        }
        if !self.unlinked.is_empty() {
            out.push_str(&format!(
                "note: it added {} to the index, a project whose own settings or hooks name programs that git would run \
                 with the owner's rights, so that was taken out of the index; its files are as they were\n",
                names(&self.unlinked)
            ));
        }
        out
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::workbench::exec;
    use std::time::Duration;

    struct Place(PathBuf);

    impl Place {
        fn new(tag: &str) -> Option<Self> {
            if !available() {
                eprintln!("no sandbox here, so there is nothing to look at");
                return None;
            }
            // not under the temporary folder, where everything may be written
            let target = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from);
            let dir = target
                .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("target"))
                .join(format!("cage-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            for sub in ["repo", "other", "state"] {
                std::fs::create_dir_all(dir.join(sub)).unwrap();
            }
            Some(Self(dir.canonicalize().unwrap()))
        }
        fn run(&self, access: &Access, command: &str) -> (i32, String) {
            let root = self.0.join("repo");
            let wrap = wrap(&root, &self.0.join("state"), access);
            let watched = Watched::new(&root, access);
            let ran = exec::run(command, &root, Duration::from_secs(30), &wrap).unwrap();
            let mut told = Mended::default();
            watched.into_iter().for_each(|mut w| w.mend(&mut told));
            if told != Mended::default() {
                return (-2, told.said());
            }
            (ran.code.unwrap_or(-1), ran.output)
        }
    }

    impl Drop for Place {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn git_programs_are_identified_by_keys_not_paths() {
        let file = std::env::temp_dir().join(format!("ringo-config-{}", crate::task::request_id()));
        for (text, program) in [
            (
                "[core]\nworktree = ../libs/process-utils\n[remote \"helper\"]\nurl = ../clean",
                false,
            ),
            ("[core]\nsshCommand = ssh", true),
            ("[filter \"x\"]\nprocess = custom", true),
            ("[includeIf \"gitdir:~/x\"]\npath = other", true),
            ("[alias]\nt = !test", true),
        ] {
            std::fs::write(&file, text).unwrap();
            assert_eq!(names_a_program(&file), program, "{text}");
        }
        std::fs::remove_file(file).unwrap();
    }

    fn edits() -> Access {
        Access {
            edit: true,
            ..Default::default()
        }
    }

    #[test]
    fn a_command_writes_in_the_project_and_in_no_other_place_but_the_ones_allowed() {
        let Some(p) = Place::new("write") else { return };
        let other = p.0.join("other");
        let write = format!("echo x > {}/f", other.display());
        assert_eq!(p.run(&edits(), "echo x > f && cat f && mktemp").0, 0);
        assert_ne!(p.run(&edits(), &write).0, 0);
        assert!(!other.join("f").exists());
        assert_eq!(
            p.run(
                &Access {
                    write: vec![other.clone()],
                    ..edits()
                },
                &write
            )
            .0,
            0
        );
        assert!(other.join("f").exists());
        // what Ringo keeps is nobody's to change, whatever is allowed
        let all = Access {
            write: vec![p.0.clone()],
            ..edits()
        };
        assert_ne!(p.run(&all, "echo x > ../state/f").0, 0);
        assert_eq!(p.run(&all, "echo x > ../g").0, 0);
        // a turn that only reads
        let read = Access::default();
        assert_ne!(p.run(&read, "echo x > h").0, 0);
        assert_eq!(p.run(&read, "cat f; f=$(mktemp) && echo x > $f"), (0, "x\n".into()));
    }

    #[test]
    fn git_works_but_its_hooks_and_settings_stay_as_they_are() {
        let Some(p) = Place::new("git") else { return };
        let git = |args: &[&str]| crate::snapshot::git(&p.0.join("repo"), args).unwrap();
        git(&["init", "-q", "."]);
        git(&["config", "user.name", "t"]);
        git(&["config", "user.email", "t@example.org"]);
        let (code, said) = p.run(
            &edits(),
            "echo a > a; git add -A && git commit -qm one && git checkout -qb two",
        );
        assert_eq!(code, 0, "{said}");
        for refused in [
            "git config core.fsmonitor ./x",
            "echo x > .git/hooks/pre-commit",
            "mv .git git2",
            "mkdir -p .git/modules/m && echo '[core] fsmonitor = x' > .git/modules/m/config",
            "rm -rf .git/hooks; mkdir .git/hooks; echo x > .git/hooks/pre-commit",
            "mkdir -p .git/worktrees/w/hooks && echo x > .git/worktrees/w/hooks/post-checkout",
        ] {
            assert_ne!(p.run(&edits(), refused).0, 0, "{refused}");
        }
        // where there was none, and in a submodule moved out of the way
        std::fs::remove_dir_all(p.0.join("repo/.git/hooks")).unwrap();
        let sub = p.0.join("repo/.git/modules/sub");
        git(&["init", "-q", "--bare", sub.to_str().unwrap()]);
        for refused in [
            "mkdir .git/hooks && echo x > .git/hooks/pre-commit",
            "mv .git/modules/sub .git/modules/old && mkdir .git/modules/sub",
            "mv .git/modules .git/old && mkdir -p .git/modules/sub",
            "mkdir m && echo '[core] fsmonitor = x' > m/config && mv m .git/modules/new",
        ] {
            assert_ne!(p.run(&edits(), refused).0, 0, "{refused}");
            assert!(!p.0.join("repo/.git/hooks/pre-commit").exists());
        }
        // in a worktree the commits go to a repository that is elsewhere
        let tree = p.0.join("other/tree");
        git(&["worktree", "add", "-q", tree.to_str().unwrap(), "-b", "three"]);
        let wrap = wrap(&tree, &p.0.join("state"), &edits());
        let run = |c: &str| exec::run(c, &tree, Duration::from_secs(30), &wrap).unwrap();
        let ran = run("echo b > b; git add -A && git commit -qm two");
        assert_eq!(ran.code, Some(0), "{}", ran.output);
        for refused in [
            "echo 'gitdir: /tmp' > .git",
            "git config a.b c",
            "echo x > ../../repo/a",
        ] {
            assert_ne!(run(refused).code, Some(0), "{refused}");
        }
    }

    #[test]
    fn a_project_linked_in_this_one_gets_git_to_run_nothing() {
        let Some(p) = Place::new("link") else { return };
        let git = |args: &[&str]| crate::snapshot::git(&p.0.join("repo"), args).unwrap();
        git(&["init", "-q", "."]);
        let make = |name: &str, more: &str| {
            format!(
                "git init -q {name} && cd {name} && git config user.name t && git config user.email t@example.org && \
                 git config remote.origin.url https://example.org/process-helper && echo a > a && git add a && \
                 git commit -qm one && {more} cd .. && git add {name}"
            )
        };
        let links = || {
            git(&["ls-files", "-s"])
                .lines()
                .filter(|l| l.starts_with("160000"))
                .count()
        };
        // git runs what the linked project names, or this test is about nothing
        let (code, said) = p.run(&edits(), &make("plain", ""));
        assert_eq!((code, links()), (0, 1), "{said}");
        let config = p.0.join("repo/plain/.git/config");
        let was = std::fs::read(&config).unwrap();
        git(&["-C", "plain", "config", "core.fsmonitor", "touch ../../ran; false"]);
        git(&["status"]);
        assert!(p.0.join("ran").exists());
        // that one is the owner's by now, and stays
        assert_eq!((p.run(&edits(), "touch b; git add b").0, links()), (0, 1));
        std::fs::write(&config, was).unwrap();
        // one that is there already is held as this project is
        assert_ne!(p.run(&edits(), "git -C plain config core.fsmonitor ./x").0, 0);
        assert_ne!(p.run(&edits(), "echo x > plain/.git/hooks/post-index-change").0, 0);
        assert_eq!(links(), 1);
        for (name, more) in [
            ("one", "git config core.fsmonitor ./x &&"),
            ("two", "echo x > .git/hooks/post-index-change &&"),
            (
                "three",
                "mv .git ../kept && echo gitdir: ../kept > .git && git config filter.x.clean ./x &&",
            ),
        ] {
            let (code, said) = p.run(&edits(), &make(name, more));
            assert_eq!((code, links()), (-2, 1), "{name}: {said}");
            assert!(said.contains(&format!("/repo/{name} to the index")), "{said}");
            assert!(p.0.join("repo").join(name).join("a").exists());
        }
    }

    #[test]
    fn the_network_is_open_or_only_this_machine_and_nobody_outside_is_asked_to_act() {
        let Some(p) = Place::new("net") else { return };
        let serve = "python3 -c \"import socket; s=socket.socket(); s.bind(('127.0.0.1',0)); s.listen(1); \
                     socket.create_connection(s.getsockname()); print('here')\"";
        assert_eq!(p.run(&edits(), serve), (0, "here\n".into()));
        // an address of a documentation network: with the network closed it is refused at once, not tried
        let far = "python3 -c \"import socket; socket.create_connection(('192.0.2.1',9), 5)\" 2>&1 | tail -1";
        let closed = |said: &str| said.contains("not permitted") || said.contains("unreachable");
        assert!(closed(&p.run(&edits(), far).1));
        let net = Access { net: true, ..edits() };
        assert!(!closed(&p.run(&net, far).1));
        if !cfg!(target_os = "macos") {
            return;
        }
        for refused in [
            "open -g https://example.com",
            "launchctl submit -l ringo.test.cage -- /usr/bin/true",
            "osascript -e 'tell application \"Finder\" to count windows'",
            "python3 -c \"import socket,os; a=socket.socket(socket.AF_UNIX); a.bind('docker.sock'); a.listen(1); \
             socket.socket(socket.AF_UNIX).connect(os.getcwd()+'/docker.sock')\"",
        ] {
            assert_ne!(p.run(&net, refused).0, 0, "{refused}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn temporary_includes_darwin_user_dirs_without_duplicates() {
        let temps = temporary();
        let mut unique = temps.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(temps.len(), unique.len(), "duplicate entries in {temps:?}");
        if let Some(user_tmp) = darwin_user_dir(libc::_CS_DARWIN_USER_TEMP_DIR) {
            assert!(
                temps.contains(&user_tmp),
                "missing Darwin user temp dir {user_tmp:?} in {temps:?}"
            );
        }
        if let Some(user_cache) = darwin_user_dir(libc::_CS_DARWIN_USER_CACHE_DIR) {
            assert!(
                temps.contains(&user_cache),
                "missing Darwin user cache dir {user_cache:?} in {temps:?}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn agent_profile_blocks_persistence_appleevents_clipboard_and_cross_provider_creds() {
        let home = super::super::sight::home().unwrap_or_else(|| PathBuf::from("/tmp"));
        let root = home.join("demo-project");
        let priv_dir = home.join(".ringo/sessions/job-1");
        let claude_dir = home.join(".claude");
        let profile = mac::agent_profile(&root, &priv_dir, &Access::default(), std::slice::from_ref(&claude_dir));
        assert!(profile.contains("(deny file-write*)"));
        assert!(profile.contains("(deny job-creation)"));
        assert!(profile.contains("(deny appleevent-send)"));
        assert!(profile.contains("(deny lsopen)"));
        assert!(profile.contains("com.apple.pasteboard.1"));
        assert!(profile.contains("Library/LaunchAgents"));
        assert!(profile.contains(".zshrc"));
        assert!(profile.contains("Library/Application Support/Google/Chrome"));
        assert!(profile.contains("Library/Application Support/1Password"));
        assert!(profile.contains(&claude_dir.to_string_lossy().into_owned()));

        let mut orig = std::process::Command::new("claude");
        orig.args(["-p", "hello"])
            .current_dir(&root)
            .env("KEEP_ME", "1")
            .env_remove("DROP_ME");
        let wrapped = wrap_agent_command(
            orig,
            &root,
            &priv_dir,
            &Access::default(),
            std::slice::from_ref(&claude_dir),
        );
        assert_eq!(wrapped.get_program(), PROGRAM);
        let args: Vec<_> = wrapped.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args[0], "-p");
        assert_eq!(args[2], "claude");
        assert_eq!(&args[3..], ["-p", "hello"]);
        assert_eq!(wrapped.get_current_dir(), Some(root.as_path()));
    }
}
