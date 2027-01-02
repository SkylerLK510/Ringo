//! Who decides about the commands of a script before it runs. In strict mode Claude has no shell of its own, so every
//! call is put to Ringo (`Session`), which answers here in code: looking and editing go ahead, a command goes by the
//! owner's rules. The server and Ringo read a call with the same functions, so neither can see another script.

use super::cage::Access;
use super::kept::Kept;
use super::keys::Typed;
use super::script::{self, Step};
use super::{sight, tree};
use crate::parse::Permission;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// The script in a call's arguments. A list of lines, or another name for the field, is still plainly a script.
pub fn steps_of(args: &Value) -> String {
    match args
        .as_object()
        .and_then(|o| o.get("steps").or_else(|| o.values().next()))
    {
        Some(Value::Array(lines)) => lines.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n"),
        Some(v) => v.as_str().unwrap_or("").to_string(),
        None => args.as_str().unwrap_or("").to_string(),
    }
}

/// A command of a call.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Asked {
    pub command: String,
    /// It asks to run outside Ringo's sandbox.
    pub free: bool,
}

/// Something a call types into a program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Typing {
    /// The program's number; `None` for one that this same call starts.
    pub n: Option<u32>,
    pub program: String,
    pub typed: Typed,
    /// What the program was let do when it was started; `None` when no sandbox holds it.
    pub held: Option<Access>,
}

impl Typing {
    /// The rule that lets anything be typed into this program.
    pub fn rule(&self) -> Option<String> {
        Some(format!("Type(@{} {})", self.n?, self.program))
    }
}

/// What a call would do besides looking and editing in the folder worked in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Wants {
    /// In the order they would run.
    pub commands: Vec<Asked>,
    /// What goes into programs that run.
    pub typing: Vec<Typing>,
    /// Secret commands requested via `run --secret NAME: COMMAND` (always asked, never "for this session").
    pub secrets: Vec<crate::secrets::SecretAsk>,
    /// Turns at a set time it suggests, as `/schedule` takes them.
    pub schedules: Vec<String>,
    /// Files and folders outside, by their full path.
    pub reads: Vec<String>,
    pub writes: Vec<String>,
    /// Files it changes in the folder worked in, by their full path, where the owner is asked about those too (`edits`).
    pub edits: Vec<String>,
}

fn yes_name(steps: &str) -> String {
    crate::trace::sha256_hex(steps.as_bytes())[..32].to_string()
}

/// Notes in the tool's folder that the owner, or a rule of theirs for this session, allowed this call. The tool
/// believes nothing else: a call that only the mode let through has no note, and is held to what the mode is when it
/// runs.
pub fn allow(state: &Path, steps: &str) -> std::io::Result<()> {
    let dir = state.join("yes");
    super::state::private_dir(&dir)?;
    let name = yes_name(steps);
    // the same call may wait twice
    for n in 0..1000 {
        let file = dir.join(format!("{name}.{n}"));
        match std::fs::File::create_new(file) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            made => return made.map(|_| ()),
        }
    }
    Err(std::io::ErrorKind::AlreadyExists.into())
}

/// Whether this call was allowed, which it is once.
pub fn take_yes(state: &Path, steps: &str) -> bool {
    let name = yes_name(steps);
    let notes = std::fs::read_dir(state.join("yes")).into_iter().flatten().flatten();
    notes
        .filter(|e| e.file_name().to_string_lossy().split('.').next() == Some(&name))
        .any(|e| std::fs::remove_file(e.path()).is_ok())
}

/// Takes back what was allowed and never came, before another turn begins.
pub fn forget_yes(state: &Path) {
    let _ = std::fs::remove_dir_all(state.join("yes"));
}

/// Reads a call as the server will, which works in `root`. `state` is the tool's folder, where it is known: what an
/// `undo` would put back is written there.
pub fn wants(args: &Value, root: &Path, state: Option<&Path>) -> Wants {
    let mut undos = 0;
    let mut wants = Wants::default();
    // the program this call started last, which `type` goes into
    let mut latest: Option<Asked> = None;
    let add = |to: &mut Vec<String>, name: &str| {
        if let Some(path) = tree::outside(root, name).filter(|p| !to.contains(p)) {
            to.push(path);
        }
    };
    for step in script::parse(&steps_of(args)) {
        match step {
            Step::Run(command) => wants.commands.push(Asked { command, free: false }),
            Step::Secret(ask) => wants.secrets.push(ask),
            Step::Schedule(asked) => wants.schedules.push(asked),
            Step::Free { command, start: false } => wants.commands.push(Asked { command, free: true }),
            Step::Start(command) | Step::Term { command, free: false } => {
                latest = Some(Asked { command, free: false });
                wants.commands.extend(latest.clone());
            }
            Step::Free { command, .. } | Step::Term { command, .. } => {
                latest = Some(Asked { command, free: true });
                wants.commands.extend(latest.clone());
            }
            Step::Type { typed, .. } if typed.only_ends() => {}
            Step::Type { id, typed } => {
                let new = latest.as_ref().filter(|_| id.is_none());
                let program = |command: &str| crate::parse::short(command.lines().next().unwrap_or(""), 80);
                if let Some(new) = new {
                    wants.typing.push(Typing {
                        n: None,
                        program: program(&new.command),
                        typed,
                        held: (!new.free).then(Access::default),
                    });
                } else if let Some(kept) = state.and_then(|dir| Kept::typed_into(dir, id)) {
                    wants.typing.push(Typing {
                        n: Some(kept.n),
                        program: program(&kept.spec.command),
                        typed,
                        held: kept.spec.held,
                    });
                } else if let Some(n) = id
                    && latest.is_some()
                {
                    // A numbered target can come into existence in this very call.
                    // Its identity and sandbox are unknown until the steps run.
                    wants.typing.push(Typing {
                        n: None,
                        program: format!("@{n}"),
                        typed,
                        held: None,
                    });
                }
            }
            Step::Show(targets) => targets.iter().for_each(|t| add(&mut wants.reads, &t.name)),
            Step::Find { paths, .. } | Step::Refs { paths, .. } => {
                paths.iter().for_each(|p| add(&mut wants.reads, p));
            }
            Step::Edit { addr, .. } => add(&mut wants.writes, &addr.name),
            Step::Write { path, .. } => add(&mut wants.writes, &path),
            Step::Move { from, to } => [from, to].iter().for_each(|p| add(&mut wants.writes, p)),
            // a helper is a turn of its own: Ringo starts it with no more access than this one has, and is asked about
            // each thing it does
            Step::Agent(_) => {}
            Step::Undo => undos += 1,
            Step::Wait { .. } | Step::Stop(_) | Step::Diff | Step::More | Step::Bad(_) => {}
        }
    }
    for path in state.map_or(Vec::new(), |dir| super::state::undone(dir, undos)) {
        add(&mut wants.writes, &path);
    }
    wants
}

/// The files a call changes in the folder worked in, `root`. One that is named by a symbol stands as that name.
pub fn edits(args: &Value, root: &Path, state: Option<&Path>) -> Vec<String> {
    let mut undos = 0;
    let mut names = Vec::new();
    for step in script::parse(&steps_of(args)) {
        match step {
            Step::Edit { addr, .. } => names.push(addr.name),
            Step::Write { path, .. } => names.push(path),
            Step::Move { from, to } => names.extend([from, to]),
            Step::Undo => undos += 1,
            _ => {}
        }
    }
    names.extend(state.map_or(Vec::new(), |dir| super::state::undone(dir, undos)));
    let inside = names.iter().filter(|name| tree::outside(root, name).is_none());
    let mut out: Vec<String> = inside.map(|name| tree::spelled(&root.join(name.trim()))).collect();
    out.sort();
    out.dedup();
    out
}

impl Wants {
    /// Nothing the owner has a say in.
    pub fn is_empty(&self) -> bool {
        self.commands.is_empty()
            && self.secrets.is_empty()
            && self.schedules.is_empty()
            && self.typing.is_empty()
            && self.reads.is_empty()
            && self.writes.is_empty()
            && self.edits.is_empty()
    }

    /// The call as the owner decides about it, a line for each thing.
    pub fn said(&self) -> String {
        let commands = self.commands.iter().map(|c| match c.free {
            true => format!("run outside the sandbox: {}", c.command),
            false => format!("run {}", c.command),
        });
        let secrets = self.secrets.iter().map(|s| {
            let why = s.why.as_deref().map(|w| format!("\nwhy: {w}")).unwrap_or_default();
            format!("secret {}: {}{why}", s.name, s.command)
        });
        let schedules = self.schedules.iter().map(|s| format!("schedule {s}"));
        let typing = self.typing.iter().map(|t| {
            let what = match &t.typed {
                Typed::Text(text) => format!("type into {}: {text}", t.program),
                Typed::Keys(keys) => format!("press in {}: {}", t.program, keys.join(" ")),
            };
            t.n.map_or(what.clone(), |n| format!("{what} (@{n})"))
        });
        let reads = self.reads.iter().map(|p| format!("read {p}"));
        let writes = self.writes.iter().map(|p| format!("change {p}"));
        commands
            .chain(secrets)
            .chain(schedules)
            .chain(typing)
            .chain(reads)
            .chain(writes)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The rules "allow for this session" adds. None at all when a part of the call has none: a yes to it would then
    /// allow less than was shown. Secret commands and schedules never allow "for this session".
    pub fn rules(&self) -> Vec<String> {
        if !(self.secrets.is_empty() && self.schedules.is_empty()) {
            return Vec::new();
        }
        let commands: Vec<String> = self.commands.iter().map(|c| c.command.clone()).collect();
        let mut out = rules(&commands);
        if out.is_empty() && !commands.is_empty() {
            return out;
        }
        for typing in &self.typing {
            match typing.rule() {
                Some(rule) if !out.contains(&rule) => out.push(rule),
                Some(_) => {}
                None => return Vec::new(),
            }
        }
        for (tool, paths) in [("Read", &self.reads), ("Edit", &self.writes), ("Edit", &self.edits)] {
            if paths.iter().any(|p| sight::is_too_wide(Path::new(p))) {
                return Vec::new();
            }
            for rule in paths.iter().map(|p| folder_rule(tool, p)) {
                if !out.contains(&rule) {
                    out.push(rule);
                }
            }
        }
        out
    }

    /// Command rules for steps that explicitly asked to run outside Ringo's sandbox (`free: true`).
    /// Empty when `self.rules()` is empty so a call that cannot be allowed for the session grants no partial rules.
    pub fn free_command_rules(&self) -> Vec<String> {
        if self.rules().is_empty() {
            return Vec::new();
        }
        let commands: Vec<String> = self
            .commands
            .iter()
            .filter(|c| c.free)
            .map(|c| c.command.clone())
            .collect();
        rules(&commands)
    }
}

/// A rule for the project a file is in, else for its folder; for that one path alone where the folder is the owner's
/// home, all their papers, or keys: that would be a yes to more than was shown.
fn folder_rule(tool: &str, path: &str) -> String {
    let named = Path::new(path);
    let near = if named.is_dir() { Some(named) } else { named.parent() };
    let there = named.ancestors().find(|p| p.is_dir());
    let project = there.and_then(|d| crate::snapshot::git(d, &["rev-parse", "--show-toplevel"]).ok());
    let folder = project.map(PathBuf::from).or(near.map(Path::to_path_buf));
    let folder = folder.filter(|f| !sight::is_too_wide(f) && !sight::is_secret(named));
    match folder {
        Some(folder) => format!("{tool}({}/**)", tree::spelled(&folder)),
        None => format!("{tool}({path})"),
    }
}

/// Whether one of these rules lets a file outside be read or changed. Leave to change it is leave to read it.
pub fn reaches(rules: &[String], tool: &str, path: &str) -> bool {
    let tools: &[&str] = if tool == "Read" { &["Read", "Edit"] } else { &["Edit"] };
    let exact = sight::is_secret(Path::new(path));
    let covers = |tool: &&str| {
        if exact {
            return rules.contains(&format!("{tool}({path})"));
        }
        let p = file(tool, path);
        rules.iter().any(|rule| crate::rule_covers(rule, &p))
    };
    tools.iter().any(covers)
}

/// A file as an agent's own tool would ask for it.
pub fn file(tool: &str, path: &str) -> Permission {
    Permission {
        tool: tool.into(),
        input: json!({ "file_path": path }),
        ..Default::default()
    }
}

/// The folders these rules let a session change, which its commands may write in too.
pub fn folders(rules: &[String]) -> Vec<PathBuf> {
    let body = |r: &String| Some(PathBuf::from(r.strip_prefix("Edit(")?.strip_suffix("/**)")?));
    rules.iter().filter_map(body).filter(|p| p.is_absolute()).collect()
}

/// The files and folders these rules let a session read.
pub fn opened(rules: &[String]) -> Vec<PathBuf> {
    let body = |r: &String| {
        let rest = r.strip_prefix("Read(").or(r.strip_prefix("Edit("))?.strip_suffix(')')?;
        let path = PathBuf::from(rest.strip_suffix("/**").unwrap_or(rest));
        // An exact directory rule is not a recursive grant to commands.
        (rest.ends_with("/**") || !path.is_dir()).then_some(path)
    };
    rules.iter().filter_map(body).filter(|p| p.is_absolute()).collect()
}

/// A command as the shell tool of an agent would ask for it, which is what the owner's rules are written about.
pub fn as_bash(command: &str) -> Permission {
    Permission {
        tool: "Bash".into(),
        input: json!({ "command": command }),
        ..Default::default()
    }
}

/// Whether the rules of this session let every command go ahead without the owner. Nothing does so by itself, not
/// even `git status`: git can start a helper program its settings name, and the shell takes quotes away after any look
/// at the words. Always-ask rules come first and are the caller's to check.
pub fn goes_ahead(command: &str, rules: &[String]) -> bool {
    super::allowed(rules, command)
}

/// The rules "allow for this session" adds, one a command. A command that is run again and again with other arguments
/// is allowed with those too; anything else only exactly as it was shown. None at all when a command has a `*` in it:
/// in a rule that is a wildcard, so the rule would allow more than was shown.
pub fn rules(commands: &[String]) -> Vec<String> {
    const REPEATED: [&str; 25] = [
        "cargo build",
        "cargo check",
        "cargo clippy",
        "cargo fmt",
        "cargo test",
        "git diff",
        "git log",
        "git show",
        "git status",
        "go build",
        "go test",
        "go vet",
        "make test",
        "mypy",
        "npm run build",
        "npm run lint",
        "npm run test",
        "npm test",
        "pnpm test",
        "pytest",
        "python3 -m pytest",
        "python3 -m unittest",
        "ruff check",
        "ruff format",
        "yarn test",
    ];
    if commands.iter().any(|c| c.contains('*')) {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    for command in commands.iter().map(|c| c.trim()) {
        let known = REPEATED
            .iter()
            .find(|k| {
                command
                    .strip_prefix(**k)
                    .is_some_and(|r| r.is_empty() || r.starts_with(' '))
            })
            .filter(|_| super::plain(command));
        let rule = known.map_or_else(|| format!("Bash({command})"), |k| format!("Bash({k}:*)"));
        if !out.contains(&rule) {
            out.push(rule);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commands(args: &Value) -> Vec<String> {
        let wants = wants(args, Path::new("/work"), None);
        wants.commands.into_iter().map(|c| c.command).collect()
    }

    #[test]
    fn the_commands_of_a_call_are_those_the_server_would_run() {
        let call = json!({"steps": "show a.rs\nedit a.rs 1 ==> 2\nrun cargo test\nwrite b.sh <<END\nrun rm -rf /\nEND\nrun ls | wc"});
        assert_eq!(commands(&call), ["cargo test", "ls | wc"]);
        assert_eq!(commands(&json!({"steps": ["show a.rs", "run make"]})), ["make"]);
        assert_eq!(commands(&json!({"script": "run make"})), ["make"]);
        assert_eq!(commands(&json!("run make")), ["make"]);
        assert_eq!(commands(&json!("start npm run dev\nwait @1\nstop @1")), ["npm run dev"]);
        assert!(commands(&json!({"steps": "show a.rs\nrefs run"})).is_empty());
        let free = wants(&json!("run! docker ps\nstart! x"), Path::new("/work"), None);
        let numbered = wants(&json!("term bash\ntype @4 sudo ls"), Path::new("/work"), None);
        assert!(numbered.said().contains("type into @4: sudo ls"), "{}", numbered.said());
        assert!(numbered.rules().is_empty() && numbered.typing[0].held.is_none());
        assert!(free.commands.iter().all(|c| c.free) && free.commands.len() == 2);
        assert_eq!(
            free.said(),
            "run outside the sandbox: docker ps\nrun outside the sandbox: x"
        );
    }

    #[cfg(unix)]
    #[test]
    fn what_a_call_reaches_outside_its_folder_is_named_by_its_full_path() {
        let home = std::env::var("HOME").unwrap();
        let of = |script: &str| {
            let w = wants(&json!(script), Path::new("/work/a"), None);
            (w.reads, w.writes)
        };
        let none: Vec<String> = Vec::new();
        assert_eq!(
            of("show src/a.rs /work/a/b.rs load\nedit c.rs#x 1 ==> 2\nfind x in src"),
            (none.clone(), none.clone())
        );
        assert_eq!(
            of("show /work/b/c.rs:3-9 ../d.rs#load ~/e.pdf\nfind x in /work/a/../ab\nrefs y in /opt/z"),
            (
                vec![
                    "/work/b/c.rs".into(),
                    "/work/d.rs".into(),
                    format!("{home}/e.pdf"),
                    "/work/ab".into(),
                    "/opt/z".into()
                ],
                none.clone()
            )
        );
        let (reads, writes) =
            of("edit /o/a 1 ==> 2\nwrite /o/b <<END\nx\nEND\nmove a.rs /o/c\ndelete /o/d\nafter /o/a#f <<END\nx\nEND");
        assert_eq!(
            (reads, writes),
            (none, ["/o/a", "/o/b", "/o/c", "/o/d"].map(String::from).to_vec())
        );
        // the words of a command and of a text are not paths of the call
        assert!(wants(&json!("write a <<END\nshow /etc/passwd\nEND"), Path::new("/work"), None).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_yes_for_the_session_is_for_the_project_or_folder_and_never_for_the_whole_home() {
        let dir = std::env::temp_dir().join(format!("ringo-gate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("project/src")).unwrap();
        let dir = dir.canonicalize().unwrap();
        crate::snapshot::git(&dir.join("project"), &["init", "-q", "."]).unwrap();
        let file = |name: &str| dir.join(name).to_string_lossy().into_owned();
        let call = json!(format!(
            "edit {} 1 ==> 2\nshow {}",
            file("project/src/new/a.rs"),
            file("notes.txt")
        ));
        let rules = wants(&call, Path::new("/work"), None).rules();
        assert_eq!(
            rules,
            [
                format!("Read({}/**)", &file("")[..file("").len() - 1]),
                format!("Edit({}/**)", file("project"))
            ]
        );
        assert_eq!(folders(&rules), [dir.join("project")]);
        assert!(reaches(&rules, "Edit", &file("project/b.rs")) && reaches(&rules, "Read", &file("x")));
        assert!(!reaches(&rules, "Edit", &file("notes.txt")));
        assert!(!reaches(&rules, "Edit", &file("project/../notes.txt")));
        let home = std::env::var("HOME").unwrap();
        let secret = format!("{home}/.config/gh/hosts.yml");
        let broad = [format!("Edit({home}/.config/**)")];
        assert!(!reaches(&broad, "Read", &secret) && !reaches(&broad, "Edit", &secret));
        assert!(reaches(&[format!("Read({secret})")], "Read", &secret));
        assert!(wants(&json!("show ~"), Path::new("/work"), None).rules().is_empty());
        assert!(opened(&[format!("Read({home})")]).is_empty());
        let only = wants(&json!("edit ~/.zshrc 1 ==> 2"), Path::new("/work"), None).rules();
        assert_eq!(only, [format!("Edit({home}/.zshrc)")]);
        assert!(folders(&only).is_empty() && reaches(&only, "Edit", &format!("{home}/.zshrc")));
        // a part with no rule leaves the call with none
        assert!(
            wants(&json!("run ls *\nshow /opt/x"), Path::new("/work"), None)
                .rules()
                .is_empty()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn no_command_goes_ahead_by_itself() {
        for command in ["git status", "git log --o\"\"utput=x", "ls", "true"] {
            assert!(!goes_ahead(command, &[]), "{command}");
        }
    }

    #[test]
    fn a_session_rule_is_wide_for_a_plain_test_run_and_exact_for_the_rest() {
        let rules = |c: &[&str]| super::rules(&c.iter().map(|c| c.to_string()).collect::<Vec<_>>());
        assert_eq!(
            rules(&["cargo test --locked a", "cargo test b", "git status"]),
            ["Bash(cargo test:*)", "Bash(git status:*)"]
        );
        // `Bash(ls *)` would be every `ls`, and `Bash(x:*)` every `x`
        for wild in ["ls *", "x:*", "*", "cargo test *"] {
            assert!(rules(&[wild]).is_empty() && rules(&["make", wild]).is_empty(), "{wild}");
        }
        assert_eq!(rules(&["cargo test; rm x"]), ["Bash(cargo test; rm x)"]);
        assert_eq!(rules(&["rm -r out", "pytestx"]), ["Bash(rm -r out)", "Bash(pytestx)"]);
        let given = rules(&["cargo test --locked a"]);
        assert!(goes_ahead("cargo test --release", &given));
        assert!(!goes_ahead("cargo test --release && rm x", &given));
        assert!(!goes_ahead("rm x", &given));

        let mixed = wants(&json!("run cargo test\nrun! docker ps"), Path::new("/work"), None);
        assert_eq!(mixed.rules(), ["Bash(cargo test:*)", "Bash(docker ps)"]);
        assert_eq!(mixed.free_command_rules(), ["Bash(docker ps)"]);

        let sandboxed_only = wants(&json!("run cargo test"), Path::new("/work"), None);
        assert_eq!(sandboxed_only.rules(), ["Bash(cargo test:*)"]);
        assert!(sandboxed_only.free_command_rules().is_empty());

        let wild = wants(&json!("run ls *\nrun! docker ps"), Path::new("/work"), None);
        assert!(wild.rules().is_empty() && wild.free_command_rules().is_empty());
    }
}
