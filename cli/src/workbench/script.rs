//! The call language: plain lines, one step each, with heredocs for text. Nothing is quoted or escaped, so a model
//! writes code as code. The parser also takes the formats models were trained on (`apply_patch` envelopes, unified
//! diffs, SEARCH/REPLACE blocks) and the shell habits they fall back to (`cat`, `rg`, `sed -n 10,20p`).

use super::keys::{self, Typed};

/// Where a step points: `path`, `path:10-20`, `path#name`, a bare symbol name, or saved output `@3`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Addr {
    /// A path or, when nothing by that name exists, a symbol. Empty for saved output.
    pub name: String,
    pub symbol: Option<String>,
    pub lines: Option<(usize, usize)>,
    pub log: Option<u32>,
}

/// One change in a patch: the lines it expects and the lines it leaves.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hunk {
    pub old: Vec<String>,
    pub new: Vec<String>,
    /// The text after `@@` in an `apply_patch` hunk: a line the change comes after.
    pub anchor: Option<String>,
    /// The old line number of a unified diff's hunk.
    pub near: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// The whole addressed region becomes this text.
    Replace(String),
    /// `old ==> new` inside the region.
    Swap {
        old: String,
        new: String,
        all: bool,
    },
    /// Hunks of whole lines, in order.
    Patch(Vec<Hunk>),
    After(String),
    Before(String),
    Delete,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    Show(Vec<Addr>),
    Find {
        /// What to look for with ` in PATHS` split off, and the paths.
        query: String,
        paths: Vec<String>,
        /// The words exactly as written, for when what follows ` in ` turns out not to be a path.
        whole: String,
        regex: bool,
        ignore_case: bool,
        word: bool,
        /// `| show`: print the function around each hit.
        show: bool,
    },
    Refs {
        name: String,
        paths: Vec<String>,
    },
    Edit {
        addr: Addr,
        change: Change,
    },
    Write {
        path: String,
        text: String,
    },
    Move {
        from: String,
        to: String,
    },
    Run(String),
    /// `run --secret NAME [--why TEXT]: COMMAND`: Ringo runs the command itself and never hands the value to the agent.
    Secret(crate::secrets::SecretAsk),
    /// `schedule WHEN TEXT`, as `/schedule` takes it: a turn at a set time, which the owner has to agree to.
    Schedule(String),
    /// A command that goes on while the work does.
    Start(String),
    /// `run!` and `start!`: the same outside Ringo's sandbox, which the owner has to allow.
    Free {
        command: String,
        start: bool,
    },
    /// A command in a terminal of its own, for what asks questions or draws a screen.
    Term {
        command: String,
        free: bool,
    },
    /// Into a program that runs: the one with this number, or the one there is.
    Type {
        id: Option<u32>,
        typed: Typed,
    },
    /// Waits for commands in the background, all of them or the one that was started last.
    Wait {
        ids: Vec<u32>,
        secs: Option<u64>,
        /// Until the output has this in it, not until the command ends.
        text: Option<String>,
    },
    Stop(Vec<u32>),
    /// A task for a helper: an agent's turn of its own, which reports back.
    Agent(Brief),
    Diff,
    Undo,
    /// Every step there is, for an agent that was told only the core ones.
    More,
    /// A line that is not a step, and what to write instead.
    Bad(String),
}

/// What a helper is asked to do.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Brief {
    pub task: String,
    /// It may change files (`agent!`).
    pub edit: bool,
    /// The agent that takes it, when not the one that asks.
    pub name: Option<String>,
    /// The helper that goes on with it, knowing what it did before.
    pub after: Option<u32>,
    /// In the background.
    pub start: bool,
}

impl Brief {
    /// The step without `start`, on one line.
    pub fn label(&self) -> String {
        let who = match (&self.name, self.after) {
            (_, Some(n)) => format!("@{n} "),
            (Some(name), _) => format!("@{name} "),
            _ => String::new(),
        };
        let mark = if self.edit { "!" } else { "" };
        let line = self.task.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
        format!("agent{mark} {who}{line}")
    }
}

impl Step {
    pub fn is_write(&self) -> bool {
        matches!(
            self,
            Self::Edit { .. } | Self::Write { .. } | Self::Move { .. } | Self::Undo
        )
    }

    /// Whether files may be others after it, by what a command did.
    pub fn runs(&self) -> bool {
        matches!(
            self,
            Self::Run(_)
                | Self::Secret(_)
                | Self::Start(_)
                | Self::Free { .. }
                | Self::Term { .. }
                | Self::Type { .. }
                | Self::Wait { .. }
                | Self::Stop(_)
                | Self::Agent(_)
        )
    }

    /// The step on one line, as a person reads it in a log: never the text it writes.
    pub fn label(&self) -> String {
        let addr = |a: &Addr| a.to_string();
        match self {
            Self::Show(targets) => format!("show {}", targets.iter().map(addr).collect::<Vec<_>>().join(" ")),
            Self::Find { whole, .. } => format!("find {whole}"),
            Self::Refs { name, .. } => format!("refs {name}"),
            Self::Edit { addr: a, change } => match change {
                Change::Delete => format!("delete {a}"),
                Change::After(_) => format!("after {a}"),
                Change::Before(_) => format!("before {a}"),
                _ => format!("edit {a}"),
            },
            Self::Write { path, .. } => format!("write {path}"),
            Self::Move { from, to } => format!("move {from} {to}"),
            Self::Run(command) => format!("run {command}"),
            Self::Secret(ask) => format!("run --secret {}: {}", ask.name, ask.command),
            Self::Schedule(asked) => format!("schedule {asked}"),
            Self::Start(command) => format!("start {command}"),
            Self::Free { command, start: true } => format!("start! {command}"),
            Self::Free { command, start: false } => format!("run! {command}"),
            Self::Term { command, free } => format!("term{} {command}", if *free { "!" } else { "" }),
            Self::Type { id, typed } => {
                let into = numbers(id.as_slice());
                match typed {
                    Typed::Text(text) => format!("type{into} {text}"),
                    Typed::Keys(keys) => format!("press{into} {}", keys.join(" ")),
                }
            }
            Self::Wait { ids, .. } => format!("wait{}", numbers(ids)),
            Self::Stop(ids) => format!("stop{}", numbers(ids)),
            Self::Agent(brief) => brief.label(),
            Self::Diff => "diff".into(),
            Self::More => "more".into(),
            Self::Undo => "undo".into(),
            Self::Bad(_) => "?".into(),
        }
    }
}

fn numbers(ids: &[u32]) -> String {
    ids.iter().map(|n| format!(" @{n}")).collect()
}

impl std::fmt::Display for Addr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(n) = self.log {
            write!(f, "@{n}")?;
        }
        f.write_str(&self.name)?;
        if let Some(symbol) = &self.symbol {
            write!(f, "#{symbol}")?;
        }
        match self.lines {
            Some((a, b)) if a == b => write!(f, ":{a}"),
            Some((a, b)) => write!(f, ":{a}-{b}"),
            None => Ok(()),
        }
    }
}

impl Addr {
    pub fn parse(raw: &str) -> Self {
        let raw = raw.trim().trim_matches(['`', '"', '\'']);
        let raw = raw.strip_prefix("./").filter(|r| !r.is_empty()).unwrap_or(raw);
        let (head, lines) = split_lines(raw);
        if let Some(n) = head.strip_prefix('@').and_then(|n| n.parse().ok()) {
            return Self {
                log: Some(n),
                lines,
                ..Self::default()
            };
        }
        if let Some((path, name)) = head.split_once('#').filter(|(p, n)| !p.is_empty() && !n.is_empty()) {
            // GitHub's own form of a line range
            if let Some(lines) = name.strip_prefix('L').and_then(|r| range(&r.replace('L', ""))) {
                return Self {
                    name: path.into(),
                    lines: Some(lines),
                    ..Self::default()
                };
            }
            return Self {
                name: path.into(),
                symbol: Some(name.into()),
                lines,
                log: None,
            };
        }
        // pytest's `tests/test_a.py::test_b`
        if let Some((path, name)) = head.split_once("::")
            && path.contains(['/', '.'])
        {
            return Self {
                name: path.into(),
                symbol: Some(name.replace("::", ".")),
                lines,
                log: None,
            };
        }
        Self {
            name: head.into(),
            lines,
            ..Self::default()
        }
    }
}

/// Splits `:10`, `:10-20`, `:10,20` or a compiler's `:10:5` off the end.
fn split_lines(raw: &str) -> (&str, Option<(usize, usize)>) {
    // `ev:123456789012` is the name of kept evidence, not line 123456789012 of `ev`
    let Some((head, tail)) = raw
        .rsplit_once(':')
        .filter(|(h, _)| !matches!(*h, "" | "ev") && !h.ends_with(':'))
    else {
        return (raw, None);
    };
    let Some(lines) = range(tail) else {
        return (raw, None);
    };
    if let Some((path, line)) = head.rsplit_once(':')
        && let Some(at) = range(line)
        && !matches!(path, "" | "ev")
    {
        return (path, Some(at));
    }
    (head, Some(lines))
}

/// `a.rs#load,save` and `a.rs:1-9,40-60` name several places of one file; anything else is one address.
fn targets(word: &str) -> Vec<Addr> {
    let all = |head: &str, mark: char, list: &str| -> Vec<Addr> {
        list.split(',')
            .filter(|p| !p.is_empty())
            .map(|p| Addr::parse(&format!("{head}{mark}{p}")))
            .collect()
    };
    if let Some((path, names)) = word.split_once('#')
        && names.contains(',')
    {
        return all(path, '#', names);
    }
    // `10,20` alone is a range as `sed` writes it
    if let Some((path, lines)) = word.rsplit_once(':')
        && let parts = lines.split(',').collect::<Vec<_>>()
        && (parts.len() > 2 || parts.len() == 2 && lines.contains('-'))
        && parts.iter().all(|p| range(p).is_some())
    {
        return all(path, ':', lines);
    }
    vec![Addr::parse(word)]
}

fn range(text: &str) -> Option<(usize, usize)> {
    let (a, b) = match text.split_once(['-', ',']).or_else(|| text.split_once("..")) {
        Some((a, b)) => (a, b.trim_start_matches(['.', '='])),
        None => (text, text),
    };
    let a: usize = a.trim().parse().ok()?;
    let b: usize = if b.trim().is_empty() {
        usize::MAX
    } else {
        b.trim().parse().ok()?
    };
    // from line 0 is from the first one; to line 0 is no range
    let a = if b > 0 { a.max(1) } else { a };
    (a > 0 && b > 0).then_some((a.min(b), a.max(b)))
}

const VERBS: &[(&str, &[&str])] = &[
    (
        "show",
        &["read", "cat", "open", "view", "ls", "tree", "sed", "head", "outline"],
    ),
    ("find", &["grep", "rg", "search", "ag"]),
    ("refs", &["callers", "usages", "references", "uses"]),
    ("edit", &["replace", "str_replace", "patch", "apply_patch", "update"]),
    ("after", &["insert_after", "append"]),
    ("before", &["insert_before"]),
    ("write", &["create", "write_file"]),
    ("delete", &["rm", "remove"]),
    ("move", &["mv", "rename"]),
    ("run", &["bash", "sh", "exec", "shell", "$"]),
    ("start", &["background", "bg"]),
    ("term", &["terminal", "pty", "tty"]),
    ("type", &["input", "stdin", "send"]),
    ("press", &["key", "keys", "send_keys", "send-keys"]),
    ("wait", &["await"]),
    ("stop", &[]),
    ("agent", &["subagent", "helper", "delegate"]),
    ("diff", &[]),
    ("more", &["help"]),
    ("undo", &["revert"]),
    ("schedule", &[]),
];

fn verb(word: &str) -> Option<&'static str> {
    VERBS
        .iter()
        .find(|(name, also)| *name == word || also.contains(&word))
        .map(|(name, _)| *name)
}

/// Splits a script into steps. A line that is not one becomes `Step::Bad`; the others still stand.
pub fn parse(script: &str) -> Vec<Step> {
    let script = script.replace("\r\n", "\n");
    let mut lines: Vec<&str> = script.lines().collect();
    // a script sent inside a code fence
    while lines.first().is_some_and(|l| l.trim().is_empty()) {
        lines.remove(0);
    }
    if lines.first().is_some_and(|l| l.starts_with("```")) {
        lines.remove(0);
        if let Some(close) = lines.iter().rposition(|l| l.trim() == "```") {
            lines.truncate(close);
        }
    }
    let mut p = Parser { lines, at: 0 };
    let mut steps = Vec::new();
    while let Some(line) = p.next() {
        let raw = line;
        let line = line.trim();
        if line.is_empty() || (line.starts_with('#') && !line.starts_with("#!")) || line.starts_with("//") {
            continue;
        }
        if line == "*** Begin Patch" {
            p.at -= 1;
            let body = p.until(|l| l.trim() == "*** End Patch").join("\n");
            steps.extend(envelope(&body));
            continue;
        }
        if line.starts_with("diff --git ")
            || (line.starts_with("--- ") && p.peek().is_some_and(|l| l.starts_with("+++ ")))
        {
            p.at -= 1;
            let from = p.at;
            while p.peek().is_some_and(is_diff_line) {
                p.at += 1;
            }
            let body = p.lines[from..p.at].join("\n");
            steps.extend(unified(&body));
            continue;
        }
        let line = line.strip_prefix("$ ").map_or(line.to_string(), |c| format!("run {c}"));
        let (word, rest) = line.split_once(char::is_whitespace).unwrap_or((&line, ""));
        let rest = rest.trim();
        let typed = word.trim_end_matches(':').to_ascii_lowercase();
        let free = matches!(typed.as_str(), "run!" | "start!" | "term!");
        // `start agent TASK`, and not a program of that name with no more to it
        let helped = |word: &str| verb(word.trim_end_matches('!')) == Some("agent");
        let (start, brief) = match rest.split_once(char::is_whitespace) {
            Some((word, rest)) if typed == "start" && matches!(word, "agent" | "agent!") => (true, Some((word, rest))),
            _ => (false, helped(&typed).then_some((typed.as_str(), rest))),
        };
        if let Some((word, rest)) = brief {
            steps.push(p.brief(rest.trim(), word.ends_with('!'), start));
            continue;
        }
        let typed = if free {
            typed.trim_end_matches('!').to_string()
        } else {
            typed
        };
        // `kill 123` is the shell's
        let ours = typed == "kill" && rest.starts_with('@');
        let action = if ours { Some("stop") } else { verb(&typed) };
        if !matches!(action, Some("run" | "start" | "term" | "type"))
            && shell_heredoc(rest).is_some()
            && !(matches!(action, Some("edit" | "write" | "before" | "after")) && heredoc(rest).is_some())
        {
            steps.push(Step::Bad(
                "unsupported heredoc; use write PATH <<END or run COMMAND".into(),
            ));
            break;
        }
        steps.push(match action {
            Some("show") if typed == "sed" => sed(rest),
            Some("show") => {
                let targets: Vec<Addr> = words(rest)
                    .iter()
                    .filter(|w| !w.starts_with('-'))
                    .flat_map(|w| targets(w))
                    .collect();
                if targets.is_empty() {
                    Step::Show(vec![Addr::parse(".")])
                } else {
                    Step::Show(targets)
                }
            }
            Some("find") => find(rest, matches!(typed.as_str(), "grep" | "rg" | "ag")),
            Some("refs") if !rest.is_empty() => {
                let (name, paths) = rest.split_once(" in ").unwrap_or((rest, ""));
                Step::Refs {
                    name: name.trim().trim_matches(['`', '"', '\'']).to_string(),
                    paths: words(paths),
                }
            }
            Some("term") => match p.command(rest) {
                Step::Run(command) => Step::Term { command, free },
                other => other,
            },
            // what is typed is typed as it is written, indented too
            Some("type") => p.typing(raw.trim_start()[word.len()..].trim_end()),
            Some("press") => match into(rest) {
                (id, rest) if !rest.trim().is_empty() => match keys::parse(rest) {
                    Ok(all) => Step::Type {
                        id,
                        typed: Typed::Keys(all),
                    },
                    Err(word) => Step::Bad(format!(
                        "`{}` is no key; there are enter tab esc space backspace delete up down left right home end \
                         pageup pagedown f1-f12 ctrl-X alt-X and single characters, each also as down*3; for text use type",
                        crate::parse::short(&word, 40)
                    )),
                },
                _ => Step::Bad("write it as: press [@N] KEY..., such as press down enter".into()),
            },
            Some(kind @ ("run" | "start")) if free => match p.command(rest) {
                Step::Run(command) => Step::Free {
                    command,
                    start: kind == "start",
                },
                other => other,
            },
            Some("run") if matches!(typed.as_str(), "bash" | "sh") => p.command(&line),
            Some("run") if rest.starts_with("--secret") && rest[8..].starts_with(char::is_whitespace) => {
                parse_secret_step(&mut p, rest["--secret".len()..].trim())
            }
            Some("run") => p.command(rest),
            Some("start") => match p.command(rest) {
                Step::Run(command) => Step::Start(command),
                other => other,
            },
            Some("schedule") if !rest.is_empty() => Step::Schedule(rest.into()),
            Some("wait") => wait(rest),
            Some("stop") => match ids(rest) {
                Some(ids) => Step::Stop(ids),
                None => Step::Bad("write it as: stop @N".into()),
            },
            Some("diff") => Step::Diff,
            Some("more") => Step::More,
            Some("undo") => Step::Undo,
            Some("move") => match words(rest).as_slice() {
                [from, to] => Step::Move {
                    from: from.clone(),
                    to: to.clone(),
                },
                _ => Step::Bad("write it as: move OLD_PATH NEW_PATH".into()),
            },
            Some("delete") if !rest.is_empty() => {
                for target in words(rest).iter().filter(|w| !w.starts_with('-')) {
                    steps.push(Step::Edit {
                        addr: Addr::parse(target),
                        change: Change::Delete,
                    });
                }
                continue;
            }
            Some(kind @ ("edit" | "after" | "before" | "write")) => {
                steps.extend(p.change(kind, rest));
                continue;
            }
            Some(name) => Step::Bad(format!("`{name}` needs a target")),
            None => Step::Bad(format!(
                "`{}` is not a step. Steps: show, find, refs, edit, after, before, write, delete, move, run, start, term, type, press, wait, stop, agent, diff, undo; for a shell command write `run {}`",
                crate::parse::short(word, 40),
                crate::parse::short(&line, 60),
            )),
        });
    }
    steps
}

/// Parse `NAME [--why TEXT]: COMMAND` after `run --secret`, collecting any heredoc body through `p.command` so body
/// lines can never be interpreted as extra `do` steps.
fn parse_secret_step(p: &mut Parser<'_>, rest: &str) -> Step {
    let usage = "write it as: run --secret NAME [--why TEXT]: COMMAND";
    let (mut quote, mut colon) = (None::<char>, None);
    let mut chars = rest.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match (quote, c) {
            (Some(q), _) if q == c => quote = None,
            (Some(_), '\\') => {
                chars.next();
            }
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, ':') => {
                colon = Some(i);
                break;
            }
            _ => {}
        }
    }
    let Some(at) = colon else {
        return Step::Bad(usage.into());
    };
    let head = rest[..at].trim();
    let command_head = rest[at + 1..].trim();
    if command_head.is_empty() {
        return Step::Bad(usage.into());
    }
    let head_words = words(head);
    let Some(name) = head_words.first() else {
        return Step::Bad(usage.into());
    };
    if !crate::secrets::valid_secret_name(name) {
        return Step::Bad(format!(
            "secret name `{}` must match [A-Za-z_][A-Za-z0-9_]*",
            crate::parse::short(name, 40)
        ));
    }
    let why = match head_words.get(1).map(String::as_str) {
        None => None,
        Some("--why") if head_words.len() >= 3 => Some(head_words[2..].join(" ")),
        _ => return Step::Bad(usage.into()),
    };
    let command = match p.command(command_head) {
        Step::Run(cmd) => cmd,
        other => return other,
    };
    Step::Secret(crate::secrets::SecretAsk {
        name: name.clone(),
        command,
        why,
    })
}

/// `@3 @4`, all of it.
fn ids(text: &str) -> Option<Vec<u32>> {
    let words = text.split([' ', ',']).filter(|w| !w.is_empty());
    words.map(|w| w.strip_prefix('@').unwrap_or(w).parse().ok()).collect()
}

/// The `@3` that a line may begin with, and the rest after one space.
fn into(text: &str) -> (Option<u32>, &str) {
    let named = text.trim_start().strip_prefix('@');
    let (word, rest) = named.map_or(("", ""), |n| n.split_once(' ').unwrap_or((n, "")));
    match word.trim_end_matches(':').parse() {
        Ok(n) => (Some(n), rest),
        Err(_) => (None, text.strip_prefix(' ').unwrap_or(text)),
    }
}

/// `90`, `90s`, `5m`, as seconds.
fn seconds(word: &str) -> Option<u64> {
    let digits = word.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let n: u64 = digits.parse().ok()?;
    match &word[digits.len()..] {
        "" | "s" | "sec" | "secs" | "second" | "seconds" => Some(n),
        "m" | "min" | "mins" | "minute" | "minutes" => n.checked_mul(60),
        _ => None,
    }
}

/// `wait [@N...] [SECONDS] [for TEXT]`
fn wait(rest: &str) -> Step {
    let (mut ids, mut secs, mut text) = (Vec::new(), None, None);
    let mut rest = rest.trim();
    while !rest.is_empty() {
        let (word, after) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let after = after.trim();
        if let Some(n) = word
            .trim_end_matches(',')
            .strip_prefix('@')
            .and_then(|n| n.parse().ok())
        {
            ids.push(n);
        } else if let Some(n) = seconds(word) {
            secs = Some(n);
            // `5 minutes`
            let unit = after.split_whitespace().next().unwrap_or("");
            if word.bytes().all(|b| b.is_ascii_digit())
                && unit.starts_with(|c: char| c.is_ascii_alphabetic())
                && let Some(n) = seconds(&format!("{word}{unit}"))
            {
                secs = Some(n);
                rest = after[unit.len()..].trim();
                continue;
            }
        } else if matches!(word, "for" | "until") && !after.is_empty() {
            // `wait for @3`, `wait @3 for 60s`
            let next = after.split_whitespace().next().unwrap_or("");
            if !next.starts_with('@') && seconds(after).is_none() {
                let quote = after.chars().next().filter(|c| matches!(c, '"' | '\'' | '`'));
                let bare = quote.and_then(|q| after.strip_prefix(q)?.strip_suffix(q));
                text = Some(bare.unwrap_or(after).to_string());
                break;
            }
        } else {
            return Step::Bad("write it as: wait @N [SECONDS] [for TEXT]".into());
        }
        rest = after;
    }
    Step::Wait { ids, secs, text }
}

fn is_diff_line(line: &&str) -> bool {
    line.is_empty()
        || line.starts_with([' ', '+', '-', '@', '\\'])
        || [
            "diff --git ",
            "index ",
            "new file",
            "deleted file",
            "similarity ",
            "rename ",
            "old mode",
            "new mode",
        ]
        .iter()
        .any(|p| line.starts_with(p))
}

/// Shell-style words, honouring quotes.
fn words(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut any = false;
    for c in text.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => word.push(c),
            None if c == '"' || c == '\'' || c == '`' => {
                quote = Some(c);
                any = true;
            }
            None if c.is_whitespace() => {
                if any || !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
                any = false;
            }
            None => word.push(c),
        }
    }
    if any || !word.is_empty() {
        out.push(word);
    }
    out
}

/// `sed -n 10,20p FILE` is a read; any other sed is a command.
fn sed(rest: &str) -> Step {
    let parts = words(rest);
    if parts.first().is_some_and(|w| w == "-n")
        && let Some(lines) = parts.get(1).and_then(|r| r.strip_suffix('p')).and_then(range)
        && let Some(path) = parts.get(2)
    {
        let mut addr = Addr::parse(path);
        addr.lines = Some(lines);
        return Step::Show(vec![addr]);
    }
    Step::Run(format!("sed {rest}"))
}

fn find(rest: &str, from_grep: bool) -> Step {
    let mut rest = rest;
    let mut show = false;
    for tail in ["| show", "|show"] {
        if let Some(r) = rest.strip_suffix(tail) {
            rest = r.trim_end();
            show = true;
        }
    }
    let (mut ignore_case, mut word, mut regex) = (false, false, false);
    while let Some(flags) = rest.strip_prefix('-') {
        let (flag, after) = flags.split_once(char::is_whitespace).unwrap_or((flags, ""));
        if after.is_empty() || !flag.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            break;
        }
        if !flag.starts_with('-') {
            ignore_case |= flag.contains('i');
            word |= flag.contains('w');
            regex |= flag.contains(['E', 'P', 'e']);
        }
        rest = after.trim_start();
        // a flag's own number: `-C 3`, `-m 5`
        if let Some((n, after)) = rest.split_once(char::is_whitespace)
            && n.parse::<u32>().is_ok()
            && flag.ends_with(['A', 'B', 'C', 'm'])
        {
            rest = after.trim_start();
        }
    }
    let whole = rest.to_string();
    let paths_in = |tail: &str| -> Vec<String> {
        words(tail.trim().strip_prefix("in ").unwrap_or(tail.trim()))
            .into_iter()
            .filter(|w| !w.starts_with('-'))
            .collect()
    };
    let first = rest.chars().next();
    let quoted = first.filter(|c| matches!(c, '"' | '\'' | '`' | '/')).and_then(|q| {
        // the closing mark is one that a space or the end follows
        let body = &rest[q.len_utf8()..];
        let tail = |i: usize| {
            let after = &body[i + q.len_utf8()..];
            if q == '/' {
                after.strip_prefix('i').unwrap_or(after)
            } else {
                after
            }
        };
        let ends: Vec<usize> = body
            .match_indices(q)
            .map(|(i, _)| i)
            .filter(|&i| !body[..i].ends_with('\\') && (tail(i).is_empty() || tail(i).starts_with(char::is_whitespace)))
            .collect();
        // quotes in the text itself need no escape: `find "a "b" c" in x.sh` ends where ` in ` or the line says
        let last = |is: &dyn Fn(&str) -> bool| ends.iter().rev().copied().find(|&i| is(tail(i).trim_start()));
        let close = match from_grep {
            true => None,
            false => last(&|t| t.starts_with("in ")).or_else(|| last(&str::is_empty)),
        };
        let close = close.or(ends.first().copied())?;
        Some((q, &body[..close], &body[close + q.len_utf8()..]))
    });
    let (query, paths) = match quoted {
        Some((q, body, tail)) => {
            let tail = if q == '/' {
                regex = true;
                match tail.strip_prefix('i') {
                    Some(t) => {
                        ignore_case = true;
                        t
                    }
                    None => tail,
                }
            } else {
                tail
            };
            let body = if q == '/' {
                body.replace("\\/", "/")
            } else {
                body.replace(&format!("\\{q}"), &q.to_string())
            };
            (body, paths_in(tail))
        }
        None if from_grep => {
            let mut parts = words(rest);
            let query = if parts.is_empty() {
                String::new()
            } else {
                parts.remove(0)
            };
            (query, parts.into_iter().filter(|w| !w.starts_with('-')).collect())
        }
        None => match rest.rsplit_once(" in ") {
            Some((query, tail)) => (query.trim().to_string(), paths_in(tail)),
            None => (rest.to_string(), Vec::new()),
        },
    };
    if query.is_empty() {
        return Step::Bad("`find` needs text to look for".into());
    }
    // grep's own pattern language, which a model that types `grep` or `rg` writes
    let grepped = from_grep && query.contains(['|', '\\', '^', '$', '[', '*', '+']);
    Step::Find {
        query: if grepped { query.replace("\\|", "|") } else { query },
        paths,
        whole,
        regex: regex || grepped,
        ignore_case,
        word,
        show,
    }
}

/// The heredoc a line opens: what stands before `<<TAG`, and the tag.
pub(super) fn heredoc(line: &str) -> Option<(&str, &str)> {
    let (before, tail) = line.rsplit_once("<<")?;
    let tag = tail.trim_start_matches('-').trim().trim_matches(['"', '\'']);
    let word = tag.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && tag.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    (word && !before.contains(" ==> ")).then_some((before.trim_end(), tag))
}

/// Whether `line` ends the text that `opener` opened with `<<tag`: the tag alone, at the start of the line or as far
/// in as the opener is. One further in is text, as in a shell: a script being written may well hold one.
pub(super) fn closes(line: &str, opener: &str, tag: &str) -> bool {
    let lead = &opener[..opener.len() - opener.trim_start().len()];
    let line = line.trim_end();
    line == tag
        || line.strip_prefix(lead) == Some(tag)
        || opener.contains("<<-") && line.trim_start_matches('\t') == tag
}

struct Parser<'a> {
    lines: Vec<&'a str>,
    at: usize,
}

impl<'a> Parser<'a> {
    fn next(&mut self) -> Option<&'a str> {
        let line = self.lines.get(self.at).copied();
        self.at += 1;
        line
    }

    fn peek(&self) -> Option<&&'a str> {
        self.lines.get(self.at)
    }

    /// Lines up to and including the one `last` accepts, or to the end.
    fn until(&mut self, last: impl Fn(&str) -> bool) -> Vec<&'a str> {
        let mut out = Vec::new();
        while let Some(line) = self.next() {
            out.push(line);
            if last(line) {
                break;
            }
        }
        out
    }

    /// A heredoc's text, or `None` when its closing line never comes: then nothing after it can be trusted.
    fn body(&mut self, tag: &str) -> Option<String> {
        let opener = self.at.checked_sub(1).map_or("", |i| self.lines[i]);
        let close = self.lines[self.at.min(self.lines.len())..]
            .iter()
            .position(|l| closes(l, opener, tag))?;
        let text = self.lines[self.at..self.at + close].join("\n");
        self.at += close + 1;
        Some(text)
    }

    fn unclosed(&mut self, tag: &str) -> Step {
        self.at = self.lines.len();
        Step::Bad(format!(
            "the text opened with <<{tag} is never closed: end it with a line that is only {tag}, not indented. Nothing from there on was done"
        ))
    }

    /// `agent [@NAME | @N] TASK`, the task on this line or up to END. It is prose: quotes in it are left alone.
    fn brief(&mut self, rest: &str, edit: bool, start: bool) -> Step {
        let (who, rest) = match rest.strip_prefix('@') {
            Some(named) => named.split_once(char::is_whitespace).unwrap_or((named, "")),
            None => ("", rest),
        };
        let mut task = rest.trim().to_string();
        if let Some((before, tag)) = heredoc(rest.trim()) {
            let Some(text) = self.body(tag) else {
                return self.unclosed(tag);
            };
            task = format!("{before}\n{text}").trim().to_string();
        }
        if task.is_empty() {
            return Step::Bad("write it as: agent TASK, or agent <<END, the task on lines of its own, END".into());
        }
        let after = who.parse().ok();
        Step::Agent(Brief {
            task,
            edit,
            name: (!who.is_empty() && after.is_none()).then(|| who.to_lowercase()),
            after,
            start,
        })
    }

    /// `type [@N] TEXT`, or the lines up to END.
    fn typing(&mut self, rest: &str) -> Step {
        let (id, text) = into(rest);
        let mut text = text.to_string();
        if let Some(("", tag)) = heredoc(text.trim()) {
            match self.body(tag) {
                Some(body) => text = body,
                None => return self.unclosed(tag),
            }
        } else if let Some(tag) = shell_heredoc(&text) {
            // meant for the shell that runs there; without its end, the line is all there is
            let at = self.at;
            match self.body(&tag) {
                Some(body) => text = format!("{text}\n{body}\n{tag}"),
                None => self.at = at,
            }
        }
        Step::Type {
            id,
            typed: Typed::Text(text),
        }
    }

    fn command(&mut self, rest: &str) -> Step {
        let mut command = rest.to_string();
        if let Some(("", tag)) = heredoc(rest) {
            return match self.body(tag) {
                Some(text) => Step::Run(text),
                None => self.unclosed(tag),
            };
        }
        // a shell heredoc, a trailing backslash or an open quote carries the command onto the next lines
        loop {
            let last = command.rsplit('\n').next().unwrap_or("");
            if let Some(tag) = shell_heredoc(last) {
                let Some(text) = self.body(&tag) else {
                    return self.unclosed(&tag);
                };
                command = format!("{command}\n{text}\n{tag}");
                break;
            }
            if !(last.ends_with('\\') || open_quote(&command)) {
                break;
            }
            match self.next() {
                Some(line) => {
                    command.push('\n');
                    command.push_str(line);
                }
                None => break,
            }
        }
        if command.trim().is_empty() {
            return Step::Bad("`run` needs a command".into());
        }
        Step::Run(command)
    }

    fn change(&mut self, kind: &str, rest: &str) -> Vec<Step> {
        let bad = |why: &str| vec![Step::Bad(why.to_string())];
        let opened = heredoc(rest);
        let head = opened.map_or(rest, |(before, _)| before);
        let (target, inline) = first_word(head);
        let (mut body, mut bare) = (None, false);
        if let Some((_, tag)) = opened {
            // no line at all, which is not one blank line
            let opener = self.at.checked_sub(1).map_or("", |i| self.lines[i]);
            bare = self.peek().is_some_and(|l| closes(l, opener, tag));
            match self.body(tag) {
                Some(text) => body = Some(text),
                None => return vec![self.unclosed(tag)],
            }
        } else if kind == "edit" && self.peek().is_some_and(|l| l.starts_with("<<<<<<<")) {
            // SEARCH/REPLACE blocks straight under the line that names the file
            let from = self.at;
            while self.peek().is_some_and(|l| l.starts_with("<<<<<<<")) {
                self.until(|l| l.starts_with(">>>>>>>"));
                while self.peek().is_some_and(|l| l.trim().is_empty()) {
                    self.at += 1;
                }
            }
            body = Some(self.lines[from..self.at].join("\n"));
        } else if kind == "edit" && self.peek().is_some_and(|l| l.starts_with("@@")) {
            let from = self.at;
            while self.peek().is_some_and(is_diff_line) {
                self.at += 1;
            }
            body = Some(self.lines[from..self.at].join("\n"));
        }
        // only an edit applies a patch: what `write` is given is a file's text, also when that file is a patch
        if kind == "edit"
            && let Some(text) = &body
            && text.trim_start().starts_with("*** Begin Patch")
        {
            return envelope(text);
        }
        if body.is_none() && !(kind == "edit" && inline.contains("==>")) {
            self.at = self.lines.len();
        }
        if target.is_empty() {
            return bad(&format!("`{kind}` needs a target, e.g. {kind} src/a.rs:10-12 <<END"));
        }
        let addr = Addr::parse(&target);
        let (all, inline) = match inline
            .strip_prefix("all")
            .filter(|r| r.is_empty() || r.starts_with(' '))
        {
            Some(r) => (true, r.trim_start()),
            None => (false, inline),
        };
        let change = match (kind, body) {
            ("write", Some(text)) => {
                return vec![Step::Write {
                    path: addr.name,
                    text: if bare { text } else { text + "\n" },
                }];
            }
            ("after" | "before", Some(_)) if bare => return bad(&format!("`{kind} {target}` has no text under it")),
            ("edit", Some(_)) if bare && addr.symbol.is_none() && addr.lines.is_none() => {
                return bad(&format!("there is no text for {target}; `delete {target}` removes it"));
            }
            ("edit", Some(_)) if bare => Change::Delete,
            ("after", Some(text)) => Change::After(text),
            ("before", Some(text)) => Change::Before(text),
            ("edit", Some(text)) => match edit_body(&text, all) {
                Ok(change) => change,
                Err(why) => return bad(&why),
            },
            ("edit", None) if inline.contains("==>") => {
                let (old, new) = inline.split_once(" ==> ").unwrap_or_else(|| {
                    inline
                        .split_once("==>")
                        .map_or((inline, ""), |(a, b)| (a.trim_end(), b.trim_start()))
                });
                if old.is_empty() {
                    return bad("the text before ==> is empty; use `after` or `before` to insert");
                }
                let (old, new) = level(margin(head, inline), old, new);
                Change::Swap { old, new, all }
            }
            _ => {
                return bad(&format!(
                    "`{kind} {target}` has no text. Open it with <<END on the same line, then the text, then a line END{}",
                    if kind == "edit" {
                        "; or on one line: edit PATH OLD ==> NEW"
                    } else {
                        ""
                    }
                ));
            }
        };
        vec![Step::Edit { addr, change }]
    }
}

/// The spaces and tabs right before `tail`, with which `text` ends, less the space that ends the word before them.
fn margin<'a>(text: &'a str, tail: &str) -> &'a str {
    let before = text.trim_end().strip_suffix(tail).unwrap_or("");
    let margin = &before[before.trim_end().len()..];
    margin.strip_prefix(' ').unwrap_or(margin)
}

/// Both sides of `OLD ==> NEW` without the indentation they share. `margin` is what was already taken off OLD. NEW
/// stands where OLD is found, behind the line's own indentation, so its own would come on top of that.
fn level(margin: &str, old: &str, new: &str) -> (String, String) {
    let indent = &new[..new.len() - new.trim_start_matches([' ', '\t']).len()];
    let shared = margin.bytes().zip(indent.bytes()).take_while(|(a, b)| a == b).count();
    if shared == 0 || new.len() == indent.len() {
        return (old.into(), new.into());
    }
    // one space more or less is a miscount next to the word before it, unless the indentation is all that changes
    let text = &new[indent.len()..];
    if margin.len().abs_diff(indent.len()) == 1 && !margin.contains('\t') && !indent.contains('\t') && text != old {
        return (old.into(), text.into());
    }
    (format!("{}{old}", &margin[shared..]), new[shared..].into())
}

/// The target a line starts with, and the rest. Quotes hold one together: `"a b.md":3`, `a.md#"Two words"`.
fn first_word(text: &str) -> (String, &str) {
    let text = text.trim();
    let mut word = String::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next().filter(|c| !c.is_whitespace()) {
        rest = &rest[c.len_utf8()..];
        if matches!(c, '"' | '\'' | '`')
            && (word.is_empty() || word.ends_with('#'))
            && let Some((held, after)) = rest.split_once(c)
        {
            word.push_str(held);
            rest = after;
        } else {
            word.push(c);
        }
    }
    (word, rest.trim_start())
}

/// What a heredoc under `edit` holds: SEARCH/REPLACE blocks, hunks, `old / ==> / new`, or the region's new text.
fn edit_body(text: &str, all: bool) -> Result<Change, String> {
    let lines: Vec<&str> = text.split('\n').collect();
    let first = lines.iter().find(|l| !l.trim().is_empty()).copied().unwrap_or("");
    if first.starts_with("<<<<<<<") {
        return search_replace(&lines).map(Change::Patch);
    }
    if first.starts_with("@@ ") || first.trim() == "@@" {
        return Ok(Change::Patch(hunks(&lines)));
    }
    let marks: Vec<usize> = (0..lines.len()).filter(|&i| lines[i].trim() == "==>").collect();
    match marks.as_slice() {
        [] => Ok(Change::Replace(text.into())),
        [at] => {
            let old = lines[..*at].join("\n");
            if old.trim().is_empty() {
                return Err("nothing stands above the ==> line; use `after` or `before` to insert".into());
            }
            Ok(Change::Swap {
                old,
                new: lines[at + 1..].join("\n"),
                all,
            })
        }
        _ => Err("one ==> line per edit: write a second `edit` for the second change".into()),
    }
}

fn search_replace(lines: &[&str]) -> Result<Vec<Hunk>, String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if !lines[i].starts_with("<<<<<<<") {
            i += 1;
            continue;
        }
        let find = |from: usize, mark: &str| (from..lines.len()).find(|&j| lines[j].starts_with(mark));
        let (Some(mid), Some(end)) = (find(i, "======="), find(i, ">>>>>>>")) else {
            return Err("a SEARCH block needs its ======= and >>>>>>> REPLACE lines".into());
        };
        if mid > end {
            return Err("a SEARCH block needs ======= before >>>>>>> REPLACE".into());
        }
        out.push(Hunk {
            old: lines[i + 1..mid].iter().map(|l| l.to_string()).collect(),
            new: lines[mid + 1..end].iter().map(|l| l.to_string()).collect(),
            ..Hunk::default()
        });
        i = end + 1;
    }
    Ok(out)
}

/// A hunk as it is read: old lines, new lines, the heading's words, its line number.
type Open<'a> = (Vec<&'a str>, Vec<&'a str>, Option<String>, Option<usize>);

/// Lines marked ` `, `-` and `+` under `@@` headings.
fn hunks(lines: &[&str]) -> Vec<Hunk> {
    let mut out: Vec<Open> = Vec::new();
    for line in lines {
        if let Some(head) = line.strip_prefix("@@") {
            let near = head
                .trim()
                .strip_prefix('-')
                .and_then(|r| r.split([',', ' ']).next())
                .and_then(|n| n.parse().ok());
            let anchor = head
                .rsplit("@@")
                .next()
                .map(str::trim)
                .filter(|a| !a.is_empty() && near.is_none());
            out.push((Vec::new(), Vec::new(), anchor.map(String::from), near));
            continue;
        }
        if line.starts_with("*** End of File") || line.starts_with('\\') {
            continue;
        }
        if out.is_empty() {
            out.push(Default::default());
        }
        let (old, new, ..) = out.last_mut().expect("a hunk was just pushed");
        match line.split_at_checked(1) {
            Some(("+", text)) => new.push(text),
            Some(("-", text)) => old.push(text),
            Some((" ", text)) => {
                old.push(text);
                new.push(text);
            }
            // a context line whose leading space was lost
            _ => {
                old.push(line);
                new.push(line);
            }
        }
    }
    out.into_iter()
        .map(|(mut old, mut new, anchor, near)| {
            // blank lines between hunks are the patch's, not the file's
            while old.last() == Some(&"") && new.last() == Some(&"") {
                old.pop();
                new.pop();
            }
            Hunk {
                old: old.into_iter().map(String::from).collect(),
                new: new.into_iter().map(String::from).collect(),
                anchor,
                near,
            }
        })
        .filter(|h| h.old != h.new)
        .collect()
}

/// The `*** Begin Patch` envelope Codex models write.
fn envelope(text: &str) -> Vec<Step> {
    let lines: Vec<&str> = text.lines().collect();
    let mut steps = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        let from = i;
        while i < lines.len() && (!lines[i].starts_with("*** ") || lines[i].starts_with("*** End of File")) {
            i += 1;
        }
        let body = &lines[from..i];
        if let Some(path) = line.strip_prefix("*** Add File: ") {
            let text: String = body
                .iter()
                .map(|l| format!("{}\n", l.strip_prefix('+').unwrap_or(l)))
                .collect();
            steps.push(Step::Write {
                path: path.trim().into(),
                text,
            });
        } else if let Some(path) = line.strip_prefix("*** Delete File: ") {
            steps.push(Step::Edit {
                addr: Addr::parse(path),
                change: Change::Delete,
            });
        } else if let Some(path) = line.strip_prefix("*** Update File: ") {
            let path = path.trim();
            let mut body = body.to_vec();
            let to = lines
                .get(i)
                .and_then(|l| l.strip_prefix("*** Move to: "))
                .map(str::trim);
            if to.is_some() {
                i += 1;
                let from = i;
                while i < lines.len() && (!lines[i].starts_with("*** ") || lines[i].starts_with("*** End of File")) {
                    i += 1;
                }
                body.extend(&lines[from..i]);
            }
            let hunks = hunks(&body);
            if !hunks.is_empty() {
                steps.push(Step::Edit {
                    addr: Addr {
                        name: path.into(),
                        ..Addr::default()
                    },
                    change: Change::Patch(hunks),
                });
            }
            if let Some(to) = to {
                steps.push(Step::Move {
                    from: path.into(),
                    to: to.into(),
                });
            }
        }
    }
    if steps.is_empty() {
        steps.push(Step::Bad("the patch names no file (`*** Update File: PATH`)".into()));
    }
    steps
}

fn unified(text: &str) -> Vec<Step> {
    let lines: Vec<&str> = text.lines().collect();
    let mut steps = Vec::new();
    let name = |raw: &str| {
        let raw = raw.split('\t').next().unwrap_or(raw).trim();
        raw.strip_prefix("a/")
            .or_else(|| raw.strip_prefix("b/"))
            .unwrap_or(raw)
            .to_string()
    };
    let mut i = 0;
    while i + 1 < lines.len() {
        let (Some(old), Some(new)) = (lines[i].strip_prefix("--- "), lines[i + 1].strip_prefix("+++ ")) else {
            i += 1;
            continue;
        };
        i += 2;
        let from = i;
        while i < lines.len()
            && !lines[i].starts_with("diff --git ")
            && !(lines[i].starts_with("--- ") && lines.get(i + 1).is_some_and(|l| l.starts_with("+++ ")))
        {
            i += 1;
        }
        let hunks = hunks(&lines[from..i]);
        if old.trim() == "/dev/null" {
            let text = hunks.iter().flat_map(|h| &h.new).map(|l| format!("{l}\n")).collect();
            steps.push(Step::Write { path: name(new), text });
        } else if new.trim() == "/dev/null" {
            steps.push(Step::Edit {
                addr: Addr {
                    name: name(old),
                    ..Addr::default()
                },
                change: Change::Delete,
            });
        } else {
            steps.push(Step::Edit {
                addr: Addr {
                    name: name(new),
                    ..Addr::default()
                },
                change: Change::Patch(hunks),
            });
        }
    }
    if steps.is_empty() {
        steps.push(Step::Bad(
            "the diff names no file (`--- a/PATH` then `+++ b/PATH`)".into(),
        ));
    }
    steps
}

/// The tag of a shell heredoc anywhere in a command line (`python3 - <<'EOF' | tail`), never `<<<`.
fn shell_heredoc(line: &str) -> Option<String> {
    for (i, _) in line.match_indices("<<") {
        if line[i..].starts_with("<<<") || line[..i].ends_with('<') || open_quote(&line[..i]) {
            continue;
        }
        let tail = line[i + 2..]
            .trim_start_matches('-')
            .trim_start()
            .trim_start_matches(['"', '\'']);
        let tag: String = tail
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if tag.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
            return Some(tag);
        }
    }
    None
}

fn open_quote(text: &str) -> bool {
    let mut quote = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match quote {
            Some('\'') if c == '\'' => quote = None,
            Some('\'') => {}
            _ if c == '\\' => {
                chars.next();
            }
            Some(q) if c == q => quote = None,
            None if c == '"' || c == '\'' => quote = Some(c),
            _ => {}
        }
    }
    quote.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(script: &str) -> Step {
        let mut steps = parse(script);
        assert_eq!(steps.len(), 1, "{steps:?}");
        steps.remove(0)
    }

    fn found(script: &str) -> (String, Vec<String>, bool) {
        match one(script) {
            Step::Find {
                query, paths, regex, ..
            } => (query, paths, regex),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn addresses() {
        let a = |s: &str| Addr::parse(s).to_string();
        for same in [
            "src/a.rs",
            "src/a.rs:10-20",
            "src/a.rs#Foo::go",
            "Foo::go",
            "@3",
            "@3:5-9",
            "a b.txt",
        ] {
            assert_eq!(a(same), same);
        }
        assert_eq!(a("src/a.rs:10:5"), "src/a.rs:10", "a compiler's line and column");
        assert_eq!(a("src/a.rs#L10-L20"), "src/a.rs:10-20");
        assert_eq!(a("tests/t.py::A::b"), "tests/t.py#A.b");
        assert_eq!(a("./x.rs:20-10"), "x.rs:10-20");
        assert_eq!(Addr::parse("Foo::go").name, "Foo::go");
        assert_eq!(Addr::parse("a.rs:7-").lines, Some((7, usize::MAX)));
        assert_eq!(Addr::parse("a.rs:0-20").lines, Some((1, 20)));
        assert_eq!(Addr::parse("a.rs:3-0").lines, None, "no range, and never lines 1 to 3");
        assert_eq!(a("ev:123456789012:5-9"), "ev:123456789012:5-9");
        let several = |s: &str| targets(s).iter().map(Addr::to_string).collect::<Vec<_>>().join(" ");
        assert_eq!(several("a.rs#load,save"), "a.rs#load a.rs#save");
        assert_eq!(several("a.rs:1-9,40-60"), "a.rs:1-9 a.rs:40-60");
        assert_eq!(
            (several("a.rs:10,20"), several("a, b.rs")),
            ("a.rs:10-20".into(), "a, b.rs".into())
        );
    }

    #[test]
    fn a_whole_thought_in_one_script() {
        let steps = parse(
            "# look, change, prove\nshow src/a.rs#go b.py:1-9\nfind \"let x\" in src tests | show\nedit src/a.rs:4 a < b ==> a <= b\nedit src/a.rs#go <<END\nfn go() {\n  \"<<END is fine here\"\n}\nEND\nrun cargo test go\n",
        );
        assert_eq!(
            steps.iter().map(Step::label).collect::<Vec<_>>(),
            [
                "show src/a.rs#go b.py:1-9",
                "find \"let x\" in src tests",
                "edit src/a.rs:4",
                "edit src/a.rs#go",
                "run cargo test go"
            ]
        );
        assert!(
            matches!(&steps[1], Step::Find { show: true, query, paths, .. } if query == "let x" && paths.len() == 2)
        );
        assert!(
            matches!(&steps[2], Step::Edit { change: Change::Swap { old, new, all: false }, .. } if old == "a < b" && new == "a <= b")
        );
        assert!(matches!(&steps[3], Step::Edit { change: Change::Replace(t), .. } if t.lines().count() == 3));
    }

    #[test]
    fn quotes_hold_a_target_together() {
        let label = |s: &str| one(s).label();
        assert_eq!(
            label("after a.md#\"Two words\" <<E\nx\nE"),
            label("after \"a.md#Two words\" <<E\nx\nE")
        );
        assert!(label("after a.md#\"Two words\" <<E\nx\nE").contains("a.md#Two words"));
        assert!(matches!(one("edit \"a b.md\":3 x ==> y"),
            Step::Edit { addr, .. } if addr == Addr::parse("a b.md:3")));
    }

    #[test]
    fn what_a_file_is_given_stays_text() {
        // an indented tag is a line of the file, not its end
        let steps = parse("write a.sh <<END\ncat <<X\n    END\ndelete b.txt\nEND\nshow a.sh");
        assert!(matches!(&steps[0], Step::Write { text, .. } if text == "cat <<X\n    END\ndelete b.txt\n"));
        assert_eq!(steps.len(), 2, "{steps:?}");
        // unless the whole step stands as far in
        let steps = parse("  write a.txt <<END\n  x\n  END\n  show a.txt");
        assert_eq!(steps.len(), 2, "{steps:?}");
        let patch = "*** Begin Patch\n*** Delete File: b.txt\n*** End Patch";
        let kept = one(&format!("write a.patch <<END\n{patch}\nEND"));
        assert!(matches!(kept, Step::Write { text, .. } if text.trim_end() == patch));
        let applied = one(&format!("apply_patch <<END\n{patch}\nEND"));
        assert!(
            matches!(
                applied,
                Step::Edit {
                    change: Change::Delete,
                    ..
                }
            ),
            "{applied:?}"
        );
    }

    #[test]
    fn find_takes_text_as_it_is_written() {
        assert_eq!(found("find foo bar"), ("foo bar".into(), vec![], false));
        assert_eq!(
            found("find fn go( in src/"),
            ("fn go(".into(), vec!["src/".into()], false)
        );
        assert_eq!(found("find /a.*b/ in x.rs"), ("a.*b".into(), vec!["x.rs".into()], true));
        assert_eq!(found("find /api/users"), ("/api/users".into(), vec![], false));
        assert_eq!(found("rg -n \"a|b\" src"), ("a|b".into(), vec!["src".into()], true));
        assert_eq!(found("grep -rn 'x\\|y' ."), ("x|y".into(), vec![".".into()], true));
        assert_eq!(
            found("rg -n -C 3 plain src"),
            ("plain".into(), vec!["src".into()], false)
        );
        assert_eq!(found("find \"say \\\"hi\\\"\""), ("say \"hi\"".into(), vec![], false));
        // quotes inside quotes
        assert_eq!(
            found("find \"if [ \"$A\" = \"$B\" ]\" in run.sh"),
            ("if [ \"$A\" = \"$B\" ]".into(), vec!["run.sh".into()], false)
        );
        assert_eq!(found("find \"a \"b\" c\""), ("a \"b\" c".into(), vec![], false));
    }

    #[test]
    fn shell_habits_become_reads_or_commands() {
        assert_eq!(one("sed -n 10,20p a.rs").label(), "show a.rs:10-20");
        assert_eq!(one("cat a.rs").label(), "show a.rs");
        assert_eq!(one("$ ls -la").label(), "run ls -la");
        assert_eq!(one("sed -i s/a/b/ x"), Step::Run("sed -i s/a/b/ x".into()));
        assert_eq!(
            one("run python3 - <<'EOF' | tail -1\nprint(1)\nEOF"),
            Step::Run("python3 - <<'EOF' | tail -1\nprint(1)\nEOF".into())
        );
        assert_eq!(one("run <<SH\ncd x\nls\nSH"), Step::Run("cd x\nls".into()));
        assert_eq!(one("run echo 'a\nb'"), Step::Run("echo 'a\nb'".into()));
        assert_eq!(one("run a \\\n  b"), Step::Run("a \\\n  b".into()));
        assert_eq!(one("run cat <<< hi"), Step::Run("cat <<< hi".into()));
        assert!(matches!(one("cargo test"), Step::Bad(why) if why.contains("run cargo test")));
    }

    #[test]
    fn unhandled_bodies_never_become_steps() {
        for head in [
            "cat > x <<EOF",
            "tee x <<EOF",
            "python3 - <<EOF",
            "write x",
            "after x",
            "edit x",
        ] {
            assert!(
                matches!(
                    parse(&format!("{head}\ndelete x\nrun echo bad\nEOF")).as_slice(),
                    [Step::Bad(_)]
                ),
                "{head}"
            );
        }
        assert_eq!(one("bash x"), Step::Run("bash x".into()));
        assert_eq!(one("sh x"), Step::Run("sh x".into()));
    }

    #[test]
    fn a_task_for_a_helper_is_prose() {
        let brief = |script: &str| match one(script) {
            Step::Agent(brief) => brief,
            other => panic!("{other:?}"),
        };
        let b = brief("agent find out why it doesn't build | and say so");
        assert_eq!(b.task, "find out why it doesn't build | and say so");
        assert!(!b.edit && !b.start && b.name.is_none() && b.after.is_none());
        let b = brief("start agent! @Codex fix <<END\na \"b\nrun x\nEND");
        assert_eq!(
            (b.task.as_str(), b.name.as_deref()),
            ("fix\na \"b\nrun x", Some("codex"))
        );
        assert!(b.edit && b.start);
        assert_eq!(b.label(), "agent! @codex fix");
        let b = brief("agent @3 and the tests?");
        assert_eq!((b.task.as_str(), b.after), ("and the tests?", Some(3)));
        assert!(matches!(one("agent"), Step::Bad(_)) && matches!(one("agent @codex"), Step::Bad(_)));
        assert!(matches!(parse("agent <<END\nno end")[..], [Step::Bad(_)]));
        // a program of that name is a command like any other
        assert_eq!(one("start agents serve"), Step::Start("agents serve".into()));
        assert_eq!(one("run agent x"), Step::Run("agent x".into()));
    }

    #[test]
    fn a_heredoc_left_open_stops_the_script_there() {
        let steps = parse("show a\nwrite b <<END\ntext\nrun rm c");
        assert_eq!(steps.len(), 2);
        assert!(matches!(&steps[1], Step::Bad(why) if why.contains("never closed")));
    }

    #[test]
    fn formats_other_models_were_trained_on() {
        let patch = "*** Begin Patch\n*** Update File: a.rs\n@@ fn go() {\n ctx\n-old\n+new\n*** Add File: b.rs\n+one\n+two\n*** Delete File: c.rs\n*** End Patch\nrun x";
        let steps = parse(patch);
        assert_eq!(steps.len(), 4);
        assert_eq!(
            steps[0],
            Step::Edit {
                addr: Addr::parse("a.rs"),
                change: Change::Patch(vec![Hunk {
                    old: vec!["ctx".into(), "old".into()],
                    new: vec!["ctx".into(), "new".into()],
                    anchor: Some("fn go() {".into()),
                    near: None
                }])
            }
        );
        assert_eq!(
            steps[1],
            Step::Write {
                path: "b.rs".into(),
                text: "one\ntwo\n".into()
            }
        );
        let blocks = "edit a.rs\n<<<<<<< SEARCH\nold\n=======\nnew\n>>>>>>> REPLACE\n\n<<<<<<< SEARCH\nx\n=======\n>>>>>>> REPLACE\nrun y";
        let steps = parse(blocks);
        assert_eq!(steps.len(), 2);
        assert!(
            matches!(&steps[0], Step::Edit { change: Change::Patch(h), .. } if h.len() == 2 && h[1].new.is_empty())
        );
        let diff = "--- a/x.rs\n+++ b/x.rs\n@@ -10,2 +10,2 @@ fn f()\n a\n-b\n+c\n";
        assert!(
            matches!(&parse(diff)[..], [Step::Edit { change: Change::Patch(h), .. }] if h[0].near == Some(10) && h[0].anchor.is_none())
        );
        assert_eq!(parse(&format!("```\n{diff}```")).len(), 1, "inside a code fence");
    }
}
