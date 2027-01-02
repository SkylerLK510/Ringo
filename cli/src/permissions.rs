//! Permission rules, safety gates, and command-matching helpers for Ringo turns.

use crate::parse::{self, Permission};
use crate::{resolved, workbench};
use std::fs;
use std::path::{Path, PathBuf};

/// The owner's answer to a permission prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Once,
    /// Allow it and the same rule for the rest of this session, in every agent turn.
    Session,
    Deny,
}

/// Actions that wait for the owner in ask and auto mode alike, whatever an allow rule or a safety review says, as
/// Claude permission rules (ask rules win over allow rules). Claude's auto-mode review blocks more on its own
/// (force pushes, destroying files that existed before the session, downloading and running code, sending data
/// out); these name what must reach a person. The owner's own list, `permissions.json` {"ask": [...]} in Ringo's
/// state folder, is added to it.
pub const ALWAYS_ASK: [&str; 16] = [
    "Bash(sudo:*)",
    "Bash(dd:*)",
    "Bash(mkfs:*)",
    "Bash(diskutil:*)",
    "Bash(git push --force:*)",
    "Bash(git push -f:*)",
    "Bash(gh release:*)",
    "Bash(gh repo create:*)",
    "Bash(gh repo delete:*)",
    "Bash(gh gist create:*)",
    "Edit(~/.claude/**)",
    "Write(~/.claude/**)",
    "Edit(~/.codex/**)",
    "Write(~/.codex/**)",
    "Edit(~/.gemini/**)",
    "Write(~/.gemini/**)",
];

/// `ALWAYS_ASK` with the owner's own `ask` rules from `permissions.json` in Ringo's state folder.
pub(crate) fn ask_rules(root: &Path) -> Vec<String> {
    let mut rules: Vec<String> = ALWAYS_ASK.iter().map(|r| r.to_string()).collect();
    let own: Vec<String> = own_rules(root, "ask")
        .into_iter()
        .filter(|r| !rules.contains(r))
        .collect();
    rules.extend(own);
    rules
}

/// What the owner lets agents do in strict mode without being asked, the `allow` rules of the same file: commands,
/// which then run outside Ringo's sandbox (`Bash(docker compose:*)`), and files outside the project
/// (`Read(~/specs/**)`, `Edit(~/notes/**)`).
pub(crate) fn free_rules(root: &Path) -> Vec<String> {
    let home = workbench::sight::home().unwrap_or_default();
    let rules = own_rules(root, "allow").into_iter();
    rules
        .filter(|r| ["Bash(", "Read(", "Edit("].iter().any(|tool| r.starts_with(tool)))
        .map(|r| match r.split_once("(~/") {
            Some((tool @ ("Read" | "Edit"), rest)) => format!("{tool}({}/{rest}", home.display()),
            _ => r,
        })
        .collect()
}

fn own_rules(root: &Path, key: &str) -> Vec<String> {
    let own = fs::read_to_string(root.join("permissions.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
    let rules = own.iter().filter_map(|v| v.get(key)?.as_array()).flatten();
    rules.filter_map(|r| r.as_str()).map(str::to_string).collect()
}

/// Claude Code tools that act outside the agent's turn, denied by default. Only Workflow can opt in through Ultracode.
pub const OUT_OF_TURN_TOOLS: [&str; 16] = [
    "CronCreate",
    "CronDelete",
    "CronList",
    "ScheduleWakeup",
    "RemoteTrigger",
    "PushNotification",
    "SendToProject",
    "SendToProjectContext",
    "EnterWorktree",
    "ExitWorktree",
    "DesignSync",
    "ReportFindings",
    "SavePlugin",
    "Workflow",
    "ListAgents",
    "SendMessage",
];

/// The tools of Ringo's own servers beside its file tool: they look things up in Ringo's record or hand a task to a turn
/// Ringo starts and holds to the same access.
pub(crate) const RINGOS_OWN: [&str; 8] = [
    "mcp__ringo__ask_agent",
    "mcp__ringo__ask_agents",
    "mcp__ringo__handoff_agent",
    "mcp__ringo_ctx__ringo_hydrate",
    "mcp__ringo_ctx__ringo_evidence_search",
    "mcp__ringo_ctx__ringo_ledger_read",
    "mcp__ringo_tools__select_read",
    "mcp__ringo_tools__batch_read",
];

/// Full access is Ringo's own tool's: without it an agent would need its own shell unlocked, out of Ringo's hands.
pub const FULL_NEEDS_TOOL: &str = "full mode gives commands to Ringo's own tool, so that tool has to be on: \
    start Ringo with RINGO_NATIVE_TOOLS=1, then /mode full";

/// Where a shell command could start (the line's start, after whitespace or `;&|()`$`).
fn command_boundary(c: Option<char>) -> bool {
    c.is_none_or(|c| c.is_whitespace() || ";&|()`$".contains(c))
}

/// The command with each absolute path that starts a word cut to its last part, so `/usr/bin/sudo -n` reads as
/// `sudo -n` for the always-ask rules. Only for matching: an extra match only asks once more.
pub(crate) fn without_command_paths(command: &str) -> String {
    let mut out = String::with_capacity(command.len());
    let mut chars = command.char_indices().peekable();
    let mut prev = None;
    while let Some((i, c)) = chars.next() {
        if c == '/' && command_boundary(prev) {
            let end = command[i..]
                .find(|c: char| command_boundary(Some(c)))
                .map_or(command.len(), |n| i + n);
            let word = &command[i..end];
            out.push_str(word.rsplit('/').next().unwrap_or(word));
            while chars.peek().is_some_and(|(j, _)| *j < end) {
                chars.next();
            }
            prev = word.chars().next_back();
            continue;
        }
        out.push(c);
        prev = Some(c);
    }
    out
}

/// The command as the always-ask rules read it beside how it is written, each time with its paths cut
/// (`without_command_paths`): with its quotes as spaces, so what a shell is handed as one word (`zsh -lc 'sudo ls'`) is
/// seen as the command it is, and with its quotes left out, as a shell joins what they part (`su'do' ls`, `pu\sh`).
/// Only for matching, as above.
fn as_a_shell_reads(command: &str) -> [String; 3] {
    let quote = |c: char| matches!(c, '\'' | '"' | '\\');
    let open: String = command.chars().map(|c| if quote(c) { ' ' } else { c }).collect();
    let joined: String = command.replace("\\\n", "").chars().filter(|c| !quote(*c)).collect();
    [
        without_command_paths(command),
        without_command_paths(&open),
        without_command_paths(&joined),
    ]
}

/// Whether a shell line runs a `git push` that can overwrite or delete what is on the remote, wherever the flag
/// sits: `-f` or a short-flag group with `f` or `d`, `--force*`, `--delete`, `--mirror`, `--prune`, or a `+ref` /
/// `:ref` refspec.
pub fn rewrites_remote(command: &str) -> bool {
    command.split(|c: char| c == '\n' || ";&|()`".contains(c)).any(|part| {
        let words: Vec<&str> = part.split_whitespace().collect();
        let Some(at) = words.iter().position(|w| w.rsplit('/').next() == Some("git")) else {
            return false;
        };
        let mut rest = words[at + 1..].iter();
        // git's own options before the subcommand; -C and -c take a value
        let push = loop {
            match rest.next() {
                Some(&("-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace")) => {
                    rest.next();
                }
                Some(w) if w.starts_with('-') => {}
                Some(w) => break *w == "push",
                None => break false,
            }
        };
        push && rest.any(|w| {
            let w = w.trim_matches(|c| c == '"' || c == '\'');
            w.starts_with("--force")
                || ["--delete", "--mirror", "--prune"].contains(&w)
                || (w.starts_with('-') && !w.starts_with("--") && w[1..].contains(['f', 'd']))
                || (w.len() > 1 && (w.starts_with('+') || w.starts_with(':')))
        })
    })
}

/// Whether a Claude permission rule (`Tool`, `Tool(exact)`, `Bash(prefix:*)`, `Edit(~/dir/**)`) covers an action.
/// A `Bash(prefix:*)` rule matches the prefix as a command anywhere in the line (after `;`, `&&`, `|`, `$(`, a
/// newline, or a space: `xargs sudo`), so a chained command cannot slip past it; a match too many only means the
/// action is asked about once more.
pub fn rule_covers(rule: &str, p: &Permission) -> bool {
    let Some((tool, content)) = rule.strip_suffix(')').and_then(|r| r.split_once('(')) else {
        return rule == p.tool;
    };
    if tool != p.tool {
        return false;
    }
    let field = ["command", "file_path", "notebook_path", "path"]
        .iter()
        .find_map(|k| p.input.get(k).and_then(|v| v.as_str()).filter(|v| !v.is_empty()))
        .unwrap_or("");
    if let Some(prefix) = content.strip_suffix(":*") {
        let boundary = |c: Option<char>| c.is_none_or(|c| c.is_whitespace() || ";&|()`$".contains(c));
        return field.match_indices(prefix).any(|(i, _)| {
            boundary(field[..i].chars().next_back()) && boundary(field[i + prefix.len()..].chars().next())
        });
    }
    if let Some(dir) = content.strip_suffix("/**") {
        if field.is_empty() {
            return false;
        }
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
        let home = home.map(PathBuf::from).unwrap_or_default();
        let dir = dir
            .strip_prefix("~/")
            .map_or_else(|| PathBuf::from(dir), |rest| home.join(rest));
        return resolved(Path::new(field)).starts_with(resolved(&dir));
    }
    field == content
}

/// Whether one of the always-ask `rules` (ALWAYS_ASK and the owner's own) covers this action, as
/// `Session::always_asks` decides it: a command named by its path (`/usr/bin/sudo`) counts as its name, and any push
/// that can overwrite or delete what is on the remote asks however it is spelled.
pub fn always_asks(rules: &[String], p: &Permission) -> bool {
    if p.is_question() {
        return false;
    }
    if p.kind == parse::PermissionKind::CodexFileApproval && !p.files.is_empty() {
        return p.files.iter().any(|path| {
            ["Edit", "Write"]
                .iter()
                .any(|tool| always_asks(rules, &workbench::gate::file(tool, path)))
        });
    }
    if p.tool == parse::WORK {
        // Ringo's own tool: the commands in the script, and the files outside its folder. Those inside it checks.
        use workbench::gate::{as_bash, file};
        let change = |path: &String| ["Edit", "Write"].iter().any(|t| always_asks(rules, &file(t, path)));
        return p
            .wants
            .commands
            .iter()
            .any(|c| always_asks(rules, &as_bash(&c.command)))
            || p.wants
                .typing
                .iter()
                .any(|t| t.typed.text().lines().any(|l| always_asks(rules, &as_bash(l))))
            || p.wants.reads.iter().any(|path| always_asks(rules, &file("Read", path)))
            || p.wants.writes.iter().chain(&p.wants.edits).any(change);
    }
    let command = (p.tool == "Bash")
        .then(|| p.input.get("command").and_then(|c| c.as_str()))
        .flatten();
    let readings = command.map(as_a_shell_reads).unwrap_or_default();
    let read_as: Vec<Permission> = readings
        .iter()
        .filter(|other| command.is_some_and(|c| c != other.as_str()))
        .map(|other| {
            let mut q = p.clone();
            q.input["command"] = other.as_str().into();
            q
        })
        .collect();
    rules
        .iter()
        .any(|rule| rule_covers(rule, p) || read_as.iter().any(|q| rule_covers(rule, q)))
        || command.is_some_and(rewrites_remote)
        || readings.iter().any(|c| rewrites_remote(c))
}
