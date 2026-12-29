//! What an agent may see of the owner's things. The home folder is closed, and in it stand open: the project, the
//! folder the project is in, what build tools need, and what the owner opened. A list of secrets alone would always
//! miss one (`~/token.txt`); here what is on no list is private, and the owner is asked.
//!
//! Commands are held to it by the sandbox (`cage`) and the steps that read by the tool itself. With full access
//! nothing is closed.

use super::cage::Access;
use super::tree::real;
use regex::Regex;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

/// Other places that hold the owner's things: disks that are plugged in, and in WSL the whole of Windows.
const DISKS: [&str; 4] = ["/Volumes", "/mnt", "/media", "/run/media"];

/// What build tools, version managers and agents' skills need, below the home folder.
const TOOLS: &[&str] = &[
    ".CFUserTextEncoding",
    ".agents",
    ".android",
    ".asdf",
    ".asdfrc",
    ".bazelisk",
    ".bazelrc",
    ".bun",
    ".bundle",
    ".cabal",
    ".cache",
    ".cargo",
    ".ccache",
    ".choosenim",
    ".clang-format",
    ".clang-tidy",
    ".claude/CLAUDE.md",
    ".claude/agents",
    ".claude/commands",
    ".claude/plugins",
    ".claude/rules",
    ".claude/skills",
    ".cocoapods",
    ".codex/AGENTS.md",
    ".codex/plugins",
    ".codex/prompts",
    ".codex/rules",
    ".codex/skills",
    ".composer",
    ".conan",
    ".conan2",
    ".conda",
    ".condarc",
    ".config/black",
    ".config/ccache",
    ".config/clangd",
    ".config/fnm",
    ".config/fontconfig",
    ".config/git",
    ".config/go",
    ".config/jj",
    ".config/matplotlib",
    ".config/mise",
    ".config/mypy",
    ".config/nextest",
    ".config/nix",
    ".config/nixpkgs",
    ".config/npm",
    ".config/pip",
    ".config/pnpm",
    ".config/pycodestyle",
    ".config/ruff",
    ".config/uv",
    ".config/yarn",
    ".coursier",
    ".cpan",
    ".cpanm",
    ".curlrc",
    ".dart",
    ".dart-tool",
    ".dartServer",
    ".deno",
    ".dotnet",
    ".editorconfig",
    ".elan",
    ".flutter",
    ".fnm",
    ".foundry",
    ".fvm",
    ".gem",
    ".gemrc",
    ".ghcup",
    ".gitattributes",
    ".gitconfig",
    ".gitignore",
    ".gitignore_global",
    ".gnupg/common.conf",
    ".gnupg/gpg-agent.conf",
    ".gnupg/gpg.conf",
    ".gnupg/public-keys.d",
    ".gnupg/pubring.gpg",
    ".gnupg/pubring.kbx",
    ".gnupg/trustdb.gpg",
    ".gradle",
    ".hex",
    ".inputrc",
    ".ivy2",
    ".java-version",
    ".jenv",
    ".julia",
    ".juliaup",
    ".konan",
    ".local/bin",
    ".local/include",
    ".local/lib",
    ".local/libexec",
    ".local/opt",
    ".local/share/NuGet",
    ".local/share/bash-completion",
    ".local/share/fnm",
    ".local/share/fonts",
    ".local/share/gem",
    ".local/share/go",
    ".local/share/man",
    ".local/share/mise",
    ".local/share/nvm",
    ".local/share/pipx",
    ".local/share/pnpm",
    ".local/share/pypoetry",
    ".local/share/rtx",
    ".local/share/rustup",
    ".local/share/uv",
    ".local/share/virtualenv",
    ".local/share/virtualenvs",
    ".local/state",
    ".m2",
    ".mailmap",
    ".mamba",
    ".matplotlib",
    ".mise",
    ".mix",
    ".nimble",
    ".nix-defexpr",
    ".nix-profile",
    ".node-gyp",
    ".node-version",
    ".npm",
    ".npmrc",
    ".nuget",
    ".nvm",
    ".nvmrc",
    ".opam",
    ".pip",
    ".pipx",
    ".pnpm-state",
    ".pnpm-store",
    ".poetry",
    ".proto",
    ".pub-cache",
    ".pyenv",
    ".pylintrc",
    ".python-version",
    ".rbenv",
    ".ruby-version",
    ".rustup",
    ".rvm",
    ".rye",
    ".sbt",
    ".sdkman",
    ".ssh/config",
    ".ssh/config.d",
    ".ssh/known_hosts",
    ".ssh/known_hosts2",
    ".stack",
    ".swiftly",
    ".swiftpm",
    ".templateengine",
    ".terminfo",
    ".tool-versions",
    ".vcpkg",
    ".virtualenvs",
    ".volta",
    ".wasmer",
    ".wasmtime",
    ".wgetrc",
    ".yarn",
    ".yarnrc",
    ".yarnrc.yml",
    ".zig",
    ".zls",
    ".zvm",
    "Android",
    "Applications",
    "Library/Android",
    "Library/Application Support/Coursier",
    "Library/Application Support/JetBrains/Toolbox",
    "Library/Application Support/fnm",
    "Library/Application Support/go",
    "Library/Application Support/mise",
    "Library/Application Support/org.swift.swiftpm",
    "Library/Application Support/pip",
    "Library/Application Support/pnpm",
    "Library/Application Support/pypoetry",
    "Library/Application Support/uv",
    "Library/Application Support/virtualenv",
    "Library/Caches",
    "Library/Developer",
    "Library/Fonts",
    "Library/Frameworks",
    "Library/Java",
    "Library/Perl",
    "Library/Preferences/.GlobalPreferences.plist",
    "Library/Preferences/com.apple.dt.Xcode.plist",
    "Library/Python",
    "Library/org.swift.swiftpm",
    "Library/pnpm",
    "anaconda3",
    "go",
    "mambaforge",
    "miniconda3",
    "miniforge3",
    "perl5",
];

/// Keys, passwords, histories and conversations. Closed also inside a folder that is open, unless they are what was
/// opened: a yes to a folder is not a yes to these.
const SECRETS: &[&str] = &[
    ".age",
    ".android/adbkey",
    ".authinfo",
    ".authinfo.gpg",
    ".aws",
    ".azure",
    ".bash_history",
    ".boto",
    ".cache/BraveSoftware",
    ".cache/chromium",
    ".cache/google-chrome",
    ".cache/huggingface/stored_tokens",
    ".cache/huggingface/token",
    ".cache/mozilla",
    ".cache/thunderbird",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".claude.json",
    ".claude/.credentials.json",
    ".claude/history.jsonl",
    ".claude/projects",
    ".codex/auth.json",
    ".codex/history.jsonl",
    ".codex/sessions",
    ".composer/auth.json",
    ".config/age",
    ".config/gcloud",
    ".config/gh",
    ".config/git/credentials",
    ".config/hub",
    ".config/op",
    ".config/rclone",
    ".config/sops",
    ".docker",
    ".gem/credentials",
    ".gemini/oauth_creds.json",
    ".git-credentials",
    ".gnupg",
    ".kube",
    ".local/share/gem/credentials",
    ".local/share/keyrings",
    ".mozilla",
    ".my.cnf",
    ".mysql_history",
    ".netrc",
    ".node_repl_history",
    ".password-store",
    ".pgpass",
    ".psql_history",
    ".pypirc",
    ".python_history",
    ".s3cfg",
    ".ssh",
    ".terraform.d/credentials.tfrc.json",
    ".vault-token",
    ".zsh_history",
    ".zsh_sessions",
    "Library/Caches/Arc",
    "Library/Caches/BraveSoftware",
    "Library/Caches/Firefox",
    "Library/Caches/Google/Chrome",
    "Library/Caches/Mozilla",
    "Library/Caches/Vivaldi",
    "Library/Caches/com.apple.Safari",
    "Library/Caches/com.operasoftware.Opera",
    "Library/Cookies",
    "Library/Keychains",
    "_netrc",
];

/// The owner's own papers. Opened file by file, or folder by folder below them, never as a whole.
const PERSONAL: &[&str] = &[
    "Desktop",
    "Documents",
    "Downloads",
    "Library",
    "Movies",
    "Music",
    "Pictures",
    "Public",
    "Videos",
];

/// Settings of tools in which some people keep a password. Such a one is closed when it has one in it.
const SETTINGS: &[&str] = &[
    ".bundle/config",
    ".cargo/config",
    ".cargo/config.toml",
    ".condarc",
    ".config/npm/npmrc",
    ".config/pip/pip.conf",
    ".config/uv/uv.toml",
    ".curlrc",
    ".gemrc",
    ".gradle/gradle.properties",
    ".gradle/init.gradle",
    ".gradle/init.gradle.kts",
    ".m2/settings.xml",
    ".npmrc",
    ".nuget/NuGet/NuGet.Config",
    ".pip/pip.conf",
    ".wgetrc",
    ".yarnrc",
    ".yarnrc.yml",
    "Library/Application Support/pip/pip.conf",
];

fn holds_a_secret(path: &Path) -> bool {
    static SIGNS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"_auth|passw|token|secret|credential|api[_-]?key|://[^/\s:@]+:[^/\s@]+@").expect("a regex")
    });
    // what cannot be read here is no use to a tool either
    std::fs::read(path).is_ok_and(|b| SIGNS.is_match(&String::from_utf8_lossy(&b).to_ascii_lowercase()))
}

/// The owner's home folder, by its real path; `None` where there is none to speak of.
pub fn home() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?);
    let home = super::tree::canonical(&home).unwrap_or(home);
    home.parent().is_some().then_some(home)
}

/// Whether a path is a key, a password or a history, or lies among them.
pub fn is_secret(path: &Path) -> bool {
    home().is_some_and(|home| secret_below(&home, path))
}

/// Whether a path written relative to a home folder (from a command line, where `HOME` may be unset and case may vary)
/// names a secret location. Collapses `.` and `..` before matching so `a/../gh` still matches `.config/gh`.
pub(crate) fn is_secret_rel(rel: &str) -> bool {
    let mut parts: Vec<String> = Vec::new();
    for seg in rel.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s.to_ascii_lowercase()),
        }
    }
    if parts.is_empty() {
        return false;
    }
    let normalized = parts.join("/");
    let path = Path::new(&normalized);
    if SECRETS.iter().any(|s| path.starts_with(s.to_ascii_lowercase())) && !is_public_key(path) {
        return true;
    }
    home().is_some_and(|home| {
        let joined = home.join(rel);
        SETTINGS
            .iter()
            .any(|name| normalized.eq_ignore_ascii_case(name) && holds_a_secret(&joined))
    })
}

fn secret_below(home: &Path, path: &Path) -> bool {
    path.strip_prefix(home).is_ok_and(|p| {
        is_listed(p, SECRETS) && !is_public_key(path)
            || SETTINGS.iter().any(|name| p == Path::new(name)) && holds_a_secret(path)
    })
}

fn is_listed(path: &Path, list: &[&str]) -> bool {
    list.iter().any(|s| path.starts_with(s))
}

fn is_public_key(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "pub") && path.parent().is_some_and(|d| d.ends_with(".ssh"))
}

/// Whether a yes to this folder would be a yes to more than anybody has in mind: the home folder, one that holds it,
/// or one of those where all of the owner's papers are.
pub fn is_too_wide(folder: &Path) -> bool {
    home().is_some_and(|home| is_too_wide_below(&home, folder))
}

fn is_too_wide_below(home: &Path, folder: &Path) -> bool {
    home.starts_with(folder)
        || folder
            .strip_prefix(home)
            .is_ok_and(|p| PERSONAL.iter().any(|own| p == Path::new(own)))
}

/// The files and folders an owner names in a message of theirs, by full path. To name one is to say that it may be
/// read. Not one that holds a secret, and not a whole home folder: those are asked about.
pub fn named_in(message: &str) -> Vec<PathBuf> {
    const MOST: usize = 50;
    let mut out: Vec<PathBuf> = Vec::new();
    let mut rest = message;
    while let Some(at) = rest.find(['/', '~']) {
        let (before, from) = rest.split_at(at);
        rest = &from[1..];
        let last = before.chars().next_back();
        let starts = last.is_none_or(|c| c.is_whitespace() || "\"'`([{<:=,".contains(c));
        if !starts || !(from.starts_with('/') || from.starts_with("~/")) {
            continue;
        }
        let quote = last.filter(|c| "\"'`".contains(*c));
        let (mut word, mut chars) = (String::new(), from.char_indices());
        while let Some((_, c)) = chars.next() {
            match c {
                // a file dropped on a terminal has its spaces escaped
                '\\' if quote.is_none() => word.extend(chars.next().map(|(_, c)| c)),
                c if quote == Some(c) || c == '\n' || quote.is_none() && c.is_whitespace() => break,
                c => word.push(c),
            }
        }
        rest = chars.as_str();
        // `see /a/b.` and `/a/b:10-20`
        let mut word = word.as_str();
        while !word.is_empty() {
            if let Some(path) = exists(word) {
                if !out.contains(&path) && !is_secret(&path) && !is_too_wide(&path) {
                    out.push(path);
                }
                break;
            }
            let cut = word.trim_end_matches(|c: char| c.is_alphanumeric() || c == '/' || c == '_');
            word = cut.strip_suffix(|_: char| true).unwrap_or("");
        }
        if out.len() >= MOST {
            break;
        }
    }
    out
}

fn exists(name: &str) -> Option<PathBuf> {
    let path = match name.strip_prefix("~/") {
        Some(rest) => home()?.join(rest),
        None => PathBuf::from(name),
    };
    super::tree::canonical(&path).ok()
}

/// The settings git reads, wherever they are, and what they name: one git cannot read stops every git command.
fn git_files(root: &Path) -> Vec<PathBuf> {
    static LAST: Mutex<Option<(PathBuf, Vec<PathBuf>)>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((of, files)) = &*last
        && of == root
    {
        return files.clone();
    }
    const NAMING: [&str; 6] = [
        "blame.ignorerevsfile",
        "commit.template",
        "core.attributesfile",
        "core.excludesfile",
        "core.hookspath",
        "gpg.ssh.allowedsignersfile",
    ];
    let said = crate::snapshot::git(root, &["config", "--list", "--show-origin", "-z"]).unwrap_or_default();
    let mut files: Vec<PathBuf> = Vec::new();
    let mut parts = said.split('\0');
    while let (Some(origin), Some(entry)) = (parts.next(), parts.next()) {
        let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
        let named = NAMING.contains(&key).then_some(value);
        for name in [origin.strip_prefix("file:"), named].into_iter().flatten() {
            if let Some(path) = exists(name).filter(|_| name.starts_with(['/', '~']))
                && !files.contains(&path)
                && !is_secret(&path)
                && !is_too_wide(&path)
            {
                files.push(path);
            }
        }
    }
    *last = Some((root.into(), files.clone()));
    files
}

/// The rules, for one project and one moment. The last one that fits a path decides; what none fits is open.
#[derive(Clone, Debug, Default)]
pub struct Sight {
    rules: Vec<(PathBuf, bool)>,
    /// Names below home that are links, and where they lead: a rule is about the place itself.
    pub links: Vec<(PathBuf, PathBuf)>,
    /// The folder the project is in, when it is open: `.env` files of the projects in it are not.
    pub near: Option<PathBuf>,
    /// How many of the rules come first: those for whole folders, before the ones for single places in them.
    pub wide: usize,
    /// Closed though they are in a folder that was opened, so nothing there may be moved into view either.
    pub kept: Vec<PathBuf>,
}

pub(super) fn is_env(name: &str) -> bool {
    name == ".envrc"
        || name
            .strip_prefix(".env")
            .is_some_and(|r| r.is_empty() || r.starts_with('.'))
            && ![".example", ".sample", ".template", ".dist"]
                .iter()
                .any(|w| name.ends_with(w))
}

impl Sight {
    /// `gits` are the folders of the project's repository, `own` is what Ringo keeps.
    pub fn new(root: &Path, gits: &[PathBuf], own: &[PathBuf], access: &Access) -> Self {
        match home() {
            Some(home) => Self::of(&home, root, gits, own, access),
            None => Self::default(),
        }
    }

    pub fn of(home: &Path, root: &Path, gits: &[PathBuf], own: &[PathBuf], access: &Access) -> Self {
        Self::of_with_temps(home, root, gits, own, access, &super::cage::temporary())
    }

    fn of_with_temps(
        home: &Path,
        root: &Path,
        gits: &[PathBuf],
        own: &[PathBuf],
        access: &Access,
        temps: &[PathBuf],
    ) -> Self {
        let mut out = Self::default();
        let below = |names: &[&str]| names.iter().map(|n| home.join(n)).collect::<Vec<_>>();
        out.rules.push((home.into(), false));
        out.rules.extend(DISKS.iter().map(|d| (PathBuf::from(d), false)));
        for named in below(TOOLS) {
            let there = real(&named).unwrap_or_else(|| named.clone());
            if there != named {
                out.links.push((named, there.clone()));
            }
            out.rules.push((there, true));
        }
        // code stands beside code, but papers do not, and neither does all there is on a disk
        let near = root.parent().filter(|near| {
            let paper = |p: &Path| p.components().count() < 2 && is_listed(p, PERSONAL) || p.starts_with("Library");
            let disk = near.parent().is_some_and(|up| DISKS.iter().any(|d| up == Path::new(d)));
            !home.starts_with(near) && !near.strip_prefix(home).is_ok_and(paper) && !disk
        });
        out.rules.extend(near.map(|near| (near.to_path_buf(), true)));
        out.near = near.map(Path::to_path_buf);
        out.wide = out.rules.len();
        let mut closed = below(SECRETS);
        closed.extend(below(SETTINGS).into_iter().filter(|p| holds_a_secret(p)));
        closed = closed.into_iter().map(|p| real(&p).unwrap_or(p)).collect();
        closed.extend(own.iter().cloned());
        out.rules.extend(closed.iter().map(|p| (p.clone(), false)));
        // of the keys, what tells who the others are and which key is meant
        let keys = std::fs::read_dir(home.join(".ssh")).into_iter().flatten().flatten();
        let public = keys.map(|e| e.path()).filter(|p| is_public_key(p));
        let known = below(TOOLS)
            .into_iter()
            .filter(|p| p.starts_with(home.join(".ssh")) || p.starts_with(home.join(".gnupg")));
        let public: Vec<PathBuf> = known.chain(public).filter_map(|p| real(&p)).collect();
        out.rules.extend(public.iter().map(|p| (p.clone(), true)));
        out.rules.extend(git_files(root).into_iter().map(|p| (p, true)));

        // A custom TMPDIR under home is already writable in `cage`; keep it readable too so `mktemp` and atomic
        // writes work, without ever widening to home itself, personal folders, or secrets. It comes before the
        // project: Linux mounts these in order, and a project in it must not turn writable for a turn that only looks.
        let mut open: Vec<PathBuf> = temps
            .iter()
            .filter(|dir| dir.starts_with(home) && !is_too_wide_below(home, dir) && !secret_below(home, dir))
            .cloned()
            .collect();
        open.push(root.into());
        open.extend(gits.iter().cloned());
        open.extend(
            access
                .read
                .iter()
                .chain(&access.write)
                .map(|p| real(p).unwrap_or(p.clone())),
        );
        out.rules.extend(open.iter().map(|p| (p.clone(), true)));
        if home.starts_with(root) {
            closed.extend(below(PERSONAL));
        }
        // whoever opened a folder did not mean the keys in it
        out.kept = closed
            .into_iter()
            .filter(|c| open.iter().any(|o| c.starts_with(o)) && !open.contains(c))
            .collect();
        out.rules.extend(out.kept.iter().map(|p| (p.clone(), false)));
        // A narrower exception opens itself, never its siblings under a private parent.
        for path in open {
            if out.kept.iter().any(|p| path.starts_with(p)) {
                out.rules.push((path, true));
            }
        }
        if home.starts_with(root) {
            out.rules.extend(public.into_iter().map(|p| (p, true)));
        }
        out
    }

    pub fn rules(&self) -> &[(PathBuf, bool)] {
        &self.rules
    }

    /// Whether what is at this path may be read. The path is a real one, with no links in it.
    pub fn is_open(&self, path: &Path) -> bool {
        let at = self.rules.iter().rposition(|(rule, _)| path.starts_with(rule));
        let Some(at) = at else { return true };
        let (rule, open) = &self.rules[at];
        let env = Some(rule) == self.near.as_ref() && path.file_name().is_some_and(|n| is_env(&n.to_string_lossy()));
        *open && !env
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    struct Home(PathBuf);

    impl Home {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("ringo-sight-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            for sub in [
                ".ssh",
                ".config/gh",
                ".cargo",
                ".m2",
                "code/a/src",
                "code/b",
                "Documents/p",
            ] {
                std::fs::create_dir_all(dir.join(sub)).unwrap();
            }
            Self(dir.canonicalize().unwrap())
        }
        fn put(&self, name: &str, text: &str) {
            std::fs::write(self.0.join(name), text).unwrap();
        }
        fn sight(&self, root: &str, access: &Access) -> impl Fn(&str) -> bool + use<> {
            let (home, root) = (self.0.clone(), self.0.join(root));
            let sight = Sight::of(&home, &root, &[], &[home.join(".local/share/ringo")], access);
            move |name| sight.is_open(&home.join(name))
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn at_home_only_the_project_its_neighbours_and_tools_are_open() {
        let h = Home::new("open");
        h.put(".npmrc", "registry=https://registry.example.org/\n");
        h.put(".cargo/config.toml", "[registry]\ntoken = \"x\"\n");
        h.put(".ssh/id_ed25519.pub", "ssh-ed25519 AAAA");
        let open = h.sight("code/a", &Access::default());
        for name in [
            "code/a/src/x.rs",
            "code/a/.env",
            "code/b/lib.rs",
            "code/b/.env.example",
            ".cargo/registry/x",
            ".rustup/toolchains",
            ".gitconfig",
            ".npmrc",
            ".ssh/config",
            ".ssh/known_hosts",
            ".ssh/id_ed25519.pub",
        ] {
            assert!(open(name), "{name}");
        }
        for name in [
            "",
            "token.txt",
            ".zshrc",
            ".ssh/id_ed25519",
            ".config/gh/hosts.yml",
            ".config/unheard-of/x",
            ".cargo/credentials.toml",
            ".cargo/config.toml",
            "code/b/.env",
            "code/b/deep/.env.local",
            "Documents/taxes.pdf",
            ".local/share/ringo/shell/x",
            "Library/Keychains/login.keychain-db",
        ] {
            assert!(!open(name), "{name}");
        }
        assert!(Sight::of(&h.0, &h.0.join("code/a"), &[], &[], &Access::default()).is_open(Path::new("/usr/bin/git")));
        assert!(!Sight::of(&h.0, &h.0.join("code/a"), &[], &[], &Access::default()).is_open(Path::new("/Volumes/x/y")));
    }

    #[test]
    fn a_project_among_papers_opens_itself_and_an_opened_folder_not_the_keys_in_it() {
        let h = Home::new("papers");
        let open = h.sight("Documents/p", &Access::default());
        assert!(open("Documents/p/a.rs") && !open("Documents/taxes.pdf"));
        let access = |names: &[&str]| Access {
            read: names.iter().map(|n| h.0.join(n)).collect(),
            ..Default::default()
        };
        let open = h.sight("code/a", &access(&["Documents/specs", ".config"]));
        assert!(open("Documents/specs/a.pdf") && open(".config/x") && !open("Documents/b.pdf"));
        assert!(!open(".config/gh/hosts.yml"));
        h.put(".cargo/config.toml", "token = 'private'");
        assert!(secret_below(&h.0, &h.0.join(".cargo/config.toml")));
        assert!(!h.sight("code/a", &access(&[".cargo"]))(".cargo/config.toml"));
        let open = h.sight("code/a", &access(&[".config", ".config/gh/one"]));
        assert!(open(".config/gh/one") && !open(".config/gh/hosts.yml"));
        let open = h.sight("code/a", &access(&[".ssh/id_rsa"]));
        assert!(open(".ssh/id_rsa") && !open(".ssh/id_ed25519"));
        // home itself as the project
        let open = h.sight("", &Access::default());
        assert!(open("notes.txt") && !open("Documents/taxes.pdf") && !open(".ssh/id_rsa") && !open(".aws/credentials"));
    }

    #[test]
    fn a_link_among_the_tools_opens_what_it_leads_to() {
        let h = Home::new("links");
        std::fs::create_dir_all(h.0.join("dotfiles")).unwrap();
        h.put("dotfiles/gitconfig", "[user]\n");
        std::os::unix::fs::symlink(h.0.join("dotfiles/gitconfig"), h.0.join(".gitconfig")).unwrap();
        let open = h.sight("code/a", &Access::default());
        assert!(open("dotfiles/gitconfig") && !open("dotfiles/other"));
    }

    #[test]
    fn a_path_in_the_owners_own_words_is_found_as_people_write_them() {
        let h = Home::new("words");
        for name in ["Documents/a b.txt", "Documents/spec.pdf", "code/b/x.rs"] {
            h.put(name, "x");
        }
        let at = |name: &str| h.0.join(name);
        let (spaced, spec, code) = (at("Documents/a b.txt"), at("Documents/spec.pdf"), at("code/b/x.rs"));
        let dropped = spaced.to_string_lossy().replace(' ', "\\ ");
        let text = format!(
            "read {dropped} and \"{}\", then ({}). See {}:10-20, and /no/such/file or 1/2",
            spaced.display(),
            spec.display(),
            code.display()
        );
        assert_eq!(named_in(&text), [spaced, spec, code]);
        assert!(named_in("/ ~/ and/or a/b http://example.org/tmp").is_empty());
    }

    #[test]
    fn a_temporary_folder_under_home_is_open_without_widening_to_home_or_secrets() {
        let h = Home::new("tmpdir");
        let scratch = h.0.join("runs/tmp");
        let own_state = scratch.join("ringo-state");
        std::fs::create_dir_all(&own_state).unwrap();
        let temps = vec![scratch.clone(), h.0.clone(), h.0.join("Documents"), h.0.join(".ssh")];
        let sight = Sight::of_with_temps(
            &h.0,
            &h.0.join("code/a"),
            &[],
            std::slice::from_ref(&own_state),
            &Access::default(),
            &temps,
        );
        assert!(sight.is_open(&scratch.join("file.tmp")));
        assert!(!sight.is_open(&own_state.join("secret.json")));
        assert!(!sight.is_open(&h.0.join("private.txt")));
        assert!(!sight.is_open(&h.0.join("Documents/taxes.pdf")));
        assert!(!sight.is_open(&h.0.join(".ssh/id_rsa")));

        // a project in the temporary folder has its own rule after it, or Linux would lay the writable one on top
        let project = scratch.join("project");
        let sight = Sight::of_with_temps(&h.0, &project, &[], &[], &Access::default(), &temps);
        let last = |path: &Path| sight.rules().iter().rposition(|(rule, _)| rule == path);
        assert!(last(&scratch) < last(&project));
    }
}
