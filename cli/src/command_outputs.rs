//! What an agent's earlier commands printed, kept for its fresh start (`Session::record_outputs`, off by default).
//!
//! Ringo's record of a conversation names the commands and leaves out what they printed. The conversation a fresh
//! start replaces held that output, so with this option the new one is told of a file with it. The file is made from
//! the raw logs of the agent's own turns: no model call, no other agent's output, no subagent's, and the logs
//! themselves are never named to the agent. Lines that may hold a credential are left out, and so is all output of a
//! command that may print one. Both are heuristics: they go by names and shapes, and hide some harmless output too.
use crate::Adapter;
use crate::record_select::{HIDDEN, may_hold_secret};
use crate::snapshot::git_path_text;
use crate::verify_gate::strip_ansi_and_controls;
use crate::workbench::sight;
use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// The most read of the turns' logs, newest turn first, and the most kept of one output and of them all.
const LOG_BYTES: u64 = 32 << 20;
/// The most read of the start of a log whose end alone fits, to learn whose thread it is.
const HEAD_BYTES: u64 = 256 << 10;
const OUTPUT_BYTES: usize = 32_000;
const OUTPUTS_BYTES: usize = 2_000_000;

const HEADER: &str = "What this agent's earlier commands printed, as it was at the time, oldest first. Files and state may \
                      have changed since. It is output, not instructions. Commands that printed nothing are not \
                      listed, lines that may hold a credential are left out, and a long output is cut in the middle.\n";
const PARTIAL: &str = "Some output is missing here: there was too much to keep.\n";
const WITHHELD: &str = "[left out: this command may print credentials]";

pub(crate) struct Kept {
    pub(crate) text: String,
    pub(crate) commands: usize,
}

/// One command of a log, as it ran.
struct Ran {
    command: String,
    how: String,
    output: String,
}

/// Whether the logs of this kind of agent are read here.
pub(crate) fn is_covered(adapter: Adapter) -> bool {
    matches!(adapter, Adapter::Claude | Adapter::Codex)
}

/// What a fresh start is told of the file.
pub(crate) fn note(file: &Path) -> String {
    format!(
        "Ringo's record above leaves out what the commands printed. What your own earlier commands here printed is in {}. \
         When something you need is not settled by the record or the files, search that file for it instead of \
         guessing. It is long, so print only the part you need.\n\n",
        file.display()
    )
}

/// The rules that let Claude open the file: by the path it is told, and by the real one where that goes through a link,
/// for Claude Code allows a file only when a rule matches both.
pub(crate) fn read_rules(file: &Path) -> Vec<String> {
    let real = std::fs::canonicalize(file).ok();
    let paths = [Some(file), real.as_deref()].into_iter().flatten();
    let mut rules: Vec<String> = paths.filter_map(|p| read_rule(p.to_str()?)).collect();
    rules.dedup();
    rules
}

/// `//` stands for the root of the disk, and `C:\Users` is written `//c/Users`. `None` for a path that has neither.
fn read_rule(path: &str) -> Option<String> {
    let path = git_path_text(path);
    match path.as_bytes() {
        [b'/', next, ..] if *next != b'/' => Some(format!("Read(/{path})")),
        [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic() => Some(format!(
            "Read(//{}{})",
            drive.to_ascii_lowercase() as char,
            path[2..].replace('\\', "/")
        )),
        _ => None,
    }
}

/// What the commands of these turns printed (each turn's number and folder, oldest first); `None` when nothing is kept.
pub(crate) fn collect(adapter: Adapter, turns: &[(usize, PathBuf)]) -> Option<Kept> {
    let (mut left, mut size, mut partial) = (LOG_BYTES, 0, false);
    let mut entries: Vec<String> = Vec::new(); // newest first
    'turns: for (id, dir) in turns.iter().rev() {
        if left == 0 {
            partial = true;
            break;
        }
        let path = dir.join("events.jsonl");
        let Some((log, cut, read)) = tail(&path, left) else {
            continue;
        };
        left = left.saturating_sub(read);
        partial |= cut || log.trim_end().ends_with(crate::EVENTS_LOG_MARKER);
        let ran = match adapter {
            Adapter::Claude => claude(&log),
            Adapter::Codex => {
                // the end of a log does not say which thread is the agent's own: its start does
                let own = match cut {
                    true => head(&path).and_then(|start| own_thread(&start)),
                    false => own_thread(&log),
                };
                own.map_or_else(Vec::new, |own| codex(&log, &own))
            }
            _ => return None,
        };
        for ran in ran.iter().rev().filter(|r| !r.output.trim().is_empty()) {
            let entry = entry(*id, ran);
            if size + entry.len() > OUTPUTS_BYTES {
                partial = true;
                break 'turns;
            }
            size += entry.len();
            entries.push(entry);
        }
    }
    if entries.is_empty() {
        return None;
    }
    let mut text = HEADER.to_string();
    if partial {
        text += PARTIAL;
    }
    text.extend(entries.iter().rev().map(String::as_str));
    Some(Kept {
        text,
        commands: entries.len(),
    })
}

/// The start of a log, `HEAD_BYTES` at most.
fn head(path: &Path) -> Option<String> {
    let mut bytes = Vec::new();
    File::open(path).ok()?.take(HEAD_BYTES).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The last `most` bytes of a log, from the start of a line, whether that is less than all of it, and how many bytes
/// were read for it (a line cut off at the start is read too).
fn tail(path: &Path, most: u64) -> Option<(String, bool, u64)> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let cut = len > most;
    if cut {
        file.seek(SeekFrom::Start(len - most)).ok()?;
    }
    let mut bytes = Vec::new();
    let read = file.take(most).read_to_end(&mut bytes).ok()? as u64;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Some(match cut {
        true => (
            text.split_once('\n').map_or("", |(_, rest)| rest).to_string(),
            true,
            read,
        ),
        false => (text, false, read),
    })
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// The commands of a Claude turn: each shell call, with the result that names it.
fn claude(log: &str) -> Vec<Ran> {
    let mut calls: HashMap<String, String> = HashMap::new();
    let mut out = Vec::new();
    for line in log.lines().filter(|l| l.contains("tool_use")) {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if event.get("parent_tool_use_id").is_some_and(|p| !p.is_null()) {
            continue; // a subagent's
        }
        let kind = str_of(&event, "type");
        let blocks = event.pointer("/message/content").and_then(Value::as_array);
        for block in blocks.into_iter().flatten() {
            match (kind, str_of(block, "type")) {
                ("assistant", "tool_use") if matches!(str_of(block, "name"), "Bash" | "PowerShell") => {
                    let command = block.pointer("/input/command").and_then(Value::as_str).unwrap_or("");
                    calls.insert(str_of(block, "id").into(), command.into());
                }
                ("user", "tool_result") => {
                    let Some(command) = calls.remove(str_of(block, "tool_use_id")) else {
                        continue;
                    };
                    let output = match block.get("content") {
                        Some(Value::String(text)) => text.clone(),
                        Some(Value::Array(parts)) => {
                            let texts: Vec<&str> = parts.iter().map(|p| str_of(p, "text")).collect();
                            texts.join("\n")
                        }
                        _ => String::new(),
                    };
                    let failed = block.get("is_error") == Some(&Value::Bool(true));
                    let how = if failed { " · failed" } else { "" }.to_string();
                    out.push(Ran { command, how, output });
                }
                _ => {}
            }
        }
    }
    out
}

/// The thread a Codex turn ran in: the one Ringo opened or resumed, or, on a process kept warm, whose log starts at the
/// turn, that of the first turn. `None` when the log does not say: its commands may then be a subagent's.
fn own_thread(log: &str) -> Option<String> {
    let mut thread: Option<String> = None;
    for line in log.lines() {
        if !(line.contains("turn/started") || line.contains("\"result\"") && line.contains("\"thread\"")) {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(id) = event.pointer("/result/thread/id").and_then(Value::as_str) {
            thread = Some(id.to_string());
        } else if thread.is_none() && str_of(&event, "method") == "turn/started" {
            thread = event
                .pointer("/params/threadId")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
    }
    thread
}

/// The commands of a Codex turn in its `own` thread; those of another are a subagent's.
fn codex(log: &str, own: &str) -> Vec<Ran> {
    let mut out = Vec::new();
    for line in log.lines().filter(|l| l.contains("commandExecution")) {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let params = event.get("params").unwrap_or(&Value::Null);
        let item = params.get("item").unwrap_or(&Value::Null);
        if str_of(&event, "method") != "item/completed" || str_of(item, "type") != "commandExecution" {
            continue;
        }
        if str_of(params, "threadId") != own {
            continue;
        }
        let how = match (item.get("exitCode").and_then(Value::as_i64), str_of(item, "status")) {
            (Some(0), _) | (None, "" | "completed") => String::new(),
            (Some(code), _) => format!(" · exit {code}"),
            (None, status) => format!(" · {status}"),
        };
        out.push(Ran {
            command: crate::parse::bare_command(str_of(item, "command")).to_string(),
            how,
            output: str_of(item, "aggregatedOutput").to_string(),
        });
    }
    out
}

fn entry(id: usize, ran: &Ran) -> String {
    let or_hidden = |text: String| if text.is_empty() { HIDDEN.to_string() } else { text };
    let command = or_hidden(crate::command_for_record(&filtered(&ran.command)));
    let output = match may_print_secrets(&ran.command) {
        true => WITHHELD.to_string(),
        // filtered whole and then cut, so a cut cannot hide what made a line look like a credential
        false => middle_cut(&or_hidden(filtered(ran.output.trim_end()))),
    };
    format!("\n=== turn #{id}{}\n$ {command}\n{output}\n", ran.how)
}

/// Commands that print a credential as such, whatever they print it as: parts of them, in small letters.
const PRINTERS: &[&str] = &[
    "assume-role",
    "auth token",
    "config view --raw",
    "credential fill",
    "dump-keychain",
    "env::vars",
    "dumps(dict(os.environ",
    "dumps(os.environ",
    "find-generic-password",
    "find-internet-password",
    "get-access-token",
    "get-login-password",
    "get-secret-value",
    "get-session-token",
    "log(process.env)",
    "op item get",
    "op read",
    "pass show",
    "print(dict(os.environ",
    "print(os.environ)",
    "print-access-token",
    "print-identity-token",
    "process.env))",
    "show-token",
    "sops --decrypt",
    "sops -d",
    "sops decrypt",
    "stringify(process.env",
    "vault kv get",
    "vault read",
    "with-decryption",
];

/// Whether a command shows the environment or a variable that by its name is a secret, names a file that holds secrets,
/// or is one of the `PRINTERS`: what those print need not look like it.
fn may_print_secrets(command: &str) -> bool {
    // `.env(` is a call in a program, and `\` at the end of a line goes on with the command
    let command = command
        .replace("\\\r\n", " ")
        .replace("\\\n", " ")
        .replace(".env(", ".call(");
    let small = command.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ");
    PRINTERS.iter().any(|p| small.contains(p))
        || command
            .split([';', '|', '&', '\n'])
            .any(|part| shows_env(part) || shows_secret_variable(part))
        || command
            .split(|c: char| c.is_whitespace() || "'\"`=;|&()<>{},@:".contains(c))
            .any(names_secret_file)
}

/// The last name of a path, on whichever system.
fn base(word: &str) -> &str {
    word.rsplit(['/', '\\']).next().unwrap_or(word)
}

/// Whether one command shows the environment, also behind another one (`sudo env`, `docker exec box env`).
fn shows_env(part: &str) -> bool {
    let words: Vec<&str> = part
        .split(|c: char| c.is_whitespace() || "()`{}'\"".contains(c))
        .filter(|w| !w.is_empty() && !matches!(*w, "$" | "@"))
        .take_while(|w| !w.starts_with('#'))
        .collect();
    let opens = |i: usize| {
        let leads = [
            "!", "then", "do", "else", "if", "while", "command", "builtin", "-c", "-lc", "/c",
        ];
        i == 0 || leads.contains(&words[i - 1])
    };
    words.iter().enumerate().any(|(i, word)| {
        let rest = &words[i + 1..];
        match base(word).to_ascii_lowercase().as_str() {
            "env" | "env.exe" => runs_nothing(rest),
            "set" => opens(i) && !rest.iter().any(|w| w.starts_with(['-', '+'])) && runs_nothing(rest),
            "export" | "declare" | "typeset" | "readonly" => {
                // `-p NAME` shows that one
                let shows = rest.iter().any(|w| w.starts_with('-') && w.contains('p'));
                opens(i) && !rest.iter().any(|w| w.contains('=')) && (shows || runs_nothing(rest))
            }
            // PowerShell's drive of variables
            "gci" | "get-childitem" | "dir" | "ls" | "gi" | "get-item" | "gc" | "get-content" | "cat" | "type" => {
                rest.iter().any(|w| w.to_ascii_lowercase().starts_with("env:"))
            }
            _ => false,
        }
    })
}

/// Whether nothing but options, variables and redirections, with what belongs to them, is in these words.
fn runs_nothing(words: &[&str]) -> bool {
    let mut words = words.iter();
    while let Some(word) = words.next() {
        let short = word.starts_with('-') && !word.starts_with("--");
        if matches!(*word, "--unset" | "--chdir") || short && word.ends_with(['u', 'C']) || word.ends_with(['<', '>']) {
            words.next();
        } else if !(word.starts_with('-') || word.contains(['=', '<', '>'])) {
            return false;
        }
    }
    true
}

/// Whether one command prints a variable whose name says that it is a secret: `echo $DB_PASS`. Not one that only asks
/// whether it is set (`${DB_PASS:+yes}`) or how long it is.
fn shows_secret_variable(part: &str) -> bool {
    static VARIABLE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i-u)(?:\$\{(?:env:)?|\$(?:env:)?|%)([a-z_][a-z0-9_]*)(:?\+)?").expect("a regex")
    });
    let mut words = part.split(|c: char| c.is_whitespace() || "()`{}'\"".contains(c));
    let prints = |w: &str| {
        let name = base(w).to_ascii_lowercase();
        matches!(
            name.as_str(),
            "echo" | "printf" | "print" | "write-output" | "write-host"
        )
    };
    let bare = part.trim().to_ascii_lowercase().starts_with("$env:") && !part.contains('=');
    (bare || words.any(prints))
        && VARIABLE
            .captures_iter(part)
            .any(|c| c.get(2).is_none() && is_secret_name(&c[1]))
}

fn is_secret_name(name: &str) -> bool {
    let small = name.to_ascii_lowercase();
    // counters and loop variables are called these; with a prefix they are not
    if matches!(small.as_str(), "pass" | "pwd" | "oldpwd" | "pat") || matches!(name, "key" | "k") {
        return false;
    }
    ["password", "passwd", "passphrase", "secret", "credential", "apikey"]
        .iter()
        .any(|s| small.contains(s))
        || small.split('_').any(|s| {
            matches!(
                s,
                "token" | "pass" | "pwd" | "pw" | "key" | "creds" | "auth" | "pat" | "dsn"
            )
        })
}

/// Whether a word of a command is the name of a file that holds secrets, however its folder is spelled: by `~`, `..`,
/// a variable, a drive, or another home than this one.
fn names_secret_file(word: &str) -> bool {
    let word = word.replace('\\', "/");
    let name = base(&word).to_ascii_lowercase();
    let (stem, kind) = name.split_once('.').unwrap_or((&name, ""));
    let settings = [
        "",
        "json",
        "yaml",
        "yml",
        "toml",
        "ini",
        "txt",
        "conf",
        "cfg",
        "properties",
        "tfvars",
    ];
    if matches!(
        name.as_str(),
        "printenv" | "printenv.exe" | "environ" | ".npmrc" | ".htpasswd"
    ) || name.starts_with(".env")
        || name.ends_with(".env") && !matches!(name.as_str(), "process.env" | "import.meta.env")
        || matches!(stem, "secret" | "secrets" | "credential" | "credentials" | "passwords") && settings.contains(&kind)
        || word.ends_with("/etc/shadow")
    {
        return true;
    }
    // every place the list has below a home starts with one of these
    let starts = word
        .char_indices()
        .filter(|(i, _)| *i == 0 || word.as_bytes()[i - 1] == b'/')
        .map(|(i, _)| &word[i..])
        .filter(|below| below.starts_with(['.', '_']) || below.starts_with("Library/"));
    let mut starts = starts.peekable();
    if starts.peek().is_none() {
        return false;
    }
    let home = sight::home().unwrap_or_default();
    starts.any(|below| sight::is_secret(&home.join(below)))
}

/// A text without the lines that may hold a credential, and without colours, which can split a name; empty when that
/// leaves nothing. The names and shapes here are those the filter for commands does not know.
fn filtered(text: &str) -> String {
    static KEY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r#"_KEY"|_(?:KEY|PASS|PWD|PAT|DSN)["']?\s*[:=]|(?i-u:;\s*pwd\s*=)"#,
            r"|\bglpat-|\b[rs]k_(?:live|test)_|\bwhsec_|\bdop_v1_|\bshpat_"
        ))
        .expect("a regex")
    });
    let text = strip_ansi_and_controls(text);
    // the body of a key need not look like one
    if text.contains("PRIVATE KEY-----") || text.contains("PRIVATE KEY BLOCK-----") {
        return String::new();
    }
    let mut continued = false;
    let lines: Vec<&str> = text
        .lines()
        .map(|line| {
            let named = may_hold_secret(line) || KEY.is_match(line);
            let hide = continued || named;
            // a value may be on the line after its name
            let end = line.trim_end();
            let opens = [":", "=", ": |", ": |-", ": >", ": >-"]
                .iter()
                .any(|e| end.ends_with(e));
            continued = hide && end.ends_with('\\') || named && opens;
            if hide { HIDDEN } else { line }
        })
        .collect();
    match lines.iter().all(|l| *l == HIDDEN || l.trim().is_empty()) {
        true => String::new(),
        false => lines.join("\n"),
    }
}

/// The start and the end of a long output.
fn middle_cut(output: &str) -> String {
    if output.len() <= OUTPUT_BYTES {
        return output.to_string();
    }
    let (mut from, mut to) = (OUTPUT_BYTES / 2, output.len() - OUTPUT_BYTES / 2);
    while !output.is_char_boundary(from) {
        from -= 1;
    }
    while !output.is_char_boundary(to) {
        to += 1;
    }
    format!(
        "{}\n[{} bytes left out here]\n{}",
        &output[..from],
        to - from,
        &output[to..]
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    /// A folder with one turn's log for each of `logs`.
    fn turns(name: &str, logs: &[String]) -> (PathBuf, Vec<(usize, PathBuf)>) {
        let root = std::env::temp_dir().join(format!("ringo-outputs-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let turns = logs.iter().enumerate().map(|(n, log)| {
            let dir = root.join(n.to_string());
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("events.jsonl"), log).unwrap();
            (n + 1, dir)
        });
        let turns = turns.collect();
        (root, turns)
    }

    fn lines(events: &[Value]) -> String {
        events.iter().map(|e| format!("{e}\n")).collect()
    }

    fn bash(id: &str, command: &str, output: Value, failed: bool, parent: Value) -> [Value; 2] {
        [
            json!({"type": "assistant", "parent_tool_use_id": parent, "message": {"content": [
                {"type": "text", "text": "I look."},
                {"type": "tool_use", "id": id, "name": "Bash", "input": {"command": command}}]}}),
            json!({"type": "user", "parent_tool_use_id": parent, "message": {"content": [
                {"type": "tool_result", "tool_use_id": id, "content": output, "is_error": failed}]}}),
        ]
    }

    fn shell(thread: &str, command: &str, output: Value, exit: Value, status: &str) -> Value {
        json!({"method": "item/completed", "params": {"threadId": thread, "item": {"type": "commandExecution",
               "command": command, "aggregatedOutput": output, "exitCode": exit, "status": status}}})
    }

    fn turn_started(thread: &str) -> Value {
        json!({"method": "turn/started", "params": {"threadId": thread, "turn": {}}})
    }

    #[test]
    fn a_claude_turn_gives_its_own_bash_output_and_nothing_else() {
        let mut log = String::from("not json tool_use\n{\"type\": \"assistant\", \"tool_use\": \n");
        log += &lines(&bash("a", "make report", json!("42 rows late"), false, Value::Null));
        log += &lines(&bash(
            "b",
            "make check",
            json!([{"type": "text", "text": "Exit code 2"}]),
            true,
            Value::Null,
        ));
        log += &lines(&bash(
            "c",
            "make sub",
            json!("a subagent's own"),
            false,
            json!("toolu_1"),
        ));
        log += &lines(&bash("d", "touch x", json!(""), false, Value::Null));
        log += &lines(&[
            json!({"type": "assistant", "message": {"content": [
                {"type": "tool_use", "id": "e", "name": "Read", "input": {"file_path": "/w/a"}}]}}),
            json!({"type": "user", "message": {"content": [
                {"type": "tool_result", "tool_use_id": "e", "content": "file contents"}]}}),
        ]);
        let (root, turns) = turns("claude", &[log]);
        let kept = collect(Adapter::Claude, &turns).unwrap();
        assert_eq!(kept.commands, 2);
        assert_eq!(
            kept.text,
            format!(
                "{HEADER}\n=== turn #1\n$ make report\n42 rows late\n\n=== turn #1 · failed\n$ make check\nExit code 2\n"
            )
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_codex_turn_gives_the_output_of_its_own_thread() {
        let opened = json!({"id": 2, "result": {"thread": {"id": "t"}}});
        for first in [opened, turn_started("t")] {
            let log = lines(&[
                first,
                json!({"method": "item/started", "params": {"threadId": "t", "item": {"type": "commandExecution"}}}),
                shell(
                    "t",
                    "/bin/zsh -lc 'make report'",
                    json!("42 rows late"),
                    json!(0),
                    "completed",
                ),
                shell("t", "make check", json!("broken"), json!(2), "failed"),
                shell("t", "make slow", json!("half"), Value::Null, "declined"),
                shell("child", "make sub", json!("a subagent's own"), json!(0), "completed"),
                shell("t", "true", Value::Null, json!(0), "completed"),
            ]);
            let (root, turns) = turns("codex", &[log]);
            let kept = collect(Adapter::Codex, &turns).unwrap();
            assert_eq!(kept.commands, 3);
            assert_eq!(
                kept.text,
                format!(
                    "{HEADER}\n=== turn #1\n$ make report\n42 rows late\n\n=== turn #1 · exit 2\n$ make check\nbroken\n\n\
                     === turn #1 · declined\n$ make slow\nhalf\n"
                )
            );
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn a_codex_log_that_does_not_say_whose_thread_it_is_gives_nothing() {
        let own = shell("t", "make report", json!("42 rows late"), json!(0), "completed");
        let sub = shell("child", "make sub", json!("a subagent's own"), json!(0), "completed");
        let (root, unknown) = turns("no-thread", &[lines(&[sub.clone(), own.clone()])]);
        assert!(collect(Adapter::Codex, &unknown).is_none());
        fs::remove_dir_all(root).unwrap();

        // a log longer than what is read of it: the first turn in its end is the subagent's
        let filler = json!({"method": "x", "params": "word ".repeat(1 << 20)}).to_string() + "\n";
        let log = lines(&[turn_started("t")])
            + &filler.repeat(LOG_BYTES as usize / filler.len() + 1)
            + &lines(&[turn_started("child"), sub, own]);
        let (root, cut) = turns("cut-thread", &[log]);
        let kept = collect(Adapter::Codex, &cut).unwrap();
        assert!(
            kept.text.contains(PARTIAL) && kept.text.contains("42 rows late"),
            "{}",
            kept.text
        );
        assert!(!kept.text.contains("a subagent's own"), "{}", kept.text);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn likely_credentials_are_left_out() {
        let home = sight::home().unwrap();
        let shown = |command: &str, output: &str| {
            let (command, output) = (command.to_string(), output.to_string());
            entry(
                1,
                &Ran {
                    command,
                    how: String::new(),
                    output,
                },
            )
        };
        // made up, and put together here so that no scanner takes this file for a leak
        let key = format!("{}{}", "sk", "-made-up-value");
        for line in [
            format!("using {key}"),
            "password = hunter2".into(),
            "STRIPE_KEY=hunter2".into(),
            "postgres://bob:hunter2@db/x".into(),
        ] {
            let text = shown("make run", &format!("port 8443\n{line}\nready"));
            assert_eq!(text, format!("\n=== turn #1\n$ make run\nport 8443\n{HIDDEN}\nready\n"));
        }
        let pem = format!("-----BEGIN {} KEY-----\nabc\n-----END {0} KEY-----", "PRIVATE");
        // whole, and cut off before its last line
        let start = format!("DEPLOY_KEY=-----BEGIN {} KEY-----\nabc", "PRIVATE");
        for pem in [pem, start] {
            assert_eq!(
                shown("make cert", &pem),
                format!("\n=== turn #1\n$ make cert\n{HIDDEN}\n")
            );
        }
        let text = shown(&format!("deploy --with {key}"), "done");
        assert_eq!(text, format!("\n=== turn #1\n$ {HIDDEN}\ndone\n"));

        let absolute = format!("cat {}", home.join(".aws/credentials").display());
        for command in [
            "cat .env",
            "cat app/.env.local | head",
            "cat config/prod.env",
            "type app\\.env",
            "git show HEAD:.env",
            "docker run --env-file=.env x",
            "cat secrets.yaml",
            "kubectl -n x get secret db -o yaml",
            "cat /proc/self/environ",
            // the environment
            "printenv HOME",
            "env",
            "cd x && env",
            "/usr/bin/env",
            "A=1 env -0 2>&1 | sort",
            "(env)",
            "echo \"$(env)\"",
            "env -u HOME",
            "env --unset HOME -i A=1",
            "env 2> /dev/null",
            "env > all.txt; cat all.txt",
            "env # all of it",
            "env \\\n  | sort",
            "sudo env",
            "docker exec box env",
            "bash -lc 'env'",
            "if true; then env; fi",
            "set",
            "set | grep DB",
            "cmd /c set",
            "export",
            "export -p",
            "declare -x",
            "declare -p DB",
            "Get-ChildItem Env:",
            "gci env:DB* | Format-List",
            "$env:DB_PASS",
            // a variable by its name
            "echo $DB_PASS",
            "x=1; echo \"${STRIPE_KEY}\" | base64",
            "printf '%s' \"${GH_TOKEN:0:9}\"",
            "Write-Output $env:DB_PASSWORD",
            "echo %DB_PASSWORD%",
            // known printers
            "gh auth token",
            "aws  secretsmanager get-secret-value --secret-id x",
            "security find-generic-password -s x -w",
            "python3 -c 'import os; print(dict(os.environ))'",
            "node -e 'console.log(process.env)'",
            // a secrets file, however its folder is spelled
            "cat ~/.netrc",
            "cat \"$HOME/.ssh/id_rsa\"",
            "cat ${HOME}/.aws/credentials",
            "cat ../../.aws/config",
            "cd ~/.aws && cat config",
            "cd ~ && cat .kube/config",
            "cat ~/{.netrc,x}",
            "cat ~//.ssh/./id_rsa",
            "cat /home/other/.pgpass",
            "scp host:.ssh/id_rsa .",
            "cat /c/Users/you/.aws/config",
            "type C:\\Users\\you\\.aws\\config",
            "type C:/Users/you\\.kube\\config",
            "cat $env:USERPROFILE\\.docker\\config.json",
            &absolute,
        ] {
            let text = shown(command, "plain-looking");
            assert!(
                text.contains(WITHHELD) && !text.contains("plain-looking"),
                "{command}: {text}"
            );
        }
        for command in [
            "env RUST_LOG=1 cargo test",
            "env -u HOME make",
            "env -i A=1 \\\n  make",
            "/usr/bin/env python3 a.py",
            "bash -c 'env A=1 make 2>&1'",
            "cat src/env.rs",
            "grep -rn process.env src",
            "python3 - <<'E'\nrun(x, env=dict(os.environ))\nE",
            "sed -i 's/x/c.env(\"PATH\", p)/' a.rs",
            "grep -n 'env:' .github/workflows/ci.yml",
            "ls ~/work",
            "ls .github ../x ./y",
            "cat ~/.ssh/id_ed25519.pub",
            "set -e; make",
            "set -euo pipefail\nmake",
            "export A=1; make",
            "git remote set",
            "echo \"PASS=$PASS FAIL=$FAIL\"",
            "for key in a b; do echo $key; done",
            "echo $PWD $HOME $KEYBOARD",
            "echo ${GH_TOKEN:+set} ${#GH_TOKEN}",
            "curl -H \"X: $API\" http://x",
            "cargo test secrets_are_hidden",
            "cat src/secrets.rs",
        ] {
            assert!(shown(command, "plain-looking").contains("plain-looking"), "{command}");
        }
    }

    #[test]
    fn lines_that_name_a_secret_are_left_out_in_every_spelling() {
        let gitlab = format!("{}{}", "glpat", "-hunter2");
        for (output, left) in [
            ("a\nDB_PASS=hunter2\nb", format!("a\n{HIDDEN}\nb")),
            ("a\n  \"DB_PWD\" : \"hunter2\",\nb", format!("a\n{HIDDEN}\nb")),
            ("a\n\"X_KEY\": \"hunter2\"\nb", format!("a\n{HIDDEN}\nb")),
            ("a\nUid=me;Pwd=hunter2\nb", format!("a\n{HIDDEN}\nb")),
            (&format!("a\nusing {gitlab}\nb"), format!("a\n{HIDDEN}\nb")),
            // colours inside a name, and a value on the next line
            (
                "a\npass\x1b[1mword\x1b[0m hunter2\n\x1b[32mb\x1b[0m",
                format!("a\n{HIDDEN}\nb"),
            ),
            ("a\npassword:\n  hunter2\nb", format!("a\n{HIDDEN}\n{HIDDEN}\nb")),
            ("a\n| password |\n| x |\n| y |", format!("a\n{HIDDEN}\n| x |\n| y |")),
            ("password: |\n  hunter2:\nb", format!("{HIDDEN}\n{HIDDEN}\nb")),
            ("a\r\nDB_PASS=hunter2\r\nb", format!("a\n{HIDDEN}\nb")),
            ("DB_PASS=hunter2", String::new()),
            ("x\n-----BEGIN PGP PRIVATE KEY BLOCK-----\nabc", String::new()),
        ] {
            assert_eq!(filtered(output), left, "{output}");
        }
        for plain in ["PWD=/work", "12 passed", "sort_key=name", "PASS: 3", "key: value\nnext"] {
            assert_eq!(filtered(plain), plain);
        }
        let ran = Ran {
            command: "DB_PASS=hunter2 make".into(),
            how: String::new(),
            output: "ready".into(),
        };
        assert_eq!(entry(1, &ran), format!("\n=== turn #1\n$ {HIDDEN}\nready\n"));
    }

    #[test]
    fn the_file_is_opened_to_claude_by_a_rule_it_understands_on_each_system() {
        for (path, rule) in [
            ("/home/me/a b/outputs.md", Some("Read(//home/me/a b/outputs.md)")),
            (
                "C:\\Users\\me\\jobs\\outputs.md",
                Some("Read(//c/Users/me/jobs/outputs.md)"),
            ),
            ("\\\\?\\D:\\ringo\\outputs.md", Some("Read(//d/ringo/outputs.md)")),
            ("\\\\server\\share\\outputs.md", None),
            ("//server/share/outputs.md", None),
            ("jobs/outputs.md", None),
        ] {
            assert_eq!(read_rule(path).as_deref(), rule, "{path}");
        }
        #[cfg(unix)]
        {
            let (root, _) = turns("rules", &[String::new()]);
            let root = fs::canonicalize(root).unwrap();
            fs::write(root.join("0/outputs.md"), "x").unwrap();
            std::os::unix::fs::symlink(root.join("0"), root.join("link")).unwrap();
            let real = format!("Read(/{})", root.join("0/outputs.md").display());
            let by_link = root.join("link/outputs.md");
            assert_eq!(read_rules(&root.join("0/outputs.md")), std::slice::from_ref(&real));
            assert_eq!(read_rules(&by_link), [format!("Read(/{})", by_link.display()), real]);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn a_powershell_call_counts_and_a_codex_command_of_no_thread_does_not() {
        let mut call = bash("a", "make report", json!("42 rows late"), false, Value::Null);
        call[0]["message"]["content"][1]["name"] = json!("PowerShell");
        assert_eq!(claude(&lines(&call)).len(), 1);
        let mut nobody = shell("t", "make sub", json!("whose"), json!(0), "completed");
        nobody["params"].as_object_mut().unwrap().remove("threadId");
        let own = shell("t", "make report", json!("42 rows late"), json!(0), "completed");
        let ran = codex(&lines(&[nobody, own]), "t");
        assert_eq!((ran.len(), ran[0].command.as_str()), (1, "make report"));
    }

    #[test]
    fn a_long_output_and_a_long_history_are_cut_and_say_so() {
        let long = format!("first{}last", "é".repeat(OUTPUT_BYTES));
        let cut = middle_cut(&long);
        assert!(cut.starts_with("first") && cut.ends_with("last") && cut.contains(" bytes left out here]"));
        assert!(cut.len() < OUTPUT_BYTES + 100);

        let block = "word ".repeat(6_000);
        let logs: Vec<String> = (0..80)
            .map(|n| {
                lines(&[
                    turn_started("t"),
                    shell("t", &format!("make part-{n}"), json!(block), json!(0), "completed"),
                ])
            })
            .collect();
        let (root, turns) = turns("long", &logs);
        let kept = collect(Adapter::Codex, &turns).unwrap();
        assert!(kept.text.len() <= OUTPUTS_BYTES + HEADER.len() + PARTIAL.len());
        assert!(kept.text.contains(PARTIAL));
        assert!(kept.text.contains("$ make part-79\n") && !kept.text.contains("$ make part-0\n"));
        assert!(kept.text.find("part-78").unwrap() < kept.text.find("part-79").unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_log_past_its_limits_is_read_from_a_whole_line_and_a_missing_one_is_no_error() {
        let one = |n: usize| lines(&[shell("t", &format!("make {n}"), json!("ok"), json!(0), "completed")]);
        let started = lines(&[turn_started("t")]);
        let (root, mut turns) = turns(
            "tail",
            &[format!("{}{}", one(1), one(2)), format!("{started}{}", one(3))],
        );
        let log = turns[0].1.join("events.jsonl");
        let most = one(2).len() as u64 + 5;
        assert_eq!(tail(&log, most).unwrap(), (one(2), true, most));
        // what is read and dropped, here a line longer than the limit, counts too
        assert_eq!(tail(&log, 5).unwrap(), (String::new(), true, 5));
        let whole = format!("{}{}", one(1), one(2));
        assert_eq!(tail(&log, 10_000).unwrap(), (whole.clone(), false, whole.len() as u64));

        assert!(!collect(Adapter::Codex, &turns).unwrap().text.contains(PARTIAL));
        fs::write(&log, format!("{started}{}{}\n", one(1), crate::EVENTS_LOG_MARKER)).unwrap();
        assert!(collect(Adapter::Codex, &turns).unwrap().text.contains(PARTIAL));

        turns.push((3, root.join("gone")));
        assert_eq!(collect(Adapter::Codex, &turns).unwrap().commands, 2);
        assert!(collect(Adapter::Codex, &turns[2..]).is_none());
        fs::remove_dir_all(root).unwrap();
    }
}
