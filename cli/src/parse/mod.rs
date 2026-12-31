//! Agent output parsers, modularized by adapter (`codex`, `claude`, `agy`, `local`, `trace`).
//!
//! Each adapter turns one stdout line into notes for the panel and decides, at the end, whether the
//! turn succeeded. They fail closed: a line that is not JSON, a failed turn, a missing completion record or an
//! empty final reply makes the job fail, never succeed.

mod acp;
mod agy;
mod claude;
mod codex;
mod local;
#[cfg(test)]
mod tests;
mod trace;
mod types;

pub use acp::{
    cancel_lines as acp_cancel, initialize_line as acp_initialize, permission_answer as acp_permission_answer,
};
pub use types::{
    CODEX_LOGIN_ID, FAILED, Note, Permission, PermissionKind, RESUME_GONE, ReasoningScope, STARTED, STEER_ID, StepKind,
    StepMeta, StepStatus, Style, Thought, Tokens, UNFINISHED, sanitize_event_type,
};

use crate::limits::{self, Clock, Limit};
use acp::AcpState;
pub use acp::Agy;
pub use acp::Grok;
pub(crate) use acp::{acp_efforts, acp_models};
use agy::AgyState;
use claude::ClaudeState;
use codex::CodexState;
use ringo_logs::Ran;
use ringo_logs::show::{middle_cut, output_of};
use ringo_safety::secrets::text_without_secrets;
use serde_json::Value;

pub(super) type DefaultEffort = dyn Fn(Option<&str>) -> Option<String> + Send;

/// Polymorphic stream-parsing dialect contract for each [`Style`] (OCP + LSP).
///
/// Encapsulates line framing, event dispatch, leftover flushing, and fail-closed completion
/// validation so [`Parser`] does not scatter `match self.style` switches across its lifecycle.
pub(super) trait StreamDialect: Send + Sync {
    #[cfg_attr(not(test), allow(dead_code))]
    fn style(&self) -> Style;
    fn adapter_label(&self) -> &'static str;
    fn is_plain_text(&self) -> bool {
        false
    }
    fn ignore_non_json_lines(&self) -> bool {
        false
    }
    fn requires_answered_to_settle(&self) -> bool {
        false
    }
    fn parse_event(&self, parser: &mut Parser, event: &Value) -> Vec<Note>;
    fn leftover_notes(&self, _parser: &mut Parser) -> Vec<Note> {
        Vec::new()
    }
    fn validate_finish(&self, completed: u32, reply_empty: bool) -> Result<(), String>;
}

struct CodexDialect;
impl StreamDialect for CodexDialect {
    fn style(&self) -> Style {
        Style::Codex
    }
    fn adapter_label(&self) -> &'static str {
        "codex"
    }
    fn parse_event(&self, parser: &mut Parser, event: &Value) -> Vec<Note> {
        parser.codex(event)
    }
    fn leftover_notes(&self, parser: &mut Parser) -> Vec<Note> {
        if !parser.codex.counted && parser.codex.usage.is_object() {
            vec![parser.codex_tokens()]
        } else {
            Vec::new()
        }
    }
    fn validate_finish(&self, completed: u32, reply_empty: bool) -> Result<(), String> {
        if completed != 1 {
            Err(format!("{completed} turn/completed messages"))
        } else if reply_empty {
            Err("no final reply".into())
        } else {
            Ok(())
        }
    }
}

struct ClaudeDialect;
impl StreamDialect for ClaudeDialect {
    fn style(&self) -> Style {
        Style::Claude
    }
    fn adapter_label(&self) -> &'static str {
        "claude"
    }
    fn requires_answered_to_settle(&self) -> bool {
        true
    }
    fn parse_event(&self, parser: &mut Parser, event: &Value) -> Vec<Note> {
        parser.claude(event)
    }
    fn validate_finish(&self, completed: u32, reply_empty: bool) -> Result<(), String> {
        if completed == 0 {
            Err("no result event".into())
        } else if reply_empty {
            Err("no final reply".into())
        } else {
            Ok(())
        }
    }
}

struct AgyDialect;
impl StreamDialect for AgyDialect {
    fn style(&self) -> Style {
        Style::Agy
    }
    fn adapter_label(&self) -> &'static str {
        "agy"
    }
    fn parse_event(&self, parser: &mut Parser, event: &Value) -> Vec<Note> {
        parser.agy(event)
    }
    fn validate_finish(&self, completed: u32, reply_empty: bool) -> Result<(), String> {
        if completed != 1 {
            Err("no result event".into())
        } else if reply_empty {
            Err("no final reply".into())
        } else {
            Ok(())
        }
    }
}

struct LocalDialect;
impl StreamDialect for LocalDialect {
    fn style(&self) -> Style {
        Style::Local
    }
    fn adapter_label(&self) -> &'static str {
        "local"
    }
    fn parse_event(&self, parser: &mut Parser, event: &Value) -> Vec<Note> {
        parser.local(event)
    }
    fn validate_finish(&self, completed: u32, reply_empty: bool) -> Result<(), String> {
        if completed != 1 {
            Err("no done event".into())
        } else if reply_empty {
            Err("no final reply".into())
        } else {
            Ok(())
        }
    }
}

struct PlainDialect;
impl StreamDialect for PlainDialect {
    fn style(&self) -> Style {
        Style::Plain
    }
    fn adapter_label(&self) -> &'static str {
        "plain"
    }
    fn is_plain_text(&self) -> bool {
        true
    }
    fn parse_event(&self, _parser: &mut Parser, _event: &Value) -> Vec<Note> {
        Vec::new()
    }
    fn validate_finish(&self, _completed: u32, reply_empty: bool) -> Result<(), String> {
        if reply_empty {
            Err("no final reply".into())
        } else {
            Ok(())
        }
    }
}

struct AcpDialect;
impl StreamDialect for AcpDialect {
    fn style(&self) -> Style {
        Style::Acp
    }
    fn adapter_label(&self) -> &'static str {
        "acp"
    }
    fn parse_event(&self, parser: &mut Parser, event: &Value) -> Vec<Note> {
        parser.acp(event)
    }
    fn leftover_notes(&self, parser: &mut Parser) -> Vec<Note> {
        parser.end_thinking().into_iter().collect()
    }
    fn validate_finish(&self, completed: u32, reply_empty: bool) -> Result<(), String> {
        if completed != 1 {
            Err("no stopReason".into())
        } else if reply_empty {
            Err("no final reply".into())
        } else {
            Ok(())
        }
    }
}

struct TraceDialect;
impl StreamDialect for TraceDialect {
    fn style(&self) -> Style {
        Style::Trace
    }
    fn adapter_label(&self) -> &'static str {
        "trace"
    }
    fn ignore_non_json_lines(&self) -> bool {
        true
    }
    fn parse_event(&self, parser: &mut Parser, event: &Value) -> Vec<Note> {
        parser.trace(event)
    }
    fn validate_finish(&self, _completed: u32, _reply_empty: bool) -> Result<(), String> {
        Ok(())
    }
}

static CODEX_DIALECT: CodexDialect = CodexDialect;
static CLAUDE_DIALECT: ClaudeDialect = ClaudeDialect;
static AGY_DIALECT: AgyDialect = AgyDialect;
static LOCAL_DIALECT: LocalDialect = LocalDialect;
static PLAIN_DIALECT: PlainDialect = PlainDialect;
static TRACE_DIALECT: TraceDialect = TraceDialect;
static ACP_DIALECT: AcpDialect = AcpDialect;

impl Style {
    pub const ALL: [Style; 7] = [
        Style::Codex,
        Style::Claude,
        Style::Agy,
        Style::Local,
        Style::Plain,
        Style::Trace,
        Style::Acp,
    ];

    pub(super) fn dialect(self) -> &'static dyn StreamDialect {
        match self {
            Style::Codex => &CODEX_DIALECT,
            Style::Claude => &CLAUDE_DIALECT,
            Style::Agy => &AGY_DIALECT,
            Style::Local => &LOCAL_DIALECT,
            Style::Plain => &PLAIN_DIALECT,
            Style::Trace => &TRACE_DIALECT,
            Style::Acp => &ACP_DIALECT,
        }
    }
}

/// What a missing field reads as: borrowed, so no event payload is copied just to be read.
pub(super) static NULL: Value = Value::Null;

pub(super) const PREVIEW: usize = 8;
pub(super) const NEW_FILE_PREVIEW: usize = 4;

pub struct Parser {
    pub(crate) capture_commands: bool,
    /// Tell each command in full with what it printed, before its step.
    pub(crate) show_output: bool,
    /// The program waits for the owner's answers on its stdin, though its kind has no such way by itself.
    pub(crate) asks: bool,
    style: Style,
    line_number: usize,
    pub(super) reply: String,
    pub(super) failure: Option<String>,
    pub(super) completed: u32,
    pub(super) subagents: Vec<String>,
    refused: bool,
    pub(super) writes: Vec<String>,
    pub(super) steered: usize,
    pub(super) clock: Clock,
    pub(super) limit: Option<Limit>,
    pub(super) lost_seen: bool,
    pub(super) resumed: bool,
    /// The reasoning text shown so far in the current thinking block (capped at `THOUGHT_CAP` bytes).
    pub(super) thought: String,
    thought_truncated: bool,
    /// The current thinking block: when it began, and about how many tokens it has spent so far (0: not told).
    pub(super) thinking: Option<(std::time::Instant, u64)>,
    /// Per-adapter encapsulated state.
    codex: CodexState,
    claude: ClaudeState,
    agy: AgyState,
    acp: AcpState,
    /// The turn bills an API key (`/billing`), and fails if the agent says that it uses the plan. Without this it is the
    /// other way round.
    /// The key this turn is to bill, as Claude Code names where it is from; none on the plan.
    bills_key: Option<&'static str>,
}

pub(super) fn u(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

pub(super) fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// The version in a Codex `userAgent` ("codex_cli_rs/0.170.0 (Ubuntu 22.04; x86_64) ..."): what follows the first slash
/// up to the next space, when it starts with a digit.
pub(super) fn version_of(user_agent: &str) -> Option<String> {
    let after = user_agent.split_once('/')?.1;
    let word: String = after.chars().take_while(|c| !c.is_whitespace()).collect();
    word.starts_with(|c: char| c.is_ascii_digit()).then_some(word)
}

/// A count as the shell says it: 950, 12.3k, 1.25M. A k count that would itself round to 1000.0k (999,950 and up)
/// reads as M instead, so nothing just under a million shows as 1000.0k.
pub fn fmt_tokens(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..999_950 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.2}M", n as f64 / 1e6),
    }
}

/// The first line of text, at most `n` characters.
pub fn short(text: &str, n: usize) -> String {
    let line = text.trim().lines().next().unwrap_or("");
    if line.chars().count() > n {
        format!("{}…", line.chars().take(n.saturating_sub(1)).collect::<String>())
    } else {
        line.to_string()
    }
}

/// The line of a program's stderr that says what went wrong: the last one that is not blank and not a stack frame or
/// a runtime's footer.
pub fn stderr_gist(text: &str) -> Option<String> {
    let noise = |l: &str| {
        l.starts_with("at ")
            || l.starts_with("File \"")
            || l.starts_with("Traceback (")
            || l.starts_with("Node.js v")
            || l.starts_with("note: run with `RUST_BACKTRACE")
            || l.starts_with("(Use `node --trace")
            || l.starts_with("note: Some details are omitted")
            || l.chars().all(|c| matches!(c, '^' | '~' | ' '))
    };
    let frame = |l: &str| {
        l.split_once(": ")
            .is_some_and(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    let mut trace = false;
    let mut kept: Vec<&str> = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if line == "stack backtrace:" {
            trace = true;
        } else if !(trace && (frame(line) || line.starts_with("at "))) {
            trace = false;
            kept.push(line);
        }
    }
    kept.into_iter().rev().find(|l| !noise(l)).map(str::to_string)
}

/// How much reasoning text a block keeps: enough for every headline of a long Codex summary.
const THOUGHT_CAP: usize = 16_384;

/// A line of reasoning text without its markdown marks and extra spaces.
fn clean_line(raw: &str) -> String {
    raw.trim()
        .trim_start_matches(['#', '*', '-', '•', '>', '`', ' '])
        .trim_end_matches(['*', '`', ' '])
        .replace("**", "")
        .replace('`', "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The headlines in reasoning text: lines that are wholly bold (`**Planning the fix**`, how Codex's summaries and
/// Claude's open each step) or a markdown heading.
fn headlines(buf: &str) -> Vec<String> {
    buf.lines()
        .map(str::trim)
        .filter(|l| {
            (l.len() > 4 && l.starts_with("**") && l.ends_with("**") && !l[2..l.len() - 2].contains("**")) || {
                let hashes = l.bytes().take_while(|&b| b == b'#').count();
                (1..=6).contains(&hashes) && matches!(l.as_bytes().get(hashes), Some(b' ' | b'\t'))
            }
        })
        .map(clean_line)
        .filter(|l| !l.is_empty())
        .collect()
}

/// Round a duration to whole seconds for the transcript.
pub fn rounded_secs(duration: std::time::Duration) -> u64 {
    duration
        .as_secs()
        .saturating_add(u64::from(duration.subsec_millis() >= 500))
}

/// A duration in whole seconds as a person says it: 12s, 1m 05s.
pub fn fmt_secs(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        _ => format!("{}m {:02}s", secs / 60, secs % 60),
    }
}

/// The turn's activity while it reasons: its latest headline (else its latest line) and the tokens spent so far.
pub(super) fn format_thinking(buf: &str, tokens: u64) -> String {
    let latest = headlines(buf)
        .pop()
        .or_else(|| buf.lines().rev().map(clean_line).find(|l| !l.is_empty()));
    let mut line = "thinking".to_string();
    if let Some(what) = latest {
        line += &format!(" · {}", short(&what, 72));
    }
    if tokens > 0 {
        line += &format!(" · ~{} tokens", fmt_tokens(tokens));
    }
    line
}

impl Parser {
    /// A thinking block began: the turn's activity says so, and the block is timed from now.
    pub(super) fn begin_thinking(&mut self) -> Note {
        self.thought.clear();
        self.thought_truncated = false;
        self.thinking = Some((self.clock.mono, 0));
        Note::Activity {
            node: None,
            text: "thinking".into(),
        }
    }

    /// More reasoning text, or a newer token estimate, for the open block: the turn's activity follows it.
    pub(super) fn more_thinking(&mut self, text: &str, tokens: Option<u64>) -> Note {
        self.append_thinking(text);
        let spent = match (self.thinking.as_mut(), tokens) {
            (Some((_, n)), Some(t)) => {
                *n = (*n).max(t);
                *n
            }
            (Some((_, n)), None) => *n,
            (None, t) => t.unwrap_or(0),
        };
        Note::Activity {
            node: None,
            text: format_thinking(&self.thought, spent),
        }
    }

    /// Append as much text as fits without splitting a UTF-8 character.
    pub(super) fn append_thinking(&mut self, text: &str) {
        if self.thought_truncated {
            return;
        }
        let mut end = text.len().min(THOUGHT_CAP - self.thought.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        self.thought.push_str(&text[..end]);
        self.thought_truncated = end < text.len();
    }

    /// The open thinking block ended: what it came to, for the transcript. Nothing when no block is open.
    pub(super) fn end_thinking(&mut self) -> Option<Note> {
        let (began, tokens) = self.thinking.take()?;
        let summary = match headlines(&self.thought) {
            h if h.is_empty() => self
                .thought
                .lines()
                .rev()
                .map(clean_line)
                .find(|l| !l.is_empty())
                .map(|l| short(&l, 120))
                .unwrap_or_default(),
            h => h.join(" → "),
        };
        self.thought.clear();
        self.thought_truncated = false;
        Some(Note::Thought(Thought {
            duration: self.clock.mono.saturating_duration_since(began),
            tokens,
            summary,
        }))
    }
}

/// What a tool call came to, for its line: an error's first line; how much a search or a read found.
fn result_text(result: &Value) -> String {
    match result.get("content") {
        Some(Value::String(t)) => t.clone(),
        Some(Value::Array(parts)) => parts.iter().map(|p| s(p, "text")).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

/// A command and what it printed, without what looks like a secret and cut in the middle when it is long.
pub(super) fn printed(command: &str, output: String) -> Note {
    const MOST: usize = 32_000;
    let command = command.to_string();
    let how = String::new();
    let shown = text_without_secrets(&command);
    let output = output_of(
        &Ran { command, how, output },
        crate::workbench::sight::home().as_deref(),
    );
    Note::Printed(
        format!("$ {}\n{}", shown.trim(), middle_cut(&output, MOST))
            .trim_end()
            .to_string(),
    )
}

pub(super) fn outcome(tool: &str, result: &Value, ok: bool) -> String {
    let text = result_text(result);
    let text = text.replace("<tool_use_error>", "").replace("</tool_use_error>", "");
    let (first, n) = (text.trim().lines().next().unwrap_or(""), text.trim().lines().count());
    let lines = |what: &str| format!(" · {n} {what}{}", if n == 1 { "" } else { "s" });
    match tool {
        _ if !ok => format!(" · {}", short(&text, 120)),
        "Grep" | "Glob" if first.starts_with("Found ") || first.starts_with("No ") => {
            match first.split_once(" limit: ") {
                Some((found, limit)) => format!(" · {found} (limit {})", limit.split(',').next().unwrap_or(limit)),
                None => format!(" · {}", short(first, 60)),
            }
        }
        "Grep" => lines("line"),
        "Glob" => lines("file"),
        "Read"
            if result
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|p| p.iter().any(|p| s(p, "type") == "image")) =>
        {
            " · image".into()
        }
        "Read" => lines("line"),
        _ => String::new(),
    }
}

pub(super) fn base_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// The name Claude gives Ringo's own file tool (`ringo do --mcp`).
pub(super) const WORK: &str = "mcp__ringo_work__do";

/// A call to Ringo's own tool as the owner decides about it. `root` is the folder it works in; the parser does not know
/// it and gives none, and `Session` looks at the call again with it, and with the tool's folder, `state`.
pub(crate) fn work_permission(
    id: String,
    input: &Value,
    root: &std::path::Path,
    state: Option<&std::path::Path>,
) -> Permission {
    let wants = crate::workbench::gate::wants(input, root, state);
    Permission {
        id,
        tool: WORK.into(),
        input: input.clone(),
        what: match wants.is_empty() {
            true => format!("do {}", crate::workbench::gate::steps_of(input)),
            false => wants.said(),
        },
        rule: wants.rules().join(", "),
        wants: Box::new(wants),
        ..Default::default()
    }
}

impl Permission {
    /// What the job is doing while the owner is asked. Of a call to Ringo's own tool it is not known yet whether they
    /// will be.
    pub(super) fn waits(&self) -> Option<Note> {
        (self.tool != WORK).then(|| self.waiting())
    }

    fn waiting(&self) -> Note {
        Note::Activity {
            node: None,
            text: self.waits_for(),
        }
    }

    /// Has the owner decide about what this call to Ringo's own tool changes in the folder it works in, `root`, too.
    pub(crate) fn with_edits(&mut self, root: &std::path::Path, state: Option<&std::path::Path>) {
        use crate::workbench::gate;
        let besides = self.wants.said();
        self.wants.edits = gate::edits(&self.input, root, state);
        if self.wants.edits.is_empty() {
            return;
        }
        // what changes is in the lines of the call
        let steps = gate::steps_of(&self.input);
        self.what = match besides.is_empty() {
            true => steps,
            false => format!("{besides}\n\n{steps}"),
        };
        self.rule = self.wants.rules().join(", ");
    }

    pub(crate) fn waits_for(&self) -> String {
        format!("waiting for you: {}", short(&self.what, 60))
    }
}

/// What a call to Ringo's own file tool did, read from the headings of its reply (`workbench`), one step a line.
pub(super) fn work_notes(result: &Value) -> Vec<Note> {
    let text = match result.get("content") {
        Some(Value::String(t)) => t.clone(),
        Some(Value::Array(parts)) => parts.iter().map(|p| s(p, "text")).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    };
    let mut notes = Vec::new();
    for line in text.lines() {
        if let Some(why) = line.strip_prefix("!! ") {
            notes.push(Note::Step(format!("{FAILED}{}", short(why, 160))));
            continue;
        }
        let Some(head) = line.strip_prefix("== ") else { continue };
        let (word, rest) = head.split_once(' ').unwrap_or((head, ""));
        let path = rest.rsplit_once(" +").map_or(rest, |(path, _)| path).to_string();
        match word {
            "edited" | "wrote" => {
                let count = rest
                    .rsplit_once(" +")
                    .map_or(String::new(), |(_, n)| format!(" · +{}", n.replace('-', "−")));
                let verb = if word == "edited" { "Edit" } else { "Write" };
                notes.push(Note::Touched(path.clone()));
                notes.push(Note::Step(format!("{verb} {path}{count}")));
            }
            "deleted" | "undid" => {
                notes.push(Note::Touched(path.clone()));
                notes.push(Note::Step(format!(
                    "{} {path}",
                    if word == "undid" { "Undo" } else { "Delete" }
                )));
            }
            "typed" | "pressed" => {
                let mark = if head.contains(" · not all of it got there") {
                    FAILED
                } else {
                    ""
                };
                notes.push(Note::Ran);
                notes.push(Note::Step(format!("{mark}{}", short(head, 300))));
            }
            "run" | "run!" | "start" | "start!" | "term" | "term!"
                if !rest.contains(" · exit ") && rest.contains("as @") =>
            {
                notes.push(Note::Ran);
                notes.push(Note::Step(format!("$ {}", short(rest, 300))));
            }
            "run" | "run!" | "start" | "start!" | "term" | "term!" => {
                let mark = if rest.contains(" · exit 0,") { "" } else { FAILED };
                let what = rest
                    .split_once(", ")
                    .filter(|(w, _)| w.contains(" · "))
                    .map_or(rest, |(what, _)| what);
                notes.push(Note::Ran);
                notes.push(Note::Step(format!("{mark}$ {}", short(what, 300))));
            }
            "find" | "refs" | "diff" | "diff:" => notes.push(Note::Looked {
                kind: "search",
                text: short(head, 120),
            }),
            "new" | "changed" | "changed," => {} // the files `diff` lists
            "stopped" => notes.push(Note::Step(format!("Stop {}", short(rest, 300)))),
            // a command in the background; of a helper Ringo itself says how it goes
            _ if word.starts_with('@') && rest.contains(" · ") => {
                if !["agent ", "agent! "].iter().any(|a| rest.starts_with(a)) {
                    notes.push(Note::Ran);
                    notes.push(Note::Step(format!("{word} {}", short(rest, 300))));
                }
            }
            _ => {
                // `== src/a.rs:3-9 name`, `== src/a.rs 40 lines`, `== src/ 4 files`
                let file = word
                    .rsplit_once(':')
                    .filter(|(_, n)| n.starts_with(|c: char| c.is_ascii_digit()));
                let file = file.map_or(word, |(file, _)| file);
                if !file.ends_with('/') && !file.starts_with('@') {
                    notes.push(Note::Read(file.to_string()));
                }
                notes.push(Note::Looked {
                    kind: "read",
                    text: format!("read {}", short(word, 120)),
                });
            }
        }
    }
    notes
}

/// The kind of looking a tool does, for a step the shell counts instead of showing (`Note::Looked`).
pub(super) fn looked(tool: &str) -> Option<&'static str> {
    match tool {
        "Read" | "NotebookRead" => Some("read"),
        "Grep" | "Glob" | "ToolSearch" => Some("search"),
        "LS" => Some("list"),
        _ => None,
    }
}

pub(super) fn preview(rows: &[(char, String)], limit: usize) -> String {
    let shown = &rows[..rows.len().min(limit)];
    let indent = shown
        .iter()
        .filter(|(_, l)| !l.trim().is_empty())
        .map(|(_, l)| l.len() - l.trim_start().len())
        .min()
        .unwrap_or(0);
    let mut out: String = shown
        .iter()
        .map(|(sign, l)| format!("\n{sign} {}", l.get(indent..).unwrap_or(l.trim_start())))
        .collect();
    if rows.len() > limit {
        out += &format!(
            "\n… {} more line{}",
            rows.len() - limit,
            if rows.len() - limit == 1 { "" } else { "s" }
        );
    }
    out
}

pub(super) fn edit_rows(old: &str, new: &str) -> Vec<(char, String)> {
    let (o, n): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let head = o.iter().zip(&n).take_while(|(a, b)| a == b).count();
    let tail = o[head..]
        .iter()
        .rev()
        .zip(n[head..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    o[head..o.len() - tail]
        .iter()
        .map(|l| ('-', l.to_string()))
        .chain(n[head..n.len() - tail].iter().map(|l| ('+', l.to_string())))
        .collect()
}

pub(super) fn diff_rows(diff: &str) -> Vec<(char, String)> {
    let mut in_hunk = false;
    diff.lines()
        .filter_map(|l| {
            in_hunk |= l.starts_with("@@");
            match l.as_bytes().first() {
                _ if !in_hunk && (l.starts_with("+++") || l.starts_with("---")) => None,
                Some(b'+') => Some(('+', l[1..].to_string())),
                Some(b'-') => Some(('-', l[1..].to_string())),
                _ => None,
            }
        })
        .collect()
}

pub(super) fn edit_step(file: &str, rows: &[(char, String)]) -> (String, String) {
    if rows.is_empty() {
        return (format!("Edit {file}"), String::new());
    }
    let added = rows.iter().filter(|(sign, _)| *sign == '+').count();
    (
        format!("Edit {file} · +{added} −{}", rows.len() - added),
        preview(rows, PREVIEW),
    )
}

pub(super) fn bare_command(command: &str) -> &str {
    let inner = [
        "/bin/zsh -lc ",
        "/bin/bash -lc ",
        "/bin/sh -c ",
        "bash -lc ",
        "zsh -lc ",
    ]
    .iter()
    .find_map(|shell| command.strip_prefix(shell))
    .unwrap_or(command);
    match (inner.strip_prefix('\''), inner.strip_suffix('\'')) {
        (Some(_), Some(_)) if inner.len() >= 2 => &inner[1..inner.len() - 1],
        _ => inner,
    }
}

impl Parser {
    /// A warm Claude process can emit `init` once for several turns, each with its own parser.
    pub(crate) fn swap_claude_model(&mut self, model: &mut String) {
        std::mem::swap(&mut self.claude.model, model);
    }

    pub(super) fn refused(&mut self, output: &Value) -> Option<Note> {
        let output = output.to_string();
        if self.refused || !output.contains("Operation not permitted") {
            return None;
        }
        self.refused = true;
        let what = match output.contains(crate::workbench::WALLED) {
            true => {
                "something was refused there (Operation not permitted), by Ringo's sandbox or, for a read, by \
                 macOS's privacy protection: what it could not read may still be there"
            }
            false => {
                "a read there was refused (Operation not permitted, macOS's privacy protection on a Mac): what \
                 it could not read may still be there"
            }
        };
        Some(Note::Log(what.into()))
    }

    pub fn new(style: Style) -> Parser {
        Parser {
            capture_commands: false,
            show_output: false,
            asks: false,
            style,
            line_number: 0,
            reply: String::new(),
            failure: None,
            completed: 0,
            subagents: Vec::new(),
            refused: false,
            writes: Vec::new(),
            steered: 0,
            clock: Clock::now(),
            limit: None,
            lost_seen: false,
            resumed: false,
            thought: String::new(),
            thought_truncated: false,
            thinking: None,
            codex: CodexState::default(),
            claude: ClaudeState::default(),
            agy: AgyState::default(),
            acp: AcpState::default(),
            bills_key: None,
        }
    }

    /// ACP: the folder, the prompt, the MCP servers for this turn, and a session to resume when there is one.
    pub fn with_acp(
        mut self,
        cwd: String,
        prompt: String,
        mcp_servers: serde_json::Value,
        resume: Option<String>,
    ) -> Parser {
        self.acp = AcpState::start(cwd, prompt, mcp_servers, resume);
        self
    }

    /// The same turn of Antigravity's.
    pub fn with_agy(mut self, agy: Option<Agy>) -> Parser {
        self.acp.agy = agy;
        self
    }

    /// The same turn of Grok Build's.
    pub fn with_grok(mut self, grok: Option<Grok>) -> Parser {
        self.acp.grok = grok;
        self
    }

    /// The same turn on the model the owner chose.
    pub fn on_model(mut self, model: Option<String>) -> Parser {
        self.acp.model = model;
        self
    }

    /// Has a command that an ACP agent ran without a question said.
    pub fn telling_unasked(mut self, tells: bool) -> Parser {
        self.acp.tells_unasked = tells;
        self
    }

    /// The API key this turn is to bill and not the plan (`billing::Key::claude_source`).
    pub fn billing_key(mut self, key: Option<&'static str>) -> Parser {
        self.bills_key = key;
        self
    }

    /// A Codex parser that sends `turn` (a turn/start request without its threadId) once the thread is known.
    pub fn with_turn(mut self, turn: Value) -> Parser {
        self.codex.turn = Some(turn);
        self.codex.sends_turn = true;
        self
    }

    /// Codex: since when it has been reporting `willRetry` errors with no progress between them, and the last of them.
    pub fn retry_state(&self) -> Option<(std::time::Instant, String)> {
        self.codex.retrying.map(|since| (since, self.codex.retry_last.clone()))
    }

    /// Codex: the effort to send in the turn/start when the request has none, given the thread's model.
    pub fn with_effort_default(mut self, default: impl Fn(Option<&str>) -> Option<String> + Send + 'static) -> Parser {
        self.codex.effort_default = Some(Box::new(default));
        self
    }

    /// Codex: allow serving `item/tool/requestUserInput` when the CLI schema version is known and this turn permits it.
    pub fn with_questions(mut self, enabled: bool) -> Parser {
        self.codex.questions_enabled = enabled;
        self
    }

    /// Codex: allow serving `item/commandExecution/requestApproval` and `item/fileChange/requestApproval`.
    pub fn with_codex_approvals(mut self, enabled: bool) -> Parser {
        self.codex.approvals_enabled = enabled;
        self
    }

    /// Says the turn resumes a saved conversation, which is what "No conversation found" can be about.
    pub fn resuming(mut self, resumed: bool) -> Parser {
        self.resumed = resumed;
        self
    }

    /// A resumed turn's result frame said the saved conversation is gone, error or not.
    pub fn lost_session_seen(&self) -> bool {
        self.lost_seen
    }

    pub fn was_resumed(&self) -> bool {
        self.resumed
    }

    pub fn style(&self) -> Style {
        self.style
    }

    /// What the agent must be sent now, one JSON message a line.
    pub fn take_writes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.writes)
    }

    /// The final reply text so far.
    pub fn reply(&self) -> &str {
        &self.reply
    }

    /// Whether the turn's completion record has arrived.
    pub fn completed(&self) -> bool {
        self.completed > 0
    }

    /// Whether the turn is over with all `sent` of the owner's lines for it taken in, so its stdin may close.
    pub fn settled(&self, sent: usize) -> bool {
        self.completed()
            && self.steered >= sent
            && (!self.style.dialect().requires_answered_to_settle() || self.claude.answered)
    }

    /// How many of the owner's lines for the running turn it has taken in (or, Codex, answered).
    pub fn taken(&self) -> usize {
        self.steered
    }

    pub fn line(&mut self, line: &str) -> Vec<Note> {
        self.line_at(line, Clock::now())
    }

    pub fn line_at(&mut self, line: &str, clock: Clock) -> Vec<Note> {
        self.clock = clock;
        self.line_number += 1;
        if line.trim().is_empty() {
            return Vec::new();
        }
        let dialect = self.style.dialect();
        if dialect.is_plain_text() {
            self.reply.push_str(line);
            self.reply.push('\n');
            return vec![
                Note::Log(line.to_string()),
                Note::Activity {
                    node: None,
                    text: "writing".into(),
                },
            ];
        }
        let event: Value = match serde_json::from_str(line) {
            Ok(v @ Value::Object(_)) => v,
            _ if dialect.ignore_non_json_lines() => return Vec::new(),
            _ => {
                const PREVIEW_CHARS: usize = 96;
                let mut chars = line.chars();
                let preview: String = chars
                    .by_ref()
                    .take(PREVIEW_CHARS)
                    .flat_map(char::escape_default)
                    .collect();
                let suffix = if chars.next().is_some() { "…" } else { "" };
                return self.fail(format!(
                    "{} line {} is not a JSON event: \"{preview}{suffix}\"",
                    dialect.adapter_label(),
                    self.line_number
                ));
            }
        };
        dialect.parse_event(self, &event)
    }

    pub fn failed_explicitly(&self) -> bool {
        self.failure.is_some()
    }

    pub fn violation(&mut self, reason: String) -> Vec<Note> {
        self.fail(reason)
    }

    pub(super) fn fail(&mut self, reason: String) -> Vec<Note> {
        self.failure.get_or_insert(reason.clone());
        vec![Note::Fail(reason)]
    }

    pub(super) fn limit_hit(&mut self, limit: Limit) -> Vec<Note> {
        let limit = match &self.limit {
            Some(before) => before.refined_by(limit),
            None => limit,
        };
        self.limit = Some(limit.clone());
        let reason = format!(
            "{}: {}",
            limit.agent,
            limit.describe_at(self.clock.unix, limits::local_offset(self.clock.unix))
        );
        let mut notes = vec![Note::Limit(limit)];
        notes.extend(self.fail(reason));
        notes
    }

    /// What the stream left unsaid when it ended: a Codex turn that failed or was stopped before turn/completed still
    /// used what its last usage update says.
    pub fn leftover(&mut self, at: Clock) -> Vec<Note> {
        self.clock = at;
        let mut notes = Vec::new();
        notes.extend(self.end_thinking());
        notes.extend(self.style.dialect().leftover_notes(self));
        notes
    }

    /// Ok when the turn completed with a reply; the reason otherwise.
    pub fn finish(&self) -> Result<(), String> {
        if let Some(reason) = &self.failure {
            return Err(reason.clone());
        }
        self.style
            .dialect()
            .validate_finish(self.completed, self.reply.trim().is_empty())
    }
}

/// `ringo canary-parse claude|codex|agy`: runs a vendor CLI's raw stdout through the same parser a real turn uses
/// and reports what the vendor canary needs: how many lines it read, each unrecognized event type
/// ([`Note::UnknownEvent`], sanitized, never payloads) with its count, the reply, and whether the turn
/// counted as finished ([`Parser::finish`]). `None` for a style the canary does not probe.
pub fn canary_report(style_name: &str, input: impl std::io::BufRead) -> Option<Value> {
    let style = match style_name {
        "claude" => Style::Claude,
        "codex" => Style::Codex,
        "agy" => Style::Agy,
        _ => return None,
    };
    let mut parser = Parser::new(style);
    let mut lines = 0u64;
    let mut unknown: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
    for line in input.lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        lines += 1;
        for note in parser.line(&line) {
            if let Note::UnknownEvent(kind) = note {
                *unknown.entry(kind).or_default() += 1;
            }
        }
    }
    let finished = parser.finish();
    Some(serde_json::json!({
        "agent": style_name,
        "lines": lines,
        "unknown_events": unknown,
        "finished": finished.is_ok(),
        "error": finished.err(),
        "reply": parser.reply().chars().take(200).collect::<String>(),
    }))
}

/// Whether text says a resumed Claude conversation is gone from its store.
pub fn mentions_lost_session(text: &str) -> bool {
    text.contains(RESUME_GONE)
}

/// Whether an error message from a resumed turn indicates the provider's saved session can no longer
/// be continued and must be reset to start fresh from Ringo's record.
pub fn is_unresumable_session_error(text: &str) -> bool {
    if mentions_lost_session(text) {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("prompt is too long")
        || lower.contains("context_length_exceeded")
        || lower.contains("maximum context length")
        || lower.contains("input is too long")
        || lower.contains("exceeds the context window")
        || lower.contains("request too large")
    {
        return true;
    }
    if lower.contains("unexpected `tool_use_id`")
        || lower.contains("unexpected tool_use_id")
        || lower.contains("`tool_use` ids were found without `tool_result`")
        || lower.contains("tool_use ids were found without tool_result")
        || (lower.contains("tool_use_id") && lower.contains("without a corresponding"))
        || lower.contains("each `tool_use` block must have a corresponding `tool_result`")
    {
        return true;
    }
    if lower.contains("thread/resume failed") || lower.contains("no rollout") {
        return true;
    }
    false
}

#[cfg(test)]
mod thinking_edge_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn headlines_require_atx_heading_whitespace_and_depth() {
        let buf = "\
#150 is failing
#tag without space
\x23\x0cform feed is not a heading separator
####### seven hashes
# First heading
###### Sixth heading
**Bold step**
";
        assert_eq!(headlines(buf), vec!["First heading", "Sixth heading", "Bold step"]);
    }

    #[test]
    fn leftover_flushes_open_thinking_block_once() {
        let t0 = Instant::now();
        let mut p = Parser::new(Style::Claude);
        p.clock = Clock { mono: t0, unix: 1_000 };
        let _ = p.begin_thinking();
        p.clock = Clock {
            mono: t0 + Duration::from_secs(4),
            unix: 1_004,
        };
        let _ = p.more_thinking("**Inspecting parser**\nchecking leftover", Some(250));

        let notes = p.leftover(p.clock);
        assert_eq!(
            notes,
            vec![Note::Thought(Thought {
                duration: Duration::from_secs(4),
                tokens: 250,
                summary: "Inspecting parser".into(),
            })]
        );
        assert!(p.leftover(p.clock).is_empty(), "flushed once");
    }

    #[test]
    fn end_thinking_resets_truncation_state_for_implicit_followup_block() {
        let t0 = Instant::now();
        let mut p = Parser::new(Style::Claude);
        p.clock = Clock { mono: t0, unix: 1_000 };
        let _ = p.begin_thinking();
        let _ = p.more_thinking(&"x".repeat(THOUGHT_CAP + 64), Some(100));
        assert!(p.thought_truncated);

        p.clock = Clock {
            mono: t0 + Duration::from_secs(2),
            unix: 1_002,
        };
        assert!(p.end_thinking().is_some());
        assert!(!p.thought_truncated, "end_thinking must clear thought_truncated");

        // A follow-up more_thinking() call before the next begin_thinking() must not drop text.
        let note = p.more_thinking("**Recovered summary**\nsecond block", Some(50));
        assert_eq!(
            note,
            Note::Activity {
                node: None,
                text: "thinking · Recovered summary · ~50 tokens".into(),
            }
        );
    }

    #[test]
    fn lsp_all_stream_dialects_satisfy_contract() {
        let mut labels = std::collections::BTreeSet::new();
        for style in Style::ALL {
            let dialect = style.dialect();
            assert_eq!(dialect.style(), style);
            assert!(!dialect.adapter_label().is_empty());
            assert!(labels.insert(dialect.adapter_label()), "duplicate dialect label");

            // Fresh parser handles blank lines and leftover without panicking.
            let mut p = Parser::new(style);
            assert!(p.line("").is_empty());
            assert!(p.leftover(Clock::now()).is_empty());

            // Fail-closed contract: every non-Trace dialect rejects an empty, uncompleted stream.
            if style != Style::Trace {
                assert!(p.finish().is_err(), "{style:?} must fail closed when empty");
            } else {
                assert!(p.finish().is_ok());
            }
        }
    }
}
