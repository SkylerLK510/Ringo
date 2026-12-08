//! Agent output parsers. Each turns one stdout line into notes for the panel and decides, at the end, whether the
//! turn succeeded. They fail closed: a line that is not JSON, a failed turn, a missing completion record or an
//! empty final reply makes the job fail, never succeed.

use crate::limits::{self, Clock, Limit, LimitKind};
use serde_json::Value;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Tokens {
    pub input: u64,
    pub cache_write: u64,
    pub cache_read: u64,
    pub output: u64,
}

impl Tokens {
    pub fn total(&self) -> u64 {
        self.input + self.cache_write + self.cache_read + self.output
    }
    pub fn add(&mut self, other: Tokens) {
        self.input += other.input;
        self.cache_write += other.cache_write;
        self.cache_read += other.cache_read;
        self.output += other.output;
    }
    /// What was added since `before`, a total the same conversation reported earlier.
    pub fn since(self, before: Tokens) -> Tokens {
        Tokens {
            input: self.input.saturating_sub(before.input),
            cache_write: self.cache_write.saturating_sub(before.cache_write),
            cache_read: self.cache_read.saturating_sub(before.cache_read),
            output: self.output.saturating_sub(before.output),
        }
    }
}

/// An agent asking before it acts (Claude's `can_use_tool` control request; verified with Claude Code 2.1.316).
#[derive(Debug, Clone, PartialEq)]
pub struct Permission {
    /// The id the answer must carry.
    pub id: String,
    pub tool: String,
    /// The tool's input exactly as sent: an allow answer returns it unchanged.
    pub input: Value,
    /// What it wants to do, for the prompt: the command, the file, the address, or the connector tool and input.
    pub what: String,
    /// The permission rule an "allow for this session" answer adds, as Claude writes rules: `Bash(git status)`, a
    /// tool name.
    pub rule: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Note {
    /// The id that resumes this conversation.
    Session(String),
    /// What the agent (node None) or one of its subagents is doing now.
    Activity {
        node: Option<String>,
        text: String,
    },
    /// A line for the job's log, shown as it is.
    Log(String),
    /// The agent's own words: its reply, as markdown.
    /// A piece of the reply as it is written (Claude's text deltas, agy's); the whole Reply replaces them.
    Partial(String),
    Reply(String),
    /// A step the agent took (a tool call or a command) and, once known, what came of it. An edit's step carries its
    /// changed lines after the first line, each starting with `-` or `+` (see `preview`).
    Step(String),
    /// A step that only looked (read a file, searched, listed a folder) and went through: the shell counts these
    /// instead of giving each a line. `kind` is read, search or list; `text` is the step as a log line.
    Looked {
        kind: &'static str,
        text: String,
    },
    Subagent {
        id: String,
        label: String,
    },
    SubagentEnd {
        id: String,
        ok: bool,
    },
    Tokens(Tokens),
    /// The conversation's running total where a turn's own count is not reported (Claude Code before 2.1.316 on a
    /// resumed session): the job counts what it adds to the total before it.
    TokensSoFar(Tokens),
    /// The model the agent says it runs, for the usage record.
    Model(String),
    /// The version of the agent's own CLI, read for free from what it already sends (Codex's `initialize` answer,
    /// Claude's `system/init`), for the usage record: a CLI upgrade that adds tools shows up as a rise in the fixed
    /// base of the rows that name it.
    CliVersion(String),
    /// A finished model call that reported no token count (a Ringo pipeline's): unknown, not zero.
    Uncounted,
    /// What a running turn has used so far, as its messages report it (Claude): shown until the turn's own count
    /// (`Tokens`) arrives, and kept if it never does (a stopped turn).
    Live(Tokens),
    /// How much of the model's window the conversation fills, as its latest call read and wrote it: past
    /// `Session::handoff_at`, the agent's next turn starts fresh from Ringo's record of the conversation.
    Context(u64),
    /// The model's whole context window, as the agent's own CLI reports it (Claude Code's `modelUsage`, Codex's
    /// `modelContextWindow`): what the side panel measures a conversation against.
    Window(u64),
    /// One model call finished (Ringo pipelines report these).
    Call,
    /// One model call's input side: what it read, cached or not; the fixed/carry/growth split.
    CallInput(u64),
    /// The agent is editing this file (as the agent reported it, usually an absolute path).
    Touched(String),
    /// The agent read this file (as the agent reported it, usually an absolute path): the working set of the turn.
    Read(String),
    /// The agent ran a shell command, which may have written files it does not report (see `Session::end_with`).
    Ran,
    /// The agent called one of the owner's connectors (an MCP tool): the conversation's next turn keeps them.
    Connector,
    /// The turn cannot succeed; the runner stops the job.
    Fail(String),
    /// The agent waits for the owner's answer before it acts.
    Permission(Permission),
    /// A control request Ringo does not serve (its id): it is refused at once, so the turn never waits on it.
    Unserved(String),
    /// Codex: the thread and the turn now running, which a `turn/steer` names.
    Turn {
        thread: String,
        turn: String,
    },
    /// Codex refused the owner's nth line for the running turn (it had ended): the line goes next instead.
    Refused(usize),
    /// Claude's `rate_limit_event` (its `rate_limit_info`): how much of the owner's plan is used, for /usage.
    Limits(Value),
    /// Codex's rate-limit snapshot as live `account/rateLimits/updated` notifications have built it so far (only its
    /// own `codex` limit): the job's plan snapshot, which /usage shows when a read of the plan fails.
    CodexLimits(Value),
    /// The turn ran into a limit of the owner's plan or the provider's (see `limits`): the job keeps it, and the
    /// usage record says it. The failure that follows names it plainly.
    Limit(Limit),
    /// Claude's saved conversation is gone ("No conversation found with session ID"): the next turn starts fresh from
    /// Ringo's record instead of resuming it again.
    ResumeLost,
    /// The provider finished compacting the root conversation in place (Claude's `compact_boundary` with no parent
    /// tool use; Codex's completed `contextCompaction` item on this turn's own thread). A subagent's compaction is
    /// never this note: it does not replace the parent conversation. What the provider's summary kept is opaque, so
    /// the session treats owner task state delivered before it as no longer known to be retained (`Session::pump`).
    Compacted,
}

/// What Claude says when the session a turn resumes is not in its store any more (Claude Code 2.1.330).
pub const RESUME_GONE: &str = "No conversation found with session ID";

/// The version in a Codex `userAgent` ("codex_cli_rs/0.170.0 (Ubuntu 22.04; x86_64) ..."): what follows the first slash
/// up to the next space, when it starts with a digit.
fn version_of(user_agent: &str) -> Option<String> {
    let after = user_agent.split_once('/')?.1;
    let word: String = after.chars().take_while(|c| !c.is_whitespace()).collect();
    word.starts_with(|c: char| c.is_ascii_digit()).then_some(word)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    /// `codex app-server` JSON-RPC messages.
    Codex,
    /// `claude -p --output-format stream-json --verbose` events.
    Claude,
    /// `agy --input-format stream-json --output-format stream-json` events.
    Agy,
    /// Plain text: every line is reply text.
    Plain,
    /// A Ringo trace.jsonl, read as it grows.
    Trace,
}

/// The id of the owner's first `turn/steer` request for a running Codex turn; the nth is STEER_ID + n.
pub const STEER_ID: u64 = 100;

pub struct Parser {
    style: Style,
    line_number: usize,
    reply: String,
    failure: Option<String>,
    completed: u32,
    subagents: Vec<String>,
    /// Claude's tool calls waiting for their result (tool_use id, tool, how the call reads, an edit's changed lines):
    /// each is shown once, with what came of it.
    calls: Vec<(String, String, String, String)>,
    /// Claude's usage per API message so far (message id, usage): one message comes as several events, each with its
    /// usage, so each id counts once. The sum is 93% of the turn's own count on a real 452.9k-token turn (a message's
    /// output tokens are reported before it is written).
    seen: Vec<(String, Tokens)>,
    /// Codex: this turn's id once its turn/start is answered. A resumed thread first replays the previous turn's
    /// usage (tagged with that turn's id), which is no model call of this turn.
    /// Claude reported a compaction (`/compact`), whose result may carry no text.
    compacted: bool,
    /// Claude: the session's model (`init`), whose window is the one in the result's `modelUsage`.
    model: String,
    /// agy's model calls' counts so far (`step_update` usage): the running turn's own total, told live.
    total: Tokens,
    /// A step's read was refused (see `refused`), said once a turn.
    refused: bool,
    /// Codex: the turn/start request, sent once the thread's id is known; the thread; its usage so far.
    turn: Option<Value>,
    thread: String,
    usage: Value,
    /// Lines for the agent's stdin, written as soon as they are taken.
    writes: Vec<String>,
    /// Codex: whether the turn's usage has been reported.
    counted: bool,
    /// The owner's lines for the running turn taken in so far (Claude: echoed back after its first message; Codex:
    /// answered, taken or refused), and Claude: whether a result came after the last of them.
    steered: usize,
    answered: bool,
    heard: bool,
    /// Claude: the tool call whose input is being written (tool, characters so far), shown before the call is whole.
    writing: Option<(String, usize)>,
    /// Codex: the turn's id, once its turn/start was answered; its events are the turn's own, another turn's are not.
    turn_id: String,
    /// Codex: initialize answered; this parser sends the turn/start itself (`with_turn`); that request sent; its
    /// answer received (a completion may name the turn first: its id is adopted, and the answer must then agree).
    init: bool,
    sends_turn: bool,
    turn_sent: bool,
    acked: bool,
    /// The time of the line being read, as the caller says it (`line_at`).
    clock: Clock,
    /// Codex: when its `willRetry` errors began with no progress between them (`limits::CODEX_RETRY_STALL`).
    retrying: Option<std::time::Instant>,
    /// Codex: the last `willRetry` error's text, for the stall message.
    retry_last: String,
    /// Codex: its rate-limit snapshot so far, merged from live updates.
    rate_limits: Value,
    /// The limit this turn ran into, as far as it is known.
    limit: Option<Limit>,
    /// Codex: what effort to send when the turn's request names none (given the model the thread answered with):
    /// see `limits::codex_default_effort`.
    effort_default: Option<Box<DefaultEffort>>,
    /// A result frame of a resumed turn carried the lost-session diagnostic (whether or not it marked itself an error).
    lost_seen: bool,
    /// The turn resumed a saved conversation (only then can its store be the thing that is gone).
    resumed: bool,
    /// Live reasoning/thinking text buffered during the current thinking block for the frontend status line.
    thought: String,
}

type DefaultEffort = dyn Fn(Option<&str>) -> Option<String> + Send;

/// What a missing field reads as: borrowed, so no event payload is copied just to be read.
static NULL: Value = Value::Null;

fn u(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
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
/// agy's usage, a model call's or a turn's. `input_tokens` is the uncached input alone, and `cache_read_tokens` comes
/// on top of it: in real agy logs (24 turns, 2026-11-14) one call read 5,518 cached tokens against 5,488 input, and
/// `total_tokens` is always input + output, cache reads left out. (They were taken as part of the input before, so a
/// turn's cache reads past its input were dropped: one turn's 3.6M were counted as 249k.) Thinking is part of
/// `output_tokens`.
fn agy_tokens(usage: &Value) -> Tokens {
    Tokens {
        input: u(usage, "input_tokens"),
        cache_read: u(usage, "cache_read_tokens"),
        cache_write: 0,
        output: u(usage, "output_tokens"),
    }
}

pub fn short(text: &str, n: usize) -> String {
    let line = text.trim().lines().next().unwrap_or("");
    if line.chars().count() > n {
        format!("{}…", line.chars().take(n.saturating_sub(1)).collect::<String>())
    } else {
        line.to_string()
    }
}

/// The line of a program's stderr that says what went wrong: the last one that is not blank and not a stack frame or
/// a runtime's footer. A Node trace puts its error first with `at …` frames under it and its version last; a Python
/// traceback puts the exception last, under its `File …` frames; a Rust panic puts its message above a backtrace note.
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
    // a Rust backtrace (RUST_BACKTRACE set) is its heading, numbered frames and their `at` lines: skipped as a block,
    // so neither a frame nor the footer stands for the panic above it, and a line after it still counts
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

/// Formats a live reasoning/thinking stream buffer into a concise frontend status line
/// (`"thinking"` if empty, otherwise `"thinking · <latest headline/clause>"`).
fn format_thinking(buf: &str) -> String {
    let clean_line = |raw: &str| -> String {
        raw.trim()
            .trim_start_matches(['#', '*', '-', '•', '>', '`', ' '])
            .trim_end_matches(['*', '`', ' '])
            .replace("**", "")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let latest = buf.lines().rev().map(clean_line).find(|l| !l.is_empty());
    match latest {
        Some(line) => format!("thinking · {}", short(&line, 72)),
        None => "thinking".into(),
    }
}

/// How a step's text starts when it failed, and when the turn ended before its result came: the shell marks it, and
/// a job's log reads the same.
pub const FAILED: &str = "✗ ";
pub const UNFINISHED: &str = "◌ ";
/// A step whose start is all its agent reports (an agy tool, a Codex edit): shown without a claim about its outcome.
pub const STARTED: &str = "· ";

/// What a tool call came to, for its line: an error's first line; how much a search or a read found.
fn outcome(tool: &str, result: &Value, ok: bool) -> String {
    let text = match result.get("content") {
        Some(Value::String(t)) => t.clone(),
        Some(Value::Array(parts)) => parts.iter().map(|p| s(p, "text")).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    };
    let text = text.replace("<tool_use_error>", "").replace("</tool_use_error>", "");
    let (first, n) = (text.trim().lines().next().unwrap_or(""), text.trim().lines().count());
    let lines = |what: &str| format!(" · {n} {what}{}", if n == 1 { "" } else { "s" });
    match tool {
        _ if !ok => format!(" · {}", short(&text, 120)),
        "Grep" | "Glob" if first.starts_with("Found ") || first.starts_with("No ") => {
            match first.split_once(" limit: ") {
                // "Found 50 files limit: 50, offset: 0": the search stopped at its limit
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

fn base_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// The kind of looking a tool does, for a step the shell counts instead of showing (`Note::Looked`).
fn looked(tool: &str) -> Option<&'static str> {
    match tool {
        "Read" | "NotebookRead" => Some("read"),
        "Grep" | "Glob" | "ToolSearch" => Some("search"),
        "LS" => Some("list"),
        _ => None,
    }
}

/// How many changed lines an edit's step shows under it, and a new file's; the rest are counted.
const PREVIEW: usize = 8;
const NEW_FILE_PREVIEW: usize = 4;

/// An edit's changed lines as the rows under its step: `-` removed, `+` added, the indentation they share taken off,
/// at most `limit` of them and a count of the rest.
fn preview(rows: &[(char, String)], limit: usize) -> String {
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

/// What an edit changed: the lines of `old` and `new` past what they share at their start and at their end.
// ceiling: one block of removed lines, then the added ones; a long edit that changes two places far apart shows the
// lines between them as removed and added again.
fn edit_rows(old: &str, new: &str) -> Vec<(char, String)> {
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

/// A unified diff's changed lines (Codex's file changes): its `---`/`+++` file lines are skipped only before the first
/// hunk, so a changed line whose text starts with `--` or `++` (a SQL comment, `++i`) still counts.
fn diff_rows(diff: &str) -> Vec<(char, String)> {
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

/// An edit's step: its file and how many lines went and came (`+3 −1`), with the changed lines under it.
fn edit_step(file: &str, rows: &[(char, String)]) -> (String, String) {
    if rows.is_empty() {
        return (format!("Edit {file}"), String::new()); // an agent that does not say what changed
    }
    let added = rows.iter().filter(|(sign, _)| *sign == '+').count();
    (
        format!("Edit {file} · +{added} −{}", rows.len() - added),
        preview(rows, PREVIEW),
    )
}

/// A shell command as Codex runs it (`/bin/zsh -lc 'ls'`), without the shell around it.
fn bare_command(command: &str) -> &str {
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
        std::mem::swap(&mut self.model, model);
    }

    /// A line for the owner when a step's output says a read was refused: agents take macOS's privacy protection
    /// ("Operation not permitted" on another app's data or a personal folder) for the thing being missing, as one said
    /// a browser extension was not set up (11/03). Shown to the owner only, so no agent reads it: no tokens.
    fn refused(&mut self, output: &Value) -> Option<Note> {
        if self.refused || !output.to_string().contains("Operation not permitted") {
            return None;
        }
        self.refused = true;
        Some(Note::Log(
            "a read there was refused (Operation not permitted, macOS's privacy protection on a Mac): what \
                        it could not read may still be there"
                .into(),
        ))
    }

    pub fn new(style: Style) -> Parser {
        Parser {
            style,
            line_number: 0,
            reply: String::new(),
            failure: None,
            completed: 0,
            subagents: Vec::new(),
            calls: Vec::new(),
            seen: Vec::new(),
            compacted: false,
            model: String::new(),
            refused: false,
            turn: None,
            thread: String::new(),
            usage: Value::Null,
            writes: Vec::new(),
            counted: false,
            steered: 0,
            answered: false,
            heard: false,
            writing: None,
            total: Tokens::default(),
            turn_id: String::new(),
            init: false,
            sends_turn: false,
            turn_sent: false,
            acked: false,
            clock: Clock::now(),
            retrying: None,
            retry_last: String::new(),
            rate_limits: Value::Null,
            limit: None,
            effort_default: None,
            lost_seen: false,
            resumed: false,
            thought: String::new(),
        }
    }

    /// A Codex parser that sends `turn` (a turn/start request without its threadId) once the thread is known.
    pub fn with_turn(mut self, turn: Value) -> Parser {
        self.turn = Some(turn);
        self.sends_turn = true;
        self
    }

    /// Codex: since when it has been reporting `willRetry` errors with no progress between them, and the last of
    /// them. The runner checks this on a timer (`Session::check_retry_stalls`), since a Codex that goes quiet sends
    /// no further error for the parser to count from.
    pub fn retry_state(&self) -> Option<(std::time::Instant, String)> {
        self.retrying.map(|since| (since, self.retry_last.clone()))
    }

    /// Codex: the effort to send in the turn/start when the request has none, given the thread's model. A thread
    /// keeps the last effort sent, so a turn that sends none runs on whatever an earlier turn set.
    pub fn with_effort_default(mut self, default: impl Fn(Option<&str>) -> Option<String> + Send + 'static) -> Parser {
        self.effort_default = Some(Box::new(default));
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

    /// Whether the turn's completion record has arrived (Claude: then nothing more will be asked).
    pub fn completed(&self) -> bool {
        self.completed > 0
    }

    /// Whether the turn is over with all `sent` of the owner's lines for it taken in, so its stdin may close. Claude
    /// takes a line with its next tool result, or, when none comes, answers it in a run of its own after its result.
    pub fn settled(&self, sent: usize) -> bool {
        self.completed() && self.steered >= sent && (self.style != Style::Claude || self.answered)
    }

    /// How many of the owner's lines for the running turn it has taken in (or, Codex, answered).
    pub fn taken(&self) -> usize {
        self.steered
    }

    pub fn line(&mut self, line: &str) -> Vec<Note> {
        self.line_at(line, Clock::now())
    }

    /// `line` at a time the caller names: a stall is measured in the time between lines, and a reset time is read
    /// against now, so a test says what time it is.
    pub fn line_at(&mut self, line: &str, clock: Clock) -> Vec<Note> {
        self.clock = clock;
        self.line_number += 1;
        if line.trim().is_empty() {
            return Vec::new();
        }
        if self.style == Style::Plain {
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
            _ if self.style == Style::Trace => return Vec::new(), // a record still being written: read it later
            _ => {
                const PREVIEW_CHARS: usize = 96;
                let mut chars = line.chars();
                let preview: String = chars
                    .by_ref()
                    .take(PREVIEW_CHARS)
                    .flat_map(char::escape_default)
                    .collect();
                let suffix = if chars.next().is_some() { "…" } else { "" };
                let adapter = match self.style {
                    Style::Claude => "claude",
                    Style::Codex => "codex",
                    Style::Agy => "agy",
                    _ => unreachable!("plain and trace streams are handled above"),
                };
                return self.fail(format!(
                    "{adapter} line {} is not a JSON event: \"{preview}{suffix}\"",
                    self.line_number
                ));
            }
        };
        match self.style {
            Style::Codex => self.codex(&event),
            Style::Claude => self.claude(&event),
            Style::Agy => self.agy(&event),
            _ => self.trace(&event),
        }
    }

    /// Whether the stream itself said why the turn failed (an error event, a refused API key, a framing violation),
    /// as against a stream that only stopped short of its end.
    pub fn failed_explicitly(&self) -> bool {
        self.failure.is_some()
    }

    /// A framing violation: the stream cannot be trusted past this point. Fails the turn closed.
    pub fn violation(&mut self, reason: String) -> Vec<Note> {
        self.fail(reason)
    }

    fn fail(&mut self, reason: String) -> Vec<Note> {
        self.failure.get_or_insert(reason.clone());
        vec![Note::Fail(reason)]
    }

    /// `codex app-server` messages (JSON-RPC over stdio): the answers to Ringo's requests (1 initialize, 2 the
    /// thread, 3 the turn), the thread's notifications, and requests of the server's own, refused at once so the turn
    /// never waits on them (none come with approvals "never"; the auto reviewer answers its own).
    fn codex(&mut self, m: &Value) -> Vec<Note> {
        let method = s(m, "method");
        if let Some(id) = m.get("id") {
            if !method.is_empty() {
                self.writes.push(
                    serde_json::json!({"id": id, "error": {"code": -32601,
                    "message": "Ringo does not serve this request"}})
                    .to_string(),
                );
                return vec![Note::Log(format!("refused codex's {method} request"))];
            }
            if id.as_u64().is_some_and(|id| id >= STEER_ID) {
                self.steered += 1;
                let n = (id.as_u64().unwrap_or(0) - STEER_ID) as usize;
                return match m.get("error") {
                    Some(_) => vec![Note::Refused(n)], // the turn had ended: no active turn to add it to
                    None => Vec::new(),
                };
            }
            if let Some(e) = m.get("error") {
                return self.fail(format!(
                    "codex: {}",
                    short(e.get("message").and_then(Value::as_str).unwrap_or("an error"), 200)
                ));
            }
            // Ringo asks three things (1 initialize, 2 the thread, 3 the turn), each once: an answer that repeats, or
            // that answers a request never made, is a replay or a confused stream, and the turn fails closed.
            if id.as_u64() == Some(2) {
                if !self.thread.is_empty() {
                    return self.fail("codex: the thread was answered twice".into());
                }
                self.thread = m
                    .pointer("/result/thread/id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if self.thread.is_empty() {
                    return self.fail("codex: the thread answer names no thread".into());
                }
                let model = m
                    .pointer("/result/model")
                    .and_then(Value::as_str)
                    .filter(|m| !m.is_empty());
                let mut told = Vec::new();
                if let Some(mut turn) = self.turn.take() {
                    turn["params"]["threadId"] = self.thread.clone().into();
                    if turn["params"].get("effort").is_none()
                        && let Some(default) = &self.effort_default
                    {
                        match default(model) {
                            Some(effort) => turn["params"]["effort"] = effort.into(),
                            None => told.push(Note::Log(
                                "could not tell which reasoning effort this thread would use, so \
                                                         none is sent: it keeps the one an earlier turn set"
                                    .into(),
                            )),
                        }
                    }
                    self.writes.push(turn.to_string());
                    self.turn_sent = true;
                }
                return [
                    Some(Note::Session(self.thread.clone())),
                    model.map(|m| Note::Model(m.to_string())),
                ]
                .into_iter()
                .flatten()
                .chain(told)
                .collect();
            }
            if id.as_u64() == Some(3) {
                if self.thread.is_empty() || self.turn.is_some() {
                    return self.fail("codex: the turn was answered before it was asked for".into());
                }
                if std::mem::replace(&mut self.acked, true) {
                    return self.fail("codex: the turn was answered twice".into());
                }
                let turn = m.pointer("/result/turn/id").and_then(Value::as_str).unwrap_or("");
                if turn.is_empty() {
                    return self.fail("codex: the turn answer names no turn".into());
                }
                if !self.turn_id.is_empty() && turn != self.turn_id {
                    // its completion, which came first, named another turn
                    return self.fail("codex: the turn answer names another turn than its completion".into());
                }
                self.turn_id = turn.to_string();
                return vec![Note::Turn {
                    thread: self.thread.clone(),
                    turn: turn.to_string(),
                }];
            }
            if id.as_u64() != Some(1) {
                return self.fail(format!("codex: an answer to a request never made (id {id})"));
            }
            if std::mem::replace(&mut self.init, true) {
                return self.fail("codex: initialize was answered twice".into());
            }
            // `userAgent` is "codex_cli_rs/0.170.0 (Ubuntu 22.04; x86_64) ...": the version follows the first slash
            return match m
                .pointer("/result/userAgent")
                .and_then(Value::as_str)
                .and_then(version_of)
            {
                Some(version) => vec![Note::CliVersion(version)],
                None => Vec::new(),
            };
        }
        let p = m.get("params").unwrap_or(&NULL);
        // The main thread's own: a subagent's thread reports through its parent's collab items.
        if !self.thread.is_empty()
            && p.get("threadId")
                .and_then(Value::as_str)
                .is_some_and(|t| t != self.thread)
        {
            return Vec::new();
        }
        // Any event but a retry's error (or a warning, or the plan's numbers) is progress, and ends a run of retries.
        if !matches!(
            method,
            "error" | "warning" | "configWarning" | "account/rateLimits/updated"
        ) {
            self.retrying = None;
        }
        let item = p.get("item").unwrap_or(&NULL);
        let activity = |text: String| Note::Activity { node: None, text };
        let mut notes = Vec::new();
        match (method, s(item, "type")) {
            // The plan's numbers as they change during a turn, free: Codex pushes a (sparse) snapshot with each
            // rate-limit change, and the one a turn that hits its limit fails with names when it starts over.
            ("account/rateLimits/updated", _) => {
                if limits::merge_codex_snapshot(&mut self.rate_limits, p.get("rateLimits").unwrap_or(&NULL)) {
                    notes.push(Note::CodexLimits(self.rate_limits.clone()));
                }
            }
            ("item/agentMessage/delta", _) => notes.push(Note::Partial(s(p, "delta").to_string())),
            ("item/completed", "agentMessage") => {
                self.reply = s(item, "text").to_string();
                notes.push(Note::Reply(self.reply.clone()));
            }
            ("item/started", "reasoning") => {
                self.thought.clear();
                notes.push(activity("thinking".into()));
            }
            ("item/reasoning/summaryTextDelta", _) => {
                let delta = s(p, "delta");
                if !delta.is_empty() && self.thought.len() < 4096 {
                    self.thought.push_str(delta);
                }
                notes.push(activity(format_thinking(&self.thought)));
            }
            ("item/started", "commandExecution") => {
                notes.push(activity(format!("$ {}", short(bare_command(s(item, "command")), 80))))
            }
            ("item/completed", "commandExecution") => {
                notes.extend(self.refused(item));
                // One line once it ran: the command, and its exit code when it failed.
                let how = match (item.get("exitCode").and_then(Value::as_i64), s(item, "status")) {
                    (Some(0), _) => String::new(),
                    (Some(code), _) => format!(" · exit {code}"),
                    (None, "" | "completed") => String::new(),
                    (None, status) => format!(" · {status}"),
                };
                // Codex says what a command did (read a file, searched, listed a folder): a command that only looked,
                // and went through, is counted as Claude's reads and searches are.
                let actions = item
                    .get("commandActions")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let looks: Vec<Note> = actions
                    .iter()
                    .filter_map(|a| {
                        let (kind, what) = match s(a, "type") {
                            "read" => ("read", s(a, "name")),
                            "search" => ("search", s(a, "query")),
                            "listFiles" => ("list", s(a, "path")),
                            _ => return None,
                        };
                        Some(Note::Looked {
                            kind,
                            text: format!("{kind} {}", short(what, 120)),
                        })
                    })
                    .collect();
                if how.is_empty() && !actions.is_empty() && looks.len() == actions.len() {
                    notes.extend(looks);
                } else {
                    let mark = if how.is_empty() { "" } else { FAILED };
                    notes.push(Note::Step(format!(
                        "{mark}$ {}{how}",
                        short(bare_command(s(item, "command")), 300)
                    )));
                    notes.push(Note::Ran);
                }
                // The files a command that went through read: the turn's working set.
                if how.is_empty() {
                    notes.extend(
                        actions
                            .iter()
                            .filter(|a| s(a, "type") == "read" && !s(a, "path").is_empty())
                            .map(|a| Note::Read(s(a, "path").to_string())),
                    );
                }
            }
            ("item/started" | "item/completed", "fileChange") => {
                let changes = item
                    .get("changes")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let names = changes
                    .iter()
                    .map(|c| base_name(s(c, "path")))
                    .collect::<Vec<_>>()
                    .join(", ");
                if method == "item/started" {
                    notes.push(activity(format!("editing {names}")));
                    notes.extend(changes.iter().map(|c| Note::Touched(s(c, "path").to_string())));
                } else if matches!(s(item, "status"), "failed" | "declined") || changes.is_empty() {
                    let mark = if matches!(s(item, "status"), "failed" | "declined") {
                        FAILED
                    } else {
                        ""
                    };
                    notes.push(Note::Step(format!("{mark}edit {names}").trim_end().to_string()));
                } else {
                    // each file's step with its changed lines, from the change's diff
                    for c in &changes {
                        let (name, diff) = (base_name(s(c, "path")), s(c, "diff"));
                        let (text, rows) = match c.pointer("/kind/type").and_then(Value::as_str) {
                            Some("delete") => (format!("Delete {name}"), String::new()),
                            Some("add") => {
                                // a new file's content as it is, unless it opens as a diff does
                                let rows: Vec<(char, String)> = match diff.starts_with("--- ") || diff.starts_with("@@")
                                {
                                    true => diff_rows(diff),
                                    false => diff.lines().map(|l| ('+', l.to_string())).collect(),
                                };
                                (
                                    format!(
                                        "Write {name} · {} line{}",
                                        rows.len(),
                                        if rows.len() == 1 { "" } else { "s" }
                                    ),
                                    preview(&rows, NEW_FILE_PREVIEW),
                                )
                            }
                            _ => edit_step(name, &diff_rows(diff)),
                        };
                        notes.push(Note::Step(format!("{text}{rows}")));
                    }
                }
            }
            ("item/started", "mcpToolCall") => {
                notes.push(activity(format!("tool {}.{}", s(item, "server"), s(item, "tool"))));
                notes.push(Note::Connector);
            }
            ("item/completed", "mcpToolCall") => {
                let mark = if s(item, "status") == "failed" { FAILED } else { "" };
                notes.push(Note::Step(format!("{mark}{}.{}", s(item, "server"), s(item, "tool"))));
            }
            ("item/started", "webSearch") => notes.push(activity(format!("search {}", short(s(item, "query"), 60)))),
            ("item/completed", "webSearch") => {
                notes.push(Note::Step(format!("search {}", short(s(item, "query"), 120))))
            }
            ("item/completed", "collabAgentToolCall") => notes.extend(self.codex_subagents(item)),
            ("item/started", "contextCompaction") => notes.push(activity("compacting the conversation".into())),
            ("item/completed", "contextCompaction") => {
                notes.push(Note::Log("compacted the conversation".into()));
                // As with Claude's compact_boundary, the previous size no longer describes the conversation.
                // Keep the native summary on the next turn if no later call reports its new size.
                notes.push(Note::Context(0));
                // Events of another thread (a subagent's) were dropped above, so this is the turn's own thread.
                notes.push(Note::Compacted);
            }
            ("turn/plan/updated", _) => {
                let plan = p.get("plan").and_then(Value::as_array).cloned().unwrap_or_default();
                let finished = plan.iter().filter(|step| s(step, "status") == "completed").count();
                notes.push(activity(format!("plan {finished}/{} done", plan.len())));
            }
            // The thread's usage so far; a resumed thread's counts its earlier turns too, as `codex exec` did.
            // Told live as well: before, a running codex turn showed no count at all (its total only came at
            // turn/completed), so a long turn was invisible while it grew — measured 2026-11-14: real codex jobs
            // reached 14.8M tokens, one making 255 model calls that re-read ~176k cached tokens each, compacting
            // only 3 times (the shell's ledger: 264M tokens for claude and 149M for codex, 96% of it cache reads).
            // Counter rule: a total counts only when its input and output are whole numbers that have not gone down
            // since the last one accepted (the thread's totals are cumulative, compaction included). Anything else
            // is ignored with a note: the last good count stays, and a missing count stays unknown, not zero.
            ("thread/tokenUsage/updated", _) => {
                let total = p.pointer("/tokenUsage/total").cloned().unwrap_or_default();
                let whole = ["inputTokens", "outputTokens"]
                    .iter()
                    .all(|k| total.get(k).and_then(Value::as_u64).is_some());
                let behind = ["inputTokens", "outputTokens"]
                    .iter()
                    .any(|k| u(&total, k) < u(&self.usage, k));
                if !whole || behind {
                    return vec![Note::Log("ignored a token count that is malformed or went down".into())];
                }
                // each model call of this turn reports a new total; a repeated one is the same call, and one before
                // the turn is known, or tagged with another turn, is a resumed thread's replay of its last turn
                let tagged = p.get("turnId").and_then(Value::as_str);
                if total != self.usage
                    && p.pointer("/tokenUsage/last").is_some()
                    && !self.turn_id.is_empty()
                    && tagged.is_none_or(|t| t == self.turn_id)
                {
                    notes.push(Note::Call);
                    notes.push(Note::CallInput(
                        p.pointer("/tokenUsage/last").map_or(0, |last| u(last, "inputTokens")),
                    ));
                }
                self.usage = total;
                notes.push(Note::Live(self.thread_tokens()));
                if let Some(last) = p.pointer("/tokenUsage/last") {
                    // the latest call alone; its input counts the cached part
                    notes.push(Note::Context(u(last, "inputTokens") + u(last, "outputTokens")));
                }
                // codex-cli 0.174.0: gpt-6.2-sol reports 475,000
                if let Some(window) = p
                    .pointer("/tokenUsage/modelContextWindow")
                    .and_then(Value::as_u64)
                    .filter(|w| *w > 0)
                {
                    notes.push(Note::Window(window));
                }
            }
            ("turn/completed", _) => {
                // Only the requested turn's own completion counts. One before this parser even sent its turn/start
                // (it goes out with the thread answer) is an earlier turn's, a resumed thread's, and is ignored; so is one naming another
                // turn than the acknowledged one (one naming no turn contradicts nothing and counts, as it always did). Codex may complete a turn before answering its turn/start: that
                // completion counts, and the turn id it names (if any) must match the answer that follows.
                let other = s(p.get("turn").unwrap_or(&NULL), "id");
                if (self.sends_turn && !self.turn_sent)
                    || (!self.turn_id.is_empty() && !other.is_empty() && other != self.turn_id)
                {
                    return vec![Note::Log("ignored a completion that is not this turn's".into())];
                }
                if self.turn_id.is_empty() && !other.is_empty() && self.completed == 0 {
                    self.turn_id = other.to_string();
                }
                if self.completed > 0 {
                    // a repeat is never counted again: its usage would be charged twice
                    return self.fail("codex: more than one turn/completed".into());
                }
                self.completed += 1;
                let turn = p.get("turn").unwrap_or(&NULL);
                if s(turn, "status") == "failed" {
                    let error = turn.get("error").cloned().unwrap_or(Value::Null);
                    return self.codex_failure(&error, "the turn failed");
                }
                notes.push(self.codex_tokens());
            }
            // Codex retries a failed request by itself and says so each time. Retries with nothing else between them
            // for `CODEX_RETRY_STALL` are not going to end: the turn stops with the last error, as a failure the
            // owner can act on, instead of waiting for ever.
            ("error", _) if p.get("willRetry").and_then(Value::as_bool) == Some(true) => {
                let why = short(p.pointer("/error/message").and_then(Value::as_str).unwrap_or(""), 200);
                let since = *self.retrying.get_or_insert(self.clock.mono);
                self.retry_last = why.clone();
                if self.clock.mono.saturating_duration_since(since) >= limits::CODEX_RETRY_STALL {
                    return self.fail(limits::retry_stall_message(&why));
                }
                notes.push(Note::Log(format!("retrying: {why}")));
            }
            ("error", _) => {
                let error = p.get("error").cloned().unwrap_or(Value::Null);
                return self.codex_failure(&error, "an error");
            }
            ("warning" | "configWarning", _) => {
                let text = p
                    .get("message")
                    .or_else(|| p.get("summary"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                notes.push(Note::Log(format!("warning: {}", short(text, 200))));
            }
            _ => {}
        }
        notes
    }

    /// A Codex turn's failure (a `TurnError`: its message and `codexErrorInfo`). A usage or rate limit is named as
    /// one, with when it starts over: from the rate-limit snapshot when a window is full, else from the time in
    /// Codex's own text ("Try again at 3:37 PM."). Codex 0.170.0's `codexErrorInfo` is a name (`usageLimitExceeded`,
    /// `rateLimitExceeded`, `serverOverloaded`) or an object keyed by one (`responseTooManyFailedAttempts` with the
    /// last attempt's `httpStatusCode`: retries that ran out on a 429 are a rate limit).
    fn codex_failure(&mut self, error: &Value, fallback: &str) -> Vec<Note> {
        let message = error.get("message").and_then(Value::as_str).unwrap_or(fallback);
        let info = error.get("codexErrorInfo").unwrap_or(&NULL);
        let (code, detail) = match info {
            Value::String(name) => (name.as_str(), &NULL),
            Value::Object(o) => o.iter().next().map(|(k, v)| (k.as_str(), v)).unwrap_or(("", &NULL)),
            _ => ("", &NULL),
        };
        let kind = match code {
            "usageLimitExceeded" => Some(LimitKind::Usage),
            "rateLimitExceeded" => Some(LimitKind::Rate),
            "serverOverloaded" => Some(LimitKind::Overloaded),
            _ if detail.get("httpStatusCode").and_then(Value::as_u64) == Some(429) => Some(LimitKind::Rate),
            // a proxy that strips the error's name leaves Codex's own words
            _ if message.contains("hit your usage limit") => Some(LimitKind::Usage),
            _ => None,
        };
        let Some(kind) = kind else {
            return self.fail(format!("codex: {}", short(message, 200)));
        };
        let (now, offset) = (self.clock.unix, limits::local_offset(self.clock.unix));
        let resets_at = (kind != LimitKind::Overloaded)
            .then(|| {
                limits::codex_reset_from_snapshot(&self.rate_limits, now)
                    .or_else(|| limits::codex_reset_from_text(message, now, offset))
            })
            .flatten();
        self.limit_hit(Limit {
            agent: "codex",
            kind,
            resets_at,
            message: short(message, 200),
        })
    }

    /// A limit the turn ran into: told to the job, and the turn fails with it said plainly.
    fn limit_hit(&mut self, limit: Limit) -> Vec<Note> {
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

    /// The Codex thread's usage so far, as the turn's count (the runner takes off what earlier turns had used).
    fn codex_tokens(&mut self) -> Note {
        self.counted = true;
        if !["inputTokens", "outputTokens"]
            .iter()
            .all(|k| self.usage.get(k).and_then(Value::as_u64).is_some())
        {
            return Note::Uncounted;
        }
        Note::Tokens(self.thread_tokens())
    }

    /// The Codex thread's usage total, as Tokens (a resumed thread's carries its earlier turns).
    fn thread_tokens(&self) -> Tokens {
        let usage = &self.usage;
        let cached = u(usage, "cachedInputTokens").min(u(usage, "inputTokens"));
        Tokens {
            input: u(usage, "inputTokens") - cached,
            cache_read: cached,
            cache_write: u(usage, "cacheWriteInputTokens"),
            output: u(usage, "outputTokens"),
        }
    }

    /// What the stream left unsaid when it ended: a Codex turn that failed or was stopped before turn/completed still
    /// used what its last usage update says.
    pub fn leftover(&mut self) -> Vec<Note> {
        match self.style == Style::Codex && !self.counted && self.usage.is_object() {
            true => vec![self.codex_tokens()],
            false => Vec::new(),
        }
    }

    /// Codex's multi-agent tool calls: spawned agents become subagent nodes, their states update them.
    fn codex_subagents(&mut self, item: &Value) -> Vec<Note> {
        let mut notes = Vec::new();
        for id in item
            .get("receiverThreadIds")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let id = id.as_str().unwrap_or("").to_string();
            if !id.is_empty() && !self.subagents.contains(&id) {
                self.subagents.push(id.clone());
                notes.push(Note::Subagent {
                    id,
                    label: short(s(item, "prompt"), 50),
                });
            }
        }
        if let Some(states) = item.get("agentsStates").and_then(Value::as_object) {
            for (id, state) in states {
                let status = s(state, "status");
                match status {
                    "completed" | "shutdown" => notes.push(Note::SubagentEnd {
                        id: id.clone(),
                        ok: true,
                    }),
                    "errored" | "notFound" | "interrupted" => notes.push(Note::SubagentEnd {
                        id: id.clone(),
                        ok: false,
                    }),
                    _ => notes.push(Note::Activity {
                        node: Some(id.clone()),
                        text: status.to_string(),
                    }),
                }
            }
        }
        notes
    }

    fn claude(&mut self, e: &Value) -> Vec<Note> {
        let parent = e.get("parent_tool_use_id").and_then(Value::as_str).map(str::to_string);
        let mut notes = Vec::new();
        match (s(e, "type"), s(e, "subtype")) {
            ("system", "init") => {
                let source = s(e, "apiKeySource");
                if !source.is_empty() && source != "none" {
                    return self.fail(format!(
                        "claude is using an API key ({source}), not the subscription login"
                    ));
                }
                notes.push(Note::Session(s(e, "session_id").to_string()));
                if !s(e, "claude_code_version").is_empty() && parent.is_none() {
                    notes.push(Note::CliVersion(s(e, "claude_code_version").to_string()));
                }
                if !s(e, "model").is_empty() {
                    self.model = s(e, "model").to_string();
                    notes.push(Note::Model(s(e, "model").to_string()));
                }
            }
            // What the turn does while a block is still being written, so the job's row is never seconds behind:
            // Claude Code 2.1.316 says each model request, then thinking's size about once a second (a 12 s think
            // otherwise read "starting" until it ended). Neither changes any tokens.
            ("system", "status") if s(e, "status") == "requesting" && parent.is_none() => {
                notes.push(Note::Activity {
                    node: None,
                    text: "thinking".into(),
                });
            }
            // a compaction takes a minute or more (82 s at 171k tokens, Claude Code 2.1.317), so the row says so
            ("system", "status") if s(e, "status") == "compacting" && parent.is_none() => {
                notes.push(Note::Activity {
                    node: None,
                    text: "compacting the conversation".into(),
                });
            }
            ("system", "thinking_tokens") if parent.is_none() => {
                let text = format!("thinking (~{} tokens)", fmt_tokens(u(e, "estimated_tokens")));
                notes.push(Note::Activity { node: None, text });
            }
            ("stream_event", _) if parent.is_none() => {
                // --include-partial-messages: the reply's text as it is written. Claude Code sends these for the main
                // conversation only; each text block's whole Reply follows them.
                let event = e.get("event").unwrap_or(&NULL);
                let block = event.get("content_block").unwrap_or(&NULL);
                match (
                    s(event, "type"),
                    event.pointer("/delta/type").and_then(Value::as_str).unwrap_or(""),
                    s(block, "type"),
                ) {
                    ("content_block_delta", "text_delta", _) => {
                        notes.push(Note::Partial(
                            event
                                .pointer("/delta/text")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                        ));
                    }
                    ("content_block_start", _, "thinking") => {
                        self.thought.clear();
                        notes.push(Note::Activity {
                            node: None,
                            text: "thinking".into(),
                        });
                    }
                    ("content_block_delta", "thinking_delta", _) => {
                        let delta = event.pointer("/delta/thinking").and_then(Value::as_str).unwrap_or("");
                        if !delta.is_empty() && self.thought.len() < 4096 {
                            self.thought.push_str(delta);
                        }
                        notes.push(Note::Activity {
                            node: None,
                            text: format_thinking(&self.thought),
                        });
                    }
                    ("content_block_start", _, "text") => notes.push(Note::Activity {
                        node: None,
                        text: "writing".into(),
                    }),
                    // A tool call is named when it starts; its input (a whole file for Write) can take a minute to
                    // write, so its size shows past 1k characters. The whole call replaces this when it comes.
                    ("content_block_start", _, "tool_use") => {
                        self.writing = Some((s(block, "name").to_string(), 0));
                        notes.push(Note::Activity {
                            node: None,
                            text: s(block, "name").to_string(),
                        });
                    }
                    ("content_block_delta", "input_json_delta", _) => {
                        if let Some((name, n)) = self.writing.as_mut() {
                            let before = *n / 1000;
                            *n += event
                                .pointer("/delta/partial_json")
                                .and_then(Value::as_str)
                                .map_or(0, str::len);
                            if *n / 1000 > before {
                                notes.push(Note::Activity {
                                    node: None,
                                    text: format!("{name} ({} characters so far)", fmt_tokens(*n as u64)),
                                });
                            }
                        }
                    }
                    ("content_block_stop", _, _) => self.writing = None,
                    _ => {}
                }
            }
            ("rate_limit_event", _) => {
                if let Some(info) = e.get("rate_limit_info").filter(|i| i.is_object()) {
                    notes.push(Note::Limits(info.clone()));
                    // A rejected request with no overage to fall back on is the plan's usage limit; `resetsAt`
                    // says when it starts over. The turn then ends with an error result of its own (below), which
                    // names the limit: nothing stops here.
                    let overage = s(info, "overageStatus").starts_with("allowed")
                        || info.get("isUsingOverage") == Some(&Value::Bool(true));
                    if s(info, "status") == "rejected" && !overage {
                        notes.extend(self.claude_limit(
                            LimitKind::Usage,
                            info.get("resetsAt").and_then(Value::as_u64),
                            format!("rejected: {}", s(info, "rateLimitType")),
                        ));
                    }
                }
            }
            ("system", "compact_boundary") => {
                let before = e
                    .pointer("/compact_metadata/pre_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                notes.push(Note::Log(format!(
                    "compacted the conversation (it held {before} tokens)"
                )));
                self.compacted = true;
                if parent.is_none() {
                    // The size it had no longer holds, and nothing later in a /compact turn reports the new one: left
                    // as it was, a conversation past the handoff size started fresh at its next turn and the
                    // compaction just paid for was thrown away. The next turn's calls report the real size.
                    notes.push(Note::Context(
                        e.pointer("/compact_metadata/post_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                    ));
                    notes.push(Note::Compacted);
                }
            }
            ("assistant", _) => {
                // The message's own `error` names a limit the API refused with (Claude Code 2.1.330: "rate_limit").
                if s(e, "error") == "rate_limit" {
                    notes.extend(self.claude_limit(LimitKind::Usage, None, "rate_limit".into()));
                }
                // A message whose model is "<synthetic>" is a notice Claude Code wrote itself ("You've hit your
                // limit"), not an API call: it has no usage of its own and is no model call, so it is not counted.
                let synthetic = e.pointer("/message/model").and_then(Value::as_str) == Some("<synthetic>");
                if let (Some(id), Some(usage), false) = (
                    e.pointer("/message/id").and_then(Value::as_str),
                    e.pointer("/message/usage"),
                    synthetic,
                ) {
                    let t = Tokens {
                        input: u(usage, "input_tokens"),
                        cache_write: u(usage, "cache_creation_input_tokens"),
                        cache_read: u(usage, "cache_read_input_tokens"),
                        output: u(usage, "output_tokens"),
                    };
                    match self.seen.iter_mut().find(|(seen, _)| seen == id) {
                        Some((_, before)) if t.total() > before.total() => *before = t,
                        Some(_) => {}
                        None => {
                            self.seen.push((id.to_string(), t));
                            // one model call per message (its content blocks repeat the id); the turn's own calls
                            // only, as a subagent's read its own window
                            if parent.is_none() {
                                notes.push(Note::Call);
                                notes.push(Note::CallInput(t.input + t.cache_read + t.cache_write));
                            }
                        }
                    }
                    let mut so_far = Tokens::default();
                    self.seen.iter().for_each(|(_, t)| so_far.add(*t));
                    notes.push(Note::Live(so_far));
                    if parent.is_none() {
                        // a subagent's calls read its own window
                        notes.push(Note::Context(t.total()));
                    }
                }
                for block in e
                    .pointer("/message/content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    match s(block, "type") {
                        "text" if parent.is_none() => notes.push(Note::Reply(s(block, "text").to_string())),
                        "text" => notes.push(Note::Activity {
                            node: parent.clone(),
                            text: short(s(block, "text"), 60),
                        }),
                        "thinking" => notes.push(Note::Activity {
                            node: parent.clone(),
                            text: "thinking".into(),
                        }),
                        "tool_use" => notes.extend(self.claude_tool(block, &parent)),
                        _ => {}
                    }
                }
            }
            ("user", _) if e.get("isReplay") == Some(&Value::Bool(true)) => {
                // --replay-user-messages: a message on stdin, echoed as Claude takes it in, in the order sent: the
                // turn's own first (as it starts), then the owner's lines, each when it is read, even one sent 0.1 s
                // after the turn's (Claude Code 2.1.316)
                if self.heard {
                    self.steered += 1;
                    self.answered = false;
                }
                self.heard = true;
            }
            ("user", _) => {
                for block in e
                    .pointer("/message/content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let id = s(block, "tool_use_id");
                    if s(block, "type") != "tool_result" {
                        continue;
                    }
                    let ok = block.get("is_error") != Some(&Value::Bool(true));
                    if self.subagents.iter().any(|a| a == id) {
                        notes.push(Note::SubagentEnd { id: id.to_string(), ok });
                    } else if let Some(at) = self.calls.iter().position(|(call, ..)| call == id) {
                        let (_, tool, text, rows) = self.calls.remove(at);
                        notes.extend(self.refused(block));
                        let text = format!("{text}{}", outcome(&tool, block, ok));
                        notes.push(match (ok, looked(&tool)) {
                            (true, Some(kind)) => Note::Looked { kind, text },
                            (true, None) => Note::Step(format!("{text}{rows}")),
                            (false, _) => Note::Step(format!("{FAILED}{text}")),
                        });
                    }
                }
            }
            ("result", subtype) => {
                self.completed += 1;
                self.answered = true;
                self.seen.clear(); // a run after this one counts its own messages
                // calls whose result never came (the turn stopped first) are shown as they were made
                notes.extend(
                    self.calls
                        .drain(..)
                        .map(|(_, _, text, _)| Note::Step(format!("{UNFINISHED}{text}"))),
                );
                notes.extend(claude_tokens(e));
                // the session model's window (Claude Code 2.1.339: claude-opus-5-5 reports 1,000,000), not a
                // subagent model's that may sit beside it
                if let Some(window) = e
                    .get("modelUsage")
                    .and_then(|m| m.get(&self.model))
                    .and_then(|m| m.get("contextWindow"))
                    .and_then(Value::as_u64)
                    .filter(|w| *w > 0)
                {
                    notes.push(Note::Window(window));
                }
                if let Some(text) = e.get("result").and_then(Value::as_str) {
                    self.reply = text.to_string();
                }
                // A resumed session Claude no longer has (its error is in `errors`, or in the result's text). Only an error
                // result of a turn that resumed counts: a successful reply that quotes the phrase (a log, this very
                // code) must not make Ringo forget a conversation that is fine.
                // A frame that carries the diagnostic without calling itself an error is kept in mind: if the process then
                // exits unsuccessfully, that is the same loss (`lost_session_seen`).
                let failed = e.get("is_error") == Some(&Value::Bool(true)) || subtype != "success";
                let errors_text: String = e
                    .get("errors")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
                            .collect::<Vec<_>>()
                            .join("; ")
                    })
                    .unwrap_or_default();
                if self.resumed
                    && mentions_lost_session(&format!(
                        "{} {}",
                        self.reply,
                        e.get("errors").map(Value::to_string).unwrap_or_default()
                    ))
                {
                    self.lost_seen = true;
                    if failed {
                        notes.push(Note::ResumeLost);
                    }
                }
                if self.compacted && self.reply.trim().is_empty() {
                    self.reply = "compacted the conversation".into(); // a compaction is done without words
                }
                if failed {
                    // a limit says so plainly: the API's own status (429: the plan's limit; 529: the provider is busy,
                    // and the same request may go through a moment later), or the turn's end reason
                    let status = e.get("api_error_status").and_then(Value::as_u64);
                    let kind = match status {
                        Some(529) => Some(LimitKind::Overloaded),
                        Some(429) => Some(LimitKind::Usage),
                        _ if s(e, "terminal_reason") == "blocking_limit" => Some(LimitKind::Usage),
                        _ => self.limit.as_ref().map(|l| l.kind),
                    };
                    let detail = if !self.reply.trim().is_empty() {
                        self.reply.as_str()
                    } else {
                        errors_text.as_str()
                    };
                    let said = short(detail, 200);
                    match kind {
                        Some(kind) => {
                            notes.extend(self.claude_limit(kind, None, said));
                            let limit = self.limit.clone().expect("set just above");
                            let reason = format!(
                                "claude: {}",
                                limit.describe_at(self.clock.unix, limits::local_offset(self.clock.unix))
                            );
                            notes.extend(self.fail(reason));
                        }
                        None => notes.extend(self.fail(format!("claude ended with {subtype}: {said}"))),
                    }
                }
            }
            ("control_request", _) => {
                let (id, r) = (s(e, "request_id").to_string(), e.get("request").unwrap_or(&NULL));
                if s(r, "subtype") != "can_use_tool" {
                    return vec![Note::Unserved(id)];
                }
                let (tool, input) = (s(r, "tool_name").to_string(), r.get("input").unwrap_or(&NULL));
                let target = ["command", "file_path", "url", "path", "pattern", "query"]
                    .iter()
                    .map(|k| s(input, k))
                    .find(|v| !v.is_empty());
                // The whole action, every line of it: a prompt must not hide the part after a first newline.
                let name = match s(r, "display_name") {
                    "" => tool.as_str(),
                    shown => shown,
                };
                let what = match target {
                    Some(t) => format!("{name} {t}"),
                    None => format!("{name} {input}"),
                };
                // Claude's own suggestion when it makes one (Bash: the exact command); otherwise the tool itself.
                let rule = r
                    .get("permission_suggestions")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter(|p| s(p, "type") == "addRules" && s(p, "behavior") == "allow")
                    .find_map(|p| p.pointer("/rules/0").cloned())
                    .map(|x| match s(&x, "ruleContent") {
                        "" => s(&x, "toolName").to_string(),
                        content => format!("{}({content})", s(&x, "toolName")),
                    })
                    .filter(|r| !r.is_empty())
                    .unwrap_or_else(|| match s(input, "command") {
                        "" => tool.clone(),
                        c => format!("{tool}({c})"),
                    });
                notes.push(Note::Activity {
                    node: None,
                    text: format!("waiting for you: {}", short(&what, 60)),
                });
                notes.push(Note::Permission(Permission {
                    id,
                    tool,
                    input: input.clone(),
                    what,
                    rule,
                }));
            }
            _ => {}
        }
        notes
    }

    /// A limit Claude reported, kept once it is known and again when more of it is (a reset time): the notes that
    /// tell the job. It does not stop the turn: Claude's own error result does, naming it.
    fn claude_limit(&mut self, kind: LimitKind, resets_at: Option<u64>, message: String) -> Vec<Note> {
        let new = Limit {
            agent: "claude",
            kind,
            resets_at,
            message,
        };
        let limit = match &self.limit {
            Some(before) => before.refined_by(new),
            None => new,
        };
        if self.limit.as_ref() == Some(&limit) {
            return Vec::new();
        }
        self.limit = Some(limit.clone());
        vec![Note::Limit(limit)]
    }

    fn claude_tool(&mut self, block: &Value, parent: &Option<String>) -> Vec<Note> {
        let (name, input) = (s(block, "name"), block.get("input").unwrap_or(&NULL));
        if name == "Task" || name == "Agent" {
            let id = s(block, "id").to_string();
            self.subagents.push(id.clone());
            let label = format!("{}: {}", s(input, "subagent_type"), short(s(input, "description"), 40));
            return vec![Note::Subagent { id, label }];
        }
        let target = ["command", "file_path", "pattern", "path", "url", "query"]
            .iter()
            .map(|k| s(input, k))
            .find(|v| !v.is_empty())
            .unwrap_or("");
        let target = if input.get("file_path").is_some() {
            base_name(target)
        } else {
            target
        };
        let mut notes = vec![Note::Activity {
            node: parent.clone(),
            text: format!("{name} {}", short(target, 70)),
        }];
        if matches!(name, "Edit" | "Write" | "MultiEdit" | "NotebookEdit") {
            notes.push(Note::Touched(s(input, "file_path").to_string()));
        }
        if matches!(name, "Read" | "NotebookRead") {
            let path = if s(input, "file_path").is_empty() {
                s(input, "notebook_path")
            } else {
                s(input, "file_path")
            };
            if !path.is_empty() {
                notes.push(Note::Read(path.to_string()));
            }
        }
        if name == "Bash" {
            // a subagent's command writes the same folder
            notes.push(Note::Ran);
        }
        if name.starts_with("mcp__") {
            notes.push(Note::Connector);
        }
        if parent.is_none() {
            // A search names where it looked: five greps for one pattern in five folders read as five lines.
            let place = match s(input, "path") {
                "" => String::new(),
                path if !s(input, "pattern").is_empty() => format!(" in {}", base_name(path.trim_end_matches('/'))),
                _ => String::new(),
            };
            // A command reads as Claude described it ("Run the facility tests"), not as the shell line it runs.
            let (text, rows) = match name {
                "Bash" if !s(input, "description").is_empty() => (short(s(input, "description"), 120), String::new()),
                "Bash" => (format!("$ {}", short(target, 300)), String::new()),
                "Edit" => edit_step(target, &edit_rows(s(input, "old_string"), s(input, "new_string"))),
                "MultiEdit" => {
                    let edits = input
                        .get("edits")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let rows: Vec<(char, String)> = edits
                        .iter()
                        .flat_map(|e| edit_rows(s(e, "old_string"), s(e, "new_string")))
                        .collect();
                    edit_step(target, &rows)
                }
                "Write" => {
                    let rows: Vec<(char, String)> = s(input, "content").lines().map(|l| ('+', l.to_string())).collect();
                    (
                        format!(
                            "Write {target} · {} line{}",
                            rows.len(),
                            if rows.len() == 1 { "" } else { "s" }
                        ),
                        preview(&rows, NEW_FILE_PREVIEW),
                    )
                }
                _ => (format!("{name} {}{place}", short(target, 120)), String::new()),
            };
            self.calls
                .push((s(block, "id").to_string(), name.to_string(), text, rows));
        }
        notes
    }

    /// agy 1.4.11 stream-json: `init`, `step_update` per model step or tool (ACTIVE, then DONE or ERROR; text arrives
    /// as `text_delta`, a model call's own count as `usage`), and one `result` with the reply and the whole turn's
    /// usage.
    fn agy(&mut self, e: &Value) -> Vec<Note> {
        let mut notes = Vec::new();
        match s(e, "event") {
            "init" => notes.push(Note::Session(s(e, "conversation_id").to_string())),
            "step_update" => {
                let step = e.get("step_update").unwrap_or(&NULL);
                let (state, tool) = (s(step, "state"), s(step, "tool_name"));
                let params = step.pointer("/tool_info/parameters").unwrap_or(&NULL);
                let target = ["Path", "TargetFile", "AbsolutePath", "CommandLine", "Query", "Url"]
                    .iter()
                    .map(|k| s(params, k))
                    .find(|v| !v.is_empty())
                    .unwrap_or("");
                match (s(step, "step_type"), state) {
                    ("tool", "ACTIVE") => {
                        let shown = if params.get("CommandLine").is_some() {
                            target
                        } else {
                            base_name(target)
                        };
                        let text = format!("{tool} {}", short(shown, 70));
                        notes.push(Note::Activity {
                            node: None,
                            text: text.clone(),
                        });
                        notes.push(Note::Step(format!("{STARTED}{text}")));
                        let reads = tool.starts_with("view") || tool.starts_with("read");
                        if tool.contains("file") && !reads && !target.is_empty() {
                            notes.push(Note::Touched(target.to_string()));
                        }
                    }
                    ("tool", "ERROR") => {
                        let why = step
                            .pointer("/tool_info/error/message")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        notes.push(Note::Step(format!("{FAILED}{tool} refused: {}", short(why, 160))));
                    }
                    ("agent_response", "ACTIVE") => {
                        notes.push(Note::Activity {
                            node: None,
                            text: "writing".into(),
                        });
                        if let Some(delta) = step.get("text_delta").and_then(Value::as_str).filter(|d| !d.is_empty()) {
                            notes.push(Note::Partial(delta.to_string()));
                        }
                    }
                    ("agent_response", "DONE") => {
                        // A model call's own count, as agy reports it per step (the other adapters report theirs
                        // live too): the running turn's total for the live row, and the call. Without it a running
                        // agy turn showed no count at all until it ended. Summed, the calls are the turn's own
                        // total: in 24 real agy turns (2026-11-14) they matched the final result on a fresh
                        // conversation, and what it added on a resumed one.
                        if let Some(usage) = step.get("usage") {
                            let call = agy_tokens(usage);
                            self.total.add(call);
                            notes.push(Note::Call);
                            notes.push(Note::Live(self.total));
                            // How full the conversation is, as this call read and wrote it: what it read uncached and
                            // cached, and what it wrote. Without it agy's fill stayed 0, so no compaction setting ever
                            // started an agy conversation fresh (the 2026-12-08 pilot: its calls passed 150k).
                            if call.total() > 0 {
                                notes.push(Note::Context(call.total()));
                            }
                        }
                    }
                    _ => {}
                }
            }
            "result" => {
                self.completed += 1;
                let r = e.get("result").unwrap_or(&NULL);
                let usage = r.get("usage").unwrap_or(&NULL);
                if ["input_tokens", "output_tokens"]
                    .iter()
                    .all(|k| usage.get(k).and_then(Value::as_u64).is_some())
                {
                    notes.push(Note::Tokens(agy_tokens(usage)));
                } else {
                    notes.push(Note::Uncounted);
                }
                self.reply = s(r, "response").to_string();
                let denied: Vec<&str> = r
                    .get("denied_actions")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|d| s(d, "action"))
                    .collect();
                if s(r, "status") != "SUCCESS" {
                    // the reason is in `error` (agy 1.4.12: an effort its model lacks); `response` is empty then
                    let said = [s(r, "error"), self.reply.as_str()]
                        .into_iter()
                        .find(|t| !t.trim().is_empty())
                        .unwrap_or("");
                    // A quota is in agy's own error text, with when it starts over (`limits::agy_limit`); a status that
                    // says refusal is how its SDK stops a turn on one.
                    let text = format!("{} {} {}", s(r, "status"), s(r, "error"), self.reply);
                    match limits::agy_limit(&text, self.clock.unix) {
                        Some(limit) => notes.extend(self.limit_hit(limit)),
                        None => {
                            let why = format!("agy ended with {}: {}", s(r, "status"), short(said, 200));
                            notes.extend(self.fail(why));
                        }
                    }
                } else if self.reply.trim().is_empty() && !denied.is_empty() {
                    notes.extend(self.fail(format!("agy stopped: it needed permission for {}", denied.join(", "))));
                } else {
                    notes.push(Note::Reply(self.reply.clone()));
                }
            }
            "error" => {
                return match limits::agy_limit(&e.to_string(), self.clock.unix) {
                    Some(limit) => self.limit_hit(limit),
                    None => self.fail(format!("agy: {}", short(&e.to_string(), 200))),
                };
            }
            _ => {}
        }
        notes
    }

    /// One Ringo trace record: a call starting, or a finished (paid) attempt with its usage.
    fn trace(&mut self, e: &Value) -> Vec<Note> {
        let step = s(e, "step");
        match s(e, "status") {
            "started" | "reserved" => vec![Note::Activity {
                node: None,
                text: format!("{step}: calling {}", s(e, "backend")),
            }],
            status @ ("ok" | "malformed" | "error") => {
                let usage = e.get("usage").unwrap_or(&NULL);
                if usage.get("input").is_none() && usage.get("output").is_none() {
                    // the call reported no counts (Ringo's own record leaves them out): unknown, not zero
                    return vec![
                        Note::Call,
                        Note::Uncounted,
                        Note::Log(format!("{step}: {status}, tokens not reported")),
                    ];
                }
                let tokens = Tokens {
                    input: u(usage, "input"),
                    cache_write: u(usage, "cache_write"),
                    cache_read: u(usage, "cache_read"),
                    output: u(usage, "output"),
                };
                vec![
                    Note::Call,
                    Note::Tokens(tokens),
                    Note::Log(format!("{step}: {status}, {} tokens", tokens.total())),
                ]
            }
            _ => Vec::new(),
        }
    }

    /// Ok when the turn completed with a reply; the reason otherwise.
    pub fn finish(&self) -> Result<(), String> {
        if let Some(reason) = &self.failure {
            return Err(reason.clone());
        }
        match self.style {
            Style::Codex if self.completed != 1 => Err(format!("{} turn/completed messages", self.completed)),
            // Claude ends with a result of its own for a line of the owner's it took in after its first (`settled`)
            Style::Claude if self.completed == 0 => Err("no result event".into()),
            Style::Agy if self.completed != 1 => Err("no result event".into()),
            Style::Codex | Style::Claude | Style::Agy | Style::Plain if self.reply.trim().is_empty() => {
                Err("no final reply".into())
            }
            _ => Ok(()),
        }
    }
}

/// Whether text says a resumed Claude conversation is gone from its store.
pub fn mentions_lost_session(text: &str) -> bool {
    text.contains(RESUME_GONE)
}

/// Whether an error message from a resumed turn indicates the provider's saved session can no longer
/// be continued (deleted/missing session, corrupted `tool_use`/`tool_result` transcript, context window
/// overflow, or missing Codex rollout) and must be reset to start fresh from Ringo's record.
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

/// Claude's tokens for this run, every model and subagent included. A resumed session's `modelUsage` is the whole
/// session's so far (a second turn read 452,900 where it used 433,179: the first turn's 19,721 again), so
/// `model_usage_since_last_result`, this run's alone, comes first (Claude Code 2.1.316). Without it `modelUsage` is
/// reported as the running total it is (`TokensSoFar`), so a resumed turn is not counted with the turns before it
/// again; `usage` is the last fallback. None when the result reports no count at all: unknown, not zero.
fn claude_tokens(e: &Value) -> Option<Note> {
    let sum = |models: &serde_json::Map<String, Value>| {
        let mut t = Tokens::default();
        for m in models.values() {
            t.add(Tokens {
                input: u(m, "inputTokens"),
                cache_write: u(m, "cacheCreationInputTokens"),
                cache_read: u(m, "cacheReadInputTokens"),
                output: u(m, "outputTokens"),
            });
        }
        t
    };
    // When it is there it is this run's whole count, an empty one (a run that made no model call) included.
    if let Some(run) = e.get("model_usage_since_last_result").and_then(Value::as_object) {
        return Some(Note::Tokens(sum(run)));
    }
    if let Some(total) = e.get("modelUsage").and_then(Value::as_object).filter(|m| !m.is_empty()) {
        return Some(Note::TokensSoFar(sum(total)));
    }
    let usage = e.get("usage").filter(|u| u.is_object())?;
    if !["input_tokens", "output_tokens"]
        .iter()
        .all(|k| usage.get(k).and_then(Value::as_u64).is_some())
    {
        return None;
    }
    Some(Note::Tokens(Tokens {
        input: u(usage, "input_tokens"),
        cache_write: u(usage, "cache_creation_input_tokens"),
        cache_read: u(usage, "cache_read_input_tokens"),
        output: u(usage, "output_tokens"),
    }))
}

#[cfg(test)]
mod tests {
    #[test]
    fn malformed_stream_lines_are_bounded_escaped_and_fatal() {
        use super::{Parser, Style};
        for (style, adapter) in [(Style::Claude, "claude"), (Style::Codex, "codex"), (Style::Agy, "agy")] {
            let mut parser = Parser::new(style);
            parser.line("");
            parser.line(&format!("\x1b[31m{}", "x".repeat(1000)));
            let reason = parser.finish().unwrap_err();
            assert!(reason.starts_with(&format!("{adapter} line 2 is not a JSON event")));
            assert!(
                reason.contains(r"\u{1b}") && reason.contains('…') && reason.len() < 200,
                "{reason}"
            );
        }
    }

    use super::*;
    use serde_json::json;

    fn run(style: Style, lines: &[&str]) -> (Parser, Vec<Note>) {
        let mut p = Parser::new(style);
        let notes = lines.iter().flat_map(|l| p.line(l)).collect();
        (p, notes)
    }

    #[test]
    fn the_gist_of_a_crash_is_its_error_line_not_its_frames_or_footer() {
        let node = "/app/cli.js:10\n    throw e;\n    ^\n\nError: connect ECONNREFUSED 127.0.0.1:443\n    at TCPConnectWrap.afterConnect (node:net:1555:16)\n\nNode.js v22.1.0\n";
        assert_eq!(
            stderr_gist(node).as_deref(),
            Some("Error: connect ECONNREFUSED 127.0.0.1:443")
        );
        let python = "Traceback (most recent call last):\n  File \"x.py\", line 1, in <module>\n    f()\n    ~^^\nValueError: bad input\n";
        assert_eq!(stderr_gist(python).as_deref(), Some("ValueError: bad input"));
        let rust = "thread 'main' panicked at src/main.rs:2:5:\nno config\nnote: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n";
        assert_eq!(stderr_gist(rust).as_deref(), Some("no config"));
        let traced = "thread 'main' panicked at src/main.rs:2:5:\nno config\nstack backtrace:\n   0: rust_begin_unwind\n             at /rustc/abc/library/std/src/panicking.rs:665:5\n   1: main::run\nnote: Some details are omitted, run with `RUST_BACKTRACE=full` for a verbose backtrace.\n";
        assert_eq!(
            stderr_gist(traced).as_deref(),
            Some("no config"),
            "the panic, not its backtrace"
        );
        let after = format!("{traced}Error: connection refused\n");
        assert_eq!(
            stderr_gist(&after).as_deref(),
            Some("Error: connection refused"),
            "a line after a backtrace counts"
        );
        assert_eq!(
            stderr_gist("404: not found\n").as_deref(),
            Some("404: not found"),
            "a number outside a backtrace is no frame"
        );
        assert_eq!(stderr_gist("  one line  \n\n").as_deref(), Some("one line"));
        assert_eq!(stderr_gist(" \n\n"), None);
    }

    #[test]
    fn only_a_reason_the_stream_gave_counts_as_explicit() {
        let (p, _) = run(Style::Claude, &[]);
        assert!(!p.failed_explicitly() && p.finish() == Err("no result event".into()));
        let (p, _) = run(
            Style::Claude,
            &[r#"{"type":"system","subtype":"init","session_id":"s","apiKeySource":"ANTHROPIC_API_KEY"}"#],
        );
        assert!(
            p.failed_explicitly(),
            "a refused API key is a reason of its own: {:?}",
            p.finish()
        );
    }

    #[test]
    fn claude_permission_requests() {
        // Shapes from Claude Code 2.1.316 with --permission-prompt-tool stdio.
        let bash = r#"{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","display_name":"Bash","input":{"command":"mkdir -p d && ls","description":"x"},"permission_suggestions":[{"type":"addRules","rules":[{"toolName":"Bash","ruleContent":"mkdir -p d && ls"}],"behavior":"allow","destination":"localSettings"},{"type":"setMode","mode":"acceptEdits","destination":"session"}]}}"#;
        let mcp = r#"{"type":"control_request","request_id":"r2","request":{"subtype":"can_use_tool","tool_name":"mcp__plugin_design_atlassian__getVisibleJiraProjects","display_name":"GetVisibleJiraProjects","input":{"cloudId":"c"},"permission_suggestions":[{"type":"addRules","rules":[{"toolName":"mcp__plugin_design_atlassian__getVisibleJiraProjects"}],"behavior":"allow","destination":"localSettings"}]}}"#;
        let bare = r#"{"type":"control_request","request_id":"r3","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"make"}}}"#;
        let other = r#"{"type":"control_request","request_id":"r4","request":{"subtype":"hook_callback"}}"#;
        let (_, notes) = run(Style::Claude, &[bash, mcp, bare, other]);
        let asked: Vec<&Permission> = notes
            .iter()
            .filter_map(|n| match n {
                Note::Permission(p) => Some(p),
                _ => None,
            })
            .collect();
        assert_eq!(
            (asked[0].id.as_str(), asked[0].what.as_str(), asked[0].rule.as_str()),
            ("r1", "Bash mkdir -p d && ls", "Bash(mkdir -p d && ls)")
        );
        assert_eq!(
            asked[0].input["description"], "x",
            "the input goes back exactly as sent"
        );
        assert_eq!(
            (asked[1].what.as_str(), asked[1].rule.as_str()),
            (
                "GetVisibleJiraProjects {\"cloudId\":\"c\"}",
                "mcp__plugin_design_atlassian__getVisibleJiraProjects"
            )
        );
        assert_eq!(asked[2].rule, "Bash(make)", "no suggestion: the exact command");
        assert!(notes.contains(&Note::Unserved("r4".into())));
    }

    // Shapes taken from real codex-cli 0.165.0 `app-server` output (ids shortened, fields trimmed).
    const CODEX: &[&str] = &[
        r#"{"id":1,"result":{"userAgent":"ringo/0.165.0"}}"#,
        r#"{"method":"configWarning","params":{"summary":"Ignored unsupported project-local config keys"}}"#,
        r#"{"id":2,"result":{"thread":{"id":"01a1"},"sandbox":{"type":"workspaceWrite"}}}"#,
        r#"{"id":3,"result":{"turn":{"id":"u1","items":[],"status":"inProgress"}}}"#,
        r#"{"method":"item/started","params":{"threadId":"01a1","turnId":"u1","item":{"type":"commandExecution","id":"c1","command":"/bin/zsh -lc 'ls'","status":"inProgress","exitCode":null}}}"#,
        r#"{"method":"item/completed","params":{"threadId":"01a1","turnId":"u1","item":{"type":"commandExecution","id":"c1","command":"/bin/zsh -lc 'ls'","status":"completed","exitCode":0}}}"#,
        r#"{"method":"item/started","params":{"threadId":"01a1","turnId":"u1","item":{"type":"fileChange","id":"f1","changes":[{"path":"/w/solution.py","kind":{"type":"update"},"diff":""}],"status":"inProgress"}}}"#,
        r#"{"method":"item/completed","params":{"threadId":"01a1","turnId":"u1","item":{"type":"fileChange","id":"f1","changes":[{"path":"/w/solution.py","kind":{"type":"update"},"diff":""}],"status":"completed"}}}"#,
        r#"{"method":"item/agentMessage/delta","params":{"threadId":"01a1","turnId":"u1","itemId":"m1","delta":"Done: "}}"#,
        r#"{"method":"item/agentMessage/delta","params":{"threadId":"02b2","turnId":"u9","itemId":"m9","delta":"a subagent's words"}}"#,
        r#"{"method":"item/agentMessage/delta","params":{"threadId":"01a1","turnId":"u1","itemId":"m1","delta":"fixed it."}}"#,
        r#"{"method":"item/completed","params":{"threadId":"01a1","turnId":"u1","item":{"type":"agentMessage","id":"m1","text":"Done: fixed it.","phase":null}}}"#,
        r#"{"method":"thread/tokenUsage/updated","params":{"threadId":"01a1","turnId":"u1","tokenUsage":{"total":{"totalTokens":39523,"inputTokens":38852,"cachedInputTokens":35456,"cacheWriteInputTokens":0,"outputTokens":671,"reasoningOutputTokens":0},"last":{"totalTokens":39523,"inputTokens":38852,"cachedInputTokens":35456,"cacheWriteInputTokens":0,"outputTokens":671,"reasoningOutputTokens":0}}}}"#,
        r#"{"method":"turn/completed","params":{"threadId":"01a1","turn":{"id":"u1","items":[],"status":"completed","error":null}}}"#,
    ];

    #[test]
    fn lines_sent_while_a_turn_works() {
        // Claude Code 2.1.316 with --replay-user-messages: the turn's own message echoes first; the owner's line
        // echoes when Claude takes it in, with its next tool result or, when none comes, after the result
        let replay = r#"{"type":"user","isReplay":true,"message":{"role":"user","content":[{"type":"text","text":"x"}]},"parent_tool_use_id":null}"#;
        let call = r#"{"type":"assistant","message":{"id":"a1","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"sleep 8"}}]},"parent_tool_use_id":null}"#;
        let result = r#"{"type":"result","subtype":"success","is_error":false,"result":"first\n\nKIWI"}"#;
        let (taken, _) = run(Style::Claude, &[replay, call, replay, result]);
        assert!(
            taken.settled(1) && !taken.settled(2),
            "taken with the tool result: one result answers both"
        );
        let (mut late, _) = run(Style::Claude, &[replay, call, result]);
        assert!(
            late.settled(0) && !late.settled(1),
            "its result is in, but the owner's line is not taken yet"
        );
        late.line(replay);
        assert!(!late.settled(1), "taken after the result: a run of its own answers it");
        late.line(result);
        assert!(late.settled(1) && late.finish().is_ok(), "two results are one turn");
        // Codex 0.166.0: turn/start answers with the turn's id, which turn/steer names; a refused steer (the turn
        // had ended) is not the turn failing
        let (mut p, notes) = run(Style::Codex, CODEX);
        assert!(notes.contains(&Note::Turn {
            thread: "01a1".into(),
            turn: "u1".into()
        }));
        assert!(p.settled(0) && !p.settled(2));
        assert_eq!(p.line(r#"{"id":100,"result":{"turnId":"u1"}}"#), []);
        assert_eq!(
            p.line(r#"{"id":101,"error":{"code":-32600,"message":"no active turn to steer"}}"#),
            [Note::Refused(1)]
        );
        assert!(p.settled(2) && p.finish().is_ok());
    }

    #[test]
    fn codex_turn() {
        let mut p = Parser::new(Style::Codex).with_turn(serde_json::json!({"id": 3, "method": "turn/start",
            "params": {"input": [{"type": "text", "text": "fix it"}]}}));
        let mut notes = Vec::new();
        let mut writes = Vec::new();
        for line in CODEX {
            notes.extend(p.line(line));
            writes.extend(p.take_writes());
        }
        assert_eq!(p.finish(), Ok(()));
        assert_eq!(p.reply(), "Done: fixed it.");
        // the turn goes in once the thread is known
        assert_eq!(
            writes,
            [
                r#"{"id":3,"method":"turn/start","params":{"input":[{"type":"text","text":"fix it"}],"threadId":"01a1"}}"#
            ]
        );
        assert!(notes.contains(&Note::Session("01a1".into())));
        assert!(notes.contains(&Note::Activity {
            node: None,
            text: "editing solution.py".into()
        }));
        assert!(notes.contains(&Note::Touched("/w/solution.py".into())));
        assert!(
            notes.contains(&Note::Step("Edit solution.py".into())),
            "a change without a diff names its file"
        );
        assert!(notes.contains(&Note::Tokens(Tokens {
            input: 3396,
            cache_read: 35456,
            cache_write: 0,
            output: 671
        })));
        // the reply streams, the subagent's words stay out of it, and the whole reply replaces the pieces
        let said: Vec<&Note> = notes
            .iter()
            .filter(|n| matches!(n, Note::Partial(_) | Note::Reply(_)))
            .collect();
        assert_eq!(
            said,
            [
                &Note::Partial("Done: ".into()),
                &Note::Partial("fixed it.".into()),
                &Note::Reply("Done: fixed it.".into())
            ]
        );
        assert!(notes.contains(&Note::Log(
            "warning: Ignored unsupported project-local config keys".into()
        )));
        // a command is one line once it ran; its exit code only when it failed
        assert!(
            notes.contains(&Note::Step("$ ls".into())),
            "without the shell Codex runs it in"
        );
        let failed = r#"{"method":"item/completed","params":{"item":{"type":"commandExecution","command":"make test","exitCode":2,"status":"failed"}}}"#;
        assert_eq!(
            run(Style::Codex, &[failed]).1,
            [Note::Step("✗ $ make test · exit 2".into()), Note::Ran],
            "a command may have written files it does not name"
        );
        // a request of the server's own is refused at once, so the turn never waits on it
        let mut p = Parser::new(Style::Codex);
        p.line(r#"{"id":7,"method":"item/commandExecution/requestApproval","params":{"threadId":"01a1"}}"#);
        assert_eq!(
            p.take_writes(),
            [r#"{"id":7,"error":{"code":-32601,"message":"Ringo does not serve this request"}}"#]
        );
    }

    #[test]
    fn claude_tool_calls_show_once_with_what_came_of_them() {
        let call = |id: &str, name: &str, input: &str| {
            format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"{id}","name":"{name}","input":{input}}}]}},"parent_tool_use_id":null}}"#
            )
        };
        let result = |id: &str, content: &str, error: bool| {
            format!(
                r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"{id}","content":{content},"is_error":{error}}}]}},"parent_tool_use_id":null}}"#
            )
        };
        let lines = [
            call("g", "Grep", r#"{"pattern":"fn parse","path":"/w/src/"}"#),
            call("r", "Read", r#"{"file_path":"/w/src/a.rs"}"#),
            call("b", "Bash", r#"{"command":"cargo test"}"#),
            call("e", "Edit", r#"{"file_path":"/w/src/a.rs"}"#),
            result("r", r#""1\tuse x;\n2\tfn a() {}""#, false),
            result("g", r#"[{"type":"text","text":"Found 3 files\nsrc/a.rs"}]"#, false),
            result(
                "b",
                r#""<tool_use_error>Permission to use Bash has been denied.</tool_use_error>""#,
                true,
            ),
            CLAUDE[6].to_string(),
        ];
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let shown: Vec<Note> = run(Style::Claude, &lines)
            .1
            .into_iter()
            .filter(|n| matches!(n, Note::Step(_) | Note::Looked { .. }))
            .collect();
        assert_eq!(
            shown,
            [
                // a read and a search that went through are counted, each with its log line
                Note::Looked {
                    kind: "read",
                    text: "Read a.rs · 2 lines".into()
                },
                Note::Looked {
                    kind: "search",
                    text: "Grep fn parse in src · Found 3 files".into()
                },
                Note::Step("✗ $ cargo test · Permission to use Bash has been denied.".into()),
                Note::Step("◌ Edit a.rs".into()), // no result before the turn ended
            ]
        );
        // a connector call marks the turn, so its follow-up keeps the connectors; nothing else does
        let connector = |name: &str| {
            run(Style::Claude, &[&call("m", name, "{}")])
                .1
                .contains(&Note::Connector)
        };
        assert!(connector("mcp__claude_ai_ClickUp__clickup_filter_tasks") && !connector("Read"));
        let codex_mcp = r#"{"method":"item/started","params":{"item":{"type":"mcpToolCall","id":"m1","server":"codex_apps","tool":"gmail_search"}}}"#;
        assert!(run(Style::Codex, &[codex_mcp]).1.contains(&Note::Connector));
        let limited = [
            call("l", "Grep", r#"{"pattern":"x"}"#),
            result("l", r#""Found 50 files limit: 50, offset: 0\na.rs""#, false),
        ];
        let limited: Vec<&str> = limited.iter().map(String::as_str).collect();
        let shown: Vec<Note> = run(Style::Claude, &limited)
            .1
            .into_iter()
            .filter(|n| matches!(n, Note::Looked { .. }))
            .collect();
        assert_eq!(
            shown,
            [Note::Looked {
                kind: "search",
                text: "Grep x · Found 50 files (limit 50)".into()
            }]
        );
    }

    #[test]
    fn steps_read_as_what_they_did_and_edits_show_their_lines() {
        let call = |id: &str, name: &str, input: serde_json::Value| {
            serde_json::json!({"type": "assistant",
            "message": {"content": [{"type": "tool_use", "id": id, "name": name, "input": input}]},
            "parent_tool_use_id": null})
            .to_string()
        };
        let done = |id: &str, content: serde_json::Value| {
            serde_json::json!({"type": "user", "message": {"content": [
            {"type": "tool_result", "tool_use_id": id, "content": content, "is_error": false}]}, "parent_tool_use_id": null}).to_string()
        };
        let lines = [
            call(
                "b",
                "Bash",
                serde_json::json!({"command": "cd /w && npm test -- --run 2>&1 | tail -5", "description": "Run the tests"}),
            ),
            done("b", "ok".into()),
            call(
                "e",
                "Edit",
                serde_json::json!({"file_path": "/w/a.rs", "old_string": "fn a() {\n    let x = 1;\n    x\n}",
                                                 "new_string": "fn a() {\n    let x = 2;\n    x\n}"}),
            ),
            done("e", "ok".into()),
            call(
                "w",
                "Write",
                serde_json::json!({"file_path": "/w/b.rs", "content": "1\n2\n3\n4\n5\n6"}),
            ),
            done("w", "ok".into()),
            call("i", "Read", serde_json::json!({"file_path": "/w/shot.png"})),
            done("i", serde_json::json!([{"type": "image", "source": {}}])),
            CLAUDE[6].to_string(),
        ];
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let shown: Vec<Note> = run(Style::Claude, &lines)
            .1
            .into_iter()
            .filter(|n| matches!(n, Note::Step(_) | Note::Looked { .. }))
            .collect();
        assert_eq!(
            shown,
            [
                Note::Step("Run the tests".into()), // Claude's own words for the command, not the shell line
                Note::Step("Edit a.rs · +1 −1\n- let x = 1;\n+ let x = 2;".into()), // the lines it changed, without their shared indent
                Note::Step("Write b.rs · 6 lines\n+ 1\n+ 2\n+ 3\n+ 4\n… 2 more lines".into()),
                Note::Looked {
                    kind: "read",
                    text: "Read shot.png · image".into()
                },
            ]
        );
        // Codex: a command that only looked is counted; another reads without its shell; a change shows its diff
        let codex = [
            r#"{"method":"item/completed","params":{"item":{"type":"commandExecution","command":"/bin/zsh -lc 'sed -n 1,40p a.rs'","exitCode":0,"status":"completed","commandActions":[{"type":"read","command":"sed -n 1,40p a.rs","name":"a.rs","path":"/w/a.rs"}]}}}"#,
            r#"{"method":"item/completed","params":{"item":{"type":"commandExecution","command":"/bin/zsh -lc 'cargo test'","exitCode":0,"status":"completed","commandActions":[{"type":"unknown","command":"cargo test"}]}}}"#,
            r#"{"method":"item/completed","params":{"item":{"type":"fileChange","id":"f","status":"completed","changes":[{"path":"/w/a.rs","kind":{"type":"update","move_path":null},"diff":"--- a/a.rs\n+++ b/a.rs\n@@ -1,3 +1,3 @@\n fn a() {\n-    1\n+    2\n }\n"},{"path":"/w/n.rs","kind":{"type":"add"},"diff":"one\ntwo\n"}]}}}"#,
        ];
        let notes: Vec<Note> = codex.iter().flat_map(|l| Parser::new(Style::Codex).line(l)).collect();
        assert_eq!(
            notes,
            [
                Note::Looked {
                    kind: "read",
                    text: "read a.rs".into()
                }, // only looked: no Ran
                Note::Read("/w/a.rs".into()), // and the file it read is the working set
                Note::Step("$ cargo test".into()),
                Note::Ran,
                Note::Step("Edit a.rs · +1 −1\n- 1\n+ 2".into()),
                Note::Step("Write n.rs · 2 lines\n+ one\n+ two".into()),
            ]
        );
        // a changed line whose text starts with -- or ++ counts; a new file with an @@ line is still content; a
        // failed change is marked failed even when it names no file
        let change = |kind: &str, diff: &str, status: &str| {
            serde_json::json!({"method": "item/completed", "params": {"item": {
            "type": "fileChange", "status": status, "changes": if diff.is_empty() { serde_json::json!([]) } else {
                serde_json::json!([{"path": "/w/q.sql", "kind": {"type": kind}, "diff": diff}]) }}}})
            .to_string()
        };
        let step = |line: String| Parser::new(Style::Codex).line(&line);
        assert_eq!(
            step(change(
                "update",
                "--- a/q.sql\n+++ b/q.sql\n@@ -1,2 +1,2 @@\n--- old note\n+++i;\n select 1;\n",
                "completed"
            )),
            [Note::Step("Edit q.sql · +1 −1\n- -- old note\n+ ++i;".into())]
        );
        assert_eq!(
            step(change("add", "notes\n@@ -1 +1 @@\n-x\n", "completed")),
            [Note::Step("Write q.sql · 3 lines\n+ notes\n+ @@ -1 +1 @@\n+ -x".into())]
        );
        assert_eq!(step(change("update", "", "failed")), [Note::Step("✗ edit".into())]);
    }

    #[test]
    fn the_files_a_turn_read_are_noted() {
        // Codex: a read action that went through names its file; a failed command's does not; a command without a path
        let read = |code: i64, path: &str| {
            format!(
                r#"{{"method":"item/completed","params":{{"item":{{"type":"commandExecution","command":"sed -n 1,9p a.rs","exitCode":{code},"status":"completed","commandActions":[{{"type":"read","command":"sed -n 1,9p a.rs","name":"a.rs","path":"{path}"}}]}}}}}}"#
            )
        };
        let notes = |line: String| Parser::new(Style::Codex).line(&line);
        assert!(notes(read(0, "/w/a.rs")).contains(&Note::Read("/w/a.rs".into())));
        assert!(
            !notes(read(1, "/w/a.rs")).iter().any(|n| matches!(n, Note::Read(_))),
            "a failed command read nothing we know"
        );
        assert!(
            !notes(read(0, "")).iter().any(|n| matches!(n, Note::Read(_))),
            "no path, no file"
        );
        // Claude: Read and NotebookRead name their file; an edit is Touched, not Read
        let call = |name: &str, input: &str| {
            format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"t","name":"{name}","input":{input}}}]}},"parent_tool_use_id":null}}"#
            )
        };
        let (r, n, e) = (
            call("Read", r#"{"file_path":"/w/src/a.rs"}"#),
            call("NotebookRead", r#"{"notebook_path":"/w/n.ipynb"}"#),
            call("Edit", r#"{"file_path":"/w/src/b.rs"}"#),
        );
        let claude = run(Style::Claude, &[r.as_str(), n.as_str(), e.as_str()]).1;
        let read_notes: Vec<&Note> = claude.iter().filter(|n| matches!(n, Note::Read(_))).collect();
        assert_eq!(
            read_notes,
            [&Note::Read("/w/src/a.rs".into()), &Note::Read("/w/n.ipynb".into())]
        );
        assert!(claude.contains(&Note::Touched("/w/src/b.rs".into())));
    }

    #[test]
    fn a_claude_turn_counts_its_tokens_as_it_goes() {
        // One API message arrives as one event per content block, each carrying the message's usage: it counts once.
        let event = |id: &str, out: u64| {
            format!(
                r#"{{"type":"assistant","message":{{"id":"{id}","content":[],"usage":{{"input_tokens":2,"cache_creation_input_tokens":100,"cache_read_input_tokens":1000,"output_tokens":{out}}}}},"parent_tool_use_id":null}}"#
            )
        };
        let lines = [event("m1", 5), event("m1", 5), event("m2", 3), event("m2", 9)];
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let live: Vec<u64> = run(Style::Claude, &lines)
            .1
            .into_iter()
            .filter_map(|n| if let Note::Live(t) = n { Some(t.total()) } else { None })
            .collect();
        assert_eq!(live, [1107, 1107, 2212, 2218]);
        let context: Vec<u64> = run(Style::Claude, &lines)
            .1
            .into_iter()
            .filter_map(|n| if let Note::Context(n) = n { Some(n) } else { None })
            .collect();
        assert_eq!(
            context.last(),
            Some(&1111),
            "the latest call's window, not the turn's sum"
        );
        let sub = event("m3", 1).replace(r#""parent_tool_use_id":null"#, r#""parent_tool_use_id":"toolu_1""#);
        assert!(
            !run(Style::Claude, &[sub.as_str()])
                .1
                .iter()
                .any(|n| matches!(n, Note::Context(_))),
            "nor a subagent's"
        );
        assert!(
            run(Style::Codex, &[CODEX[12]]).1.contains(&Note::Context(38852 + 671)),
            "codex: its last call"
        );
    }

    #[test]
    fn codex_fails_closed() {
        let (p, _) = run(Style::Codex, &CODEX[..13]); // no turn/completed
        assert!(p.finish().is_err());
        let (p, notes) = run(Style::Codex, &[CODEX[2], "not json", CODEX[11], CODEX[13]]);
        assert!(p.finish().is_err() && notes.iter().any(|n| matches!(n, Note::Fail(_))));
        let failed = r#"{"method":"turn/completed","params":{"threadId":"01a1","turn":{"id":"u1","items":[],"status":"failed","error":{"message":"usage limit"}}}}"#;
        assert!(
            run(Style::Codex, &[CODEX[2], failed])
                .0
                .finish()
                .unwrap_err()
                .contains("usage limit")
        );
        let refused = r#"{"id":2,"error":{"code":-32603,"message":"thread/resume failed: no rollout"}}"#;
        assert!(
            run(Style::Codex, &[refused])
                .0
                .finish()
                .unwrap_err()
                .contains("no rollout")
        );
        // a retried stream error is only logged; one that is not retried ends the turn
        let retry = r#"{"method":"error","params":{"threadId":"01a1","willRetry":true,"error":{"message":"stream disconnected"}}}"#;
        let (p, notes) = run(Style::Codex, &[CODEX[2], retry, CODEX[11], CODEX[13]]);
        assert_eq!(p.finish(), Ok(()));
        assert!(notes.contains(&Note::Log("retrying: stream disconnected".into())));
        let fatal = retry.replace("true", "false");
        assert!(
            run(Style::Codex, &[CODEX[2], &fatal])
                .0
                .finish()
                .unwrap_err()
                .contains("stream disconnected")
        );
    }

    #[test]
    fn a_resumed_claude_turn_counts_its_own_tokens_and_reports_the_plan() {
        // A second turn of one session: modelUsage is the session's so far, model_usage_since_last_result this run's.
        let result = r#"{"type":"result","subtype":"success","is_error":false,"result":"ok","usage":{"input_tokens":24,"cache_creation_input_tokens":1,"cache_read_input_tokens":2,"output_tokens":10630},"modelUsage":{"claude-opus-5-5":{"inputTokens":26,"outputTokens":13070,"cacheReadInputTokens":3,"cacheCreationInputTokens":1}},"model_usage_since_last_result":{"claude-opus-5-5":{"inputTokens":24,"outputTokens":10630,"cacheReadInputTokens":2,"cacheCreationInputTokens":1}}}"#;
        let limits = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","unifiedWindows":{"five_hour":{"utilization":0.21,"resetsAt":1793332800}}}}"#;
        let (_, notes) = run(Style::Claude, &[CLAUDE[0], limits, result]);
        assert!(
            notes.contains(&Note::Tokens(Tokens {
                input: 24,
                cache_write: 1,
                cache_read: 2,
                output: 10630
            })),
            "{notes:?}"
        );
        assert!(
            notes
                .iter()
                .any(|n| matches!(n, Note::Limits(i) if i["unifiedWindows"]["five_hour"]["utilization"] == 0.21))
        );
        // a resumed run that made no model call: an empty per-run count is zero, not the whole session's again
        let none = r#"{"type":"result","subtype":"success","is_error":false,"result":"ok","modelUsage":{"m":{"inputTokens":26,"outputTokens":13070}},"model_usage_since_last_result":{}}"#;
        assert!(
            run(Style::Claude, &[CLAUDE[0], none])
                .1
                .contains(&Note::Tokens(Tokens::default()))
        );
        // older Claude Code without the per-run field: modelUsage, said to be the running total it is
        let old = r#"{"type":"result","subtype":"success","is_error":false,"result":"ok","modelUsage":{"m":{"inputTokens":5,"outputTokens":6}}}"#;
        assert!(
            run(Style::Claude, &[CLAUDE[0], old])
                .1
                .contains(&Note::TokensSoFar(Tokens {
                    input: 5,
                    output: 6,
                    ..Tokens::default()
                }))
        );
    }

    #[test]
    fn a_codex_turn_that_fails_or_stops_still_counts_what_it_used() {
        let usage = CODEX[12]; // thread/tokenUsage/updated
        let failed = r#"{"method":"turn/completed","params":{"threadId":"01a1","turn":{"id":"u1","items":[],"status":"failed","error":{"message":"usage limit"}}}}"#;
        for lines in [&[CODEX[2], usage, failed][..], &[CODEX[2], usage][..]] {
            // failed; stopped before turn/completed
            let (mut p, notes) = run(Style::Codex, lines);
            assert!(!notes.iter().any(|n| matches!(n, Note::Tokens(_))));
            assert_eq!(
                p.leftover(),
                [Note::Tokens(Tokens {
                    input: 3396,
                    cache_read: 35456,
                    cache_write: 0,
                    output: 671
                })]
            );
            assert!(p.leftover().is_empty(), "counted once");
        }
        let (mut p, _) = run(Style::Codex, CODEX);
        assert!(
            p.leftover().is_empty(),
            "a completed turn was counted at turn/completed"
        );
    }

    #[test]
    fn the_agents_cli_version_is_read_from_what_it_already_sends() {
        let codex = r#"{"id":1,"result":{"userAgent":"codex_cli_rs/0.170.0 (Ubuntu 22.04.5; x86_64) WSL (ringo; 1)"}}"#;
        assert_eq!(run(Style::Codex, &[codex]).1, vec![Note::CliVersion("0.170.0".into())]);
        // the existing fixture's answer carries one too; an answer with none says nothing
        assert_eq!(
            run(Style::Codex, &[CODEX[0]]).1,
            vec![Note::CliVersion("0.165.0".into())]
        );
        assert!(run(Style::Codex, &[r#"{"id":1,"result":{}}"#]).1.is_empty());
        assert!(
            run(Style::Codex, &[r#"{"id":1,"result":{"userAgent":"weird"}}"#])
                .1
                .is_empty()
        );
        let claude = r#"{"type":"system","subtype":"init","session_id":"s","apiKeySource":"none","claude_code_version":"2.1.330","model":"m"}"#;
        let notes = run(Style::Claude, &[claude]).1;
        assert!(notes.contains(&Note::CliVersion("2.1.330".into())), "{notes:?}");
        // a Claude init without the field (older builds), and agy (its stream names no version): nothing
        assert!(
            !run(
                Style::Claude,
                &[r#"{"type":"system","subtype":"init","session_id":"s","apiKeySource":"none"}"#]
            )
            .1
            .iter()
            .any(|n| matches!(n, Note::CliVersion(_)))
        );
        assert!(
            !run(
                Style::Agy,
                &[r#"{"event":"init","conversation_id":"c","init":{"cwd":"/w"}}"#]
            )
            .1
            .iter()
            .any(|n| matches!(n, Note::CliVersion(_)))
        );
    }

    #[test]
    fn codex_subagents() {
        let spawn = r#"{"method":"item/completed","params":{"item":{"type":"collabAgentToolCall","tool":"spawnAgent","prompt":"audit parser","receiverThreadIds":["t2"],"agentsStates":{"t2":{"status":"running"}}}}}"#;
        let end = r#"{"method":"item/completed","params":{"item":{"type":"collabAgentToolCall","tool":"wait","receiverThreadIds":["t2"],"agentsStates":{"t2":{"status":"completed"}}}}}"#;
        let (_, notes) = run(Style::Codex, &[spawn, end]);
        assert_eq!(notes.iter().filter(|n| matches!(n, Note::Subagent { .. })).count(), 1);
        assert!(notes.contains(&Note::Subagent {
            id: "t2".into(),
            label: "audit parser".into()
        }));
        assert!(notes.contains(&Note::SubagentEnd {
            id: "t2".into(),
            ok: true
        }));
    }

    // Shapes taken from real Claude Code 2.1.312 stream-json output; the subagent lines follow its
    // parent_tool_use_id convention.
    const CLAUDE: &[&str] = &[
        r#"{"type":"system","subtype":"init","session_id":"6d74","apiKeySource":"none","tools":["Task","Read"]}"#,
        r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"tu1","name":"Task","input":{"subagent_type":"Explore","description":"find callers","prompt":"..."}}]},"parent_tool_use_id":null}"#,
        r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"tu2","name":"Grep","input":{"pattern":"fn parse"}}]},"parent_tool_use_id":"tu1"}"#,
        r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tu1","content":"found 3"}]},"parent_tool_use_id":null}"#,
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"OK"}]},"parent_tool_use_id":null}"#,
        r#"{"type":"rate_limit_event"}"#,
        r#"{"type":"result","subtype":"success","is_error":false,"result":"OK","session_id":"6d74","usage":{"input_tokens":2,"cache_creation_input_tokens":5181,"cache_read_input_tokens":11382,"output_tokens":4},"modelUsage":{"claude-opus-5-5":{"inputTokens":2,"outputTokens":4,"cacheReadInputTokens":11382,"cacheCreationInputTokens":5181}}}"#,
    ];

    #[test]
    fn claude_turn_with_subagent() {
        let (p, notes) = run(Style::Claude, CLAUDE);
        assert_eq!(p.finish(), Ok(()));
        assert_eq!(p.reply(), "OK");
        assert!(notes.contains(&Note::Subagent {
            id: "tu1".into(),
            label: "Explore: find callers".into()
        }));
        assert!(notes.contains(&Note::Activity {
            node: Some("tu1".into()),
            text: "Grep fn parse".into()
        }));
        assert!(notes.contains(&Note::SubagentEnd {
            id: "tu1".into(),
            ok: true
        }));
        assert!(notes.contains(&Note::TokensSoFar(Tokens {
            input: 2,
            cache_write: 5181,
            cache_read: 11382,
            output: 4
        })));
    }

    #[test]
    fn replies_stream_as_they_are_written() {
        // Shapes from the Agent SDK's streaming docs: text deltas of the main conversation, then the whole block.
        let delta = |text: &str, parent: &str| {
            format!(
                r#"{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"{text}"}}}},"parent_tool_use_id":{parent}}}"#
            )
        };
        let input = r#"{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{"}}}"#;
        let whole = r#"{"type":"assistant","message":{"id":"m","content":[{"type":"text","text":"Hello"}]},"parent_tool_use_id":null}"#;
        let lines = [
            delta("Hel", "null"),
            delta("lo", "null"),
            input.to_string(),
            delta("x", "\"tu1\""),
            whole.to_string(),
        ];
        let notes = run(Style::Claude, &lines.iter().map(String::as_str).collect::<Vec<_>>()).1;
        let shown: Vec<&Note> = notes
            .iter()
            .filter(|n| matches!(n, Note::Partial(_) | Note::Reply(_)))
            .collect();
        assert_eq!(
            shown,
            [
                &Note::Partial("Hel".into()),
                &Note::Partial("lo".into()),
                &Note::Reply("Hello".into())
            ],
            "tool input and a subagent's text are not the reply"
        );
        let agy = r#"{"event":"step_update","step_update":{"state":"ACTIVE","step_type":"agent_response","text_delta":"Fix"}}"#;
        assert!(run(Style::Agy, &[agy]).1.contains(&Note::Partial("Fix".into())));
    }

    #[test]
    fn the_row_says_what_claude_does_before_a_block_is_whole() {
        // Shapes from Claude Code 2.1.316 (a real turn: a request, 12 s of thinking, then a tool call written in 136
        // pieces): each shows as the turn's activity while it happens, not once the block ends.
        let se = |event: &str, parent: &str| {
            format!(r#"{{"type":"stream_event","event":{event},"parent_tool_use_id":{parent}}}"#)
        };
        let piece = |json: &str| {
            se(
                &format!(
                    r#"{{"type":"content_block_delta","index":1,"delta":{{"type":"input_json_delta","partial_json":"{json}"}}}}"#
                ),
                "null",
            )
        };
        let big = "x".repeat(600);
        let lines = [
            r#"{"type":"system","subtype":"status","status":"requesting"}"#.to_string(),
            se(
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
                "null",
            ),
            r#"{"type":"system","subtype":"thinking_tokens","estimated_tokens":1300,"estimated_tokens_delta":150}"#
                .to_string(),
            se(
                r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t","name":"Write","input":{}}}"#,
                "null",
            ),
            piece(&big),
            piece(&big),
            piece(&big),
            se(r#"{"type":"content_block_stop","index":1}"#, "null"),
            piece(&big), // a piece of no open call: nothing
            se(
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
                "\"tu1\"",
            ),
        ];
        let notes = run(Style::Claude, &lines.iter().map(String::as_str).collect::<Vec<_>>()).1;
        let rows: Vec<&str> = notes
            .iter()
            .filter_map(|n| match n {
                Note::Activity { node: None, text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            rows,
            [
                "thinking",
                "thinking",
                "thinking (~1.3k tokens)",
                "Write",
                "Write (1.2k characters so far)"
            ],
            "the input's size shows once per 1k characters; a subagent's blocks are not the turn's"
        );
    }

    #[test]
    fn a_refused_read_is_said_to_the_owner_once() {
        let call = |id: &str| {
            format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"{id}","name":"Bash","input":{{"command":"ls ~/Library"}}}}]}},"parent_tool_use_id":null}}"#
            )
        };
        let result = |id: &str| {
            format!(
                r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"{id}","content":"ls: Chrome: Operation not permitted\ntotal 0","is_error":false}}]}},"parent_tool_use_id":null}}"#
            )
        };
        let lines = [call("a"), result("a"), call("b"), result("b")];
        let notes = run(Style::Claude, &lines.iter().map(String::as_str).collect::<Vec<_>>()).1;
        let said = |notes: &[Note]| {
            notes
                .iter()
                .filter(|n| matches!(n, Note::Log(l) if l.contains("may still be there")))
                .count()
        };
        assert_eq!(said(&notes), 1, "once a turn: {notes:?}");
        let codex = r#"{"method":"item/completed","params":{"item":{"type":"commandExecution","command":"ls ~/Library/x","exitCode":1,"status":"failed","aggregatedOutput":"ls: x: Operation not permitted"}}}"#;
        assert_eq!(said(&run(Style::Codex, &[codex]).1), 1);
        let fine = r#"{"method":"item/completed","params":{"item":{"type":"commandExecution","command":"ls","exitCode":0,"status":"completed","aggregatedOutput":"a.rs"}}}"#;
        assert_eq!(said(&run(Style::Codex, &[fine]).1), 0);
    }

    #[test]
    fn a_compaction_is_logged() {
        // The shape the Agent SDK documents for `/compact` on a resumed session.
        let boundary = r#"{"type":"system","subtype":"compact_boundary","compact_metadata":{"trigger":"manual","pre_tokens":41230}}"#;
        // the size it held no longer holds: unknown (0) until the next turn's calls report it, or the size it says
        assert_eq!(
            run(Style::Claude, &[boundary]).1,
            [
                Note::Log("compacted the conversation (it held 41230 tokens)".into()),
                Note::Context(0),
                Note::Compacted
            ]
        );
        // a subagent's own compaction is logged but is not the root conversation's: no Compacted, no size change
        let sub = boundary.replace(
            r#""subtype":"compact_boundary","#,
            r#""subtype":"compact_boundary","parent_tool_use_id":"toolu_1","#,
        );
        let notes = run(Style::Claude, &[sub.as_str()]).1;
        assert!(
            !notes.contains(&Note::Compacted) && !notes.iter().any(|n| matches!(n, Note::Context(_))),
            "{notes:?}"
        );
        // Codex: the completed item on this turn's thread is the event; one on a subagent's thread is ignored
        let own = r#"{"method":"item/completed","params":{"threadId":"t-1","item":{"type":"contextCompaction"}}}"#;
        let other = r#"{"method":"item/completed","params":{"threadId":"t-sub","item":{"type":"contextCompaction"}}}"#;
        let start = r#"{"id":2,"result":{"thread":{"id":"t-1"}}}"#;
        let codex = run(Style::Codex, &[start, other, own]).1;
        assert_eq!(codex.iter().filter(|n| **n == Note::Compacted).count(), 1, "{codex:?}");
        assert!(!run(Style::Codex, &[start, other]).1.contains(&Note::Compacted));
        let sized = boundary.replace(r#""pre_tokens":41230"#, r#""pre_tokens":41230,"post_tokens":9100"#);
        assert!(run(Style::Claude, &[sized.as_str()]).1.contains(&Note::Context(9100)));
        let done = r#"{"type":"result","subtype":"success","is_error":false,"result":""}"#;
        let (p, _) = run(Style::Claude, &[boundary, done]);
        assert_eq!(p.finish(), Ok(()), "a compaction that says nothing is still done");
        let (p, _) = run(Style::Claude, &[done]);
        assert!(p.finish().is_err(), "any other turn without a reply fails closed");
        // while it runs, the row says so (Claude Code 2.1.317's status; Codex's item)
        let compacting = Note::Activity {
            node: None,
            text: "compacting the conversation".into(),
        };
        let claude = r#"{"type":"system","subtype":"status","status":"compacting","compact_output_chars":0}"#;
        assert_eq!(run(Style::Claude, &[claude]).1, std::slice::from_ref(&compacting));
        let codex = r#"{"method":"item/started","params":{"item":{"type":"contextCompaction","id":"c1"}}}"#;
        assert_eq!(run(Style::Codex, &[codex]).1, [compacting]);
    }

    #[test]
    fn claude_fails_closed() {
        let key = r#"{"type":"system","subtype":"init","session_id":"x","apiKeySource":"ANTHROPIC_API_KEY"}"#;
        let (p, notes) = run(Style::Claude, &[key]);
        assert!(p.finish().unwrap_err().contains("API key"));
        assert!(matches!(notes[0], Note::Fail(_)));
        let (p, _) = run(Style::Claude, &CLAUDE[..5]); // no result
        assert!(p.finish().is_err());
        let err = r#"{"type":"result","subtype":"error_max_turns","is_error":true,"result":""}"#;
        assert!(run(Style::Claude, &[CLAUDE[0], err]).0.finish().is_err());
    }

    // Shapes taken from real agy 1.4.11 stream-json output (paths shortened).
    const AGY: &[&str] = &[
        r#"{"event":"init","conversation_id":"bb23","init":{"cwd":"/w","tools":["view_file","edit_file"],"permission_mode":"request-review"}}"#,
        r#"{"event":"step_update","step_update":{"conversation_id":"bb23","step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"read_file","tool_info":{"name":"read_file","parameters":{"Path":"/w/calc.py"}}}}"#,
        r#"{"event":"step_update","step_update":{"conversation_id":"bb23","step_index":4,"state":"ERROR","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"ls -la"},"error":{"type":"TOOL_ERROR","message":"Permission denied for unsandboxed(ls -la). Matches user-configured deny rule."}}}}"#,
        r#"{"event":"step_update","step_update":{"conversation_id":"bb23","step_index":6,"state":"ACTIVE","step_type":"tool","tool_name":"edit_file","tool_info":{"name":"edit_file","parameters":{"Path":"/w/calc.py"}}}}"#,
        r#"{"event":"step_update","step_update":{"conversation_id":"bb23","step_index":9,"state":"ACTIVE","step_type":"agent_response","text_delta":"Fixed"}}"#,
        r#"{"event":"result","result":{"conversation_id":"bb23","status":"SUCCESS","response":"Fixed calc.py.","duration_seconds":12.1,"num_turns":1,"usage":{"input_tokens":37365,"output_tokens":827,"thinking_tokens":481,"cache_read_tokens":0,"total_tokens":38192}}}"#,
    ];

    #[test]
    fn agy_turn() {
        let (p, notes) = run(Style::Agy, AGY);
        assert_eq!(p.finish(), Ok(()));
        assert_eq!(p.reply(), "Fixed calc.py.");
        assert!(notes.contains(&Note::Session("bb23".into())));
        assert!(notes.contains(&Note::Activity {
            node: None,
            text: "edit_file calc.py".into()
        }));
        assert_eq!(
            notes
                .iter()
                .filter(|n| matches!(n, Note::Touched(_)))
                .collect::<Vec<_>>(),
            [&Note::Touched("/w/calc.py".into())]
        );
        assert!(
            notes
                .iter()
                .any(|n| matches!(n, Note::Step(l) if l.contains("run_command refused")))
        );
        assert!(
            notes.contains(&Note::Reply("Fixed calc.py.".into())),
            "the reply is in the conversation"
        );
        assert!(notes.contains(&Note::Tokens(Tokens {
            input: 37365,
            cache_read: 0,
            cache_write: 0,
            output: 827
        })));
    }

    #[test]
    fn codex_and_claude_count_one_call_per_model_request() {
        // the adaptive context policy expects a turn's calls from these: before, only agy and pipelines counted any
        let upd = |i: u64| {
            format!(
                r#"{{"method":"thread/tokenUsage/updated","params":{{"tokenUsage":{{"total":{{"inputTokens":{i},"outputTokens":1}},"last":{{"inputTokens":{i},"outputTokens":1}}}}}}}}"#
            )
        };
        let replay = r#"{"method":"thread/tokenUsage/updated","params":{"turnId":"OLD","tokenUsage":{"total":{"inputTokens":50,"outputTokens":1},"last":{"inputTokens":50,"outputTokens":1}}}}"#;
        let thread = r#"{"id":2,"result":{"thread":{"id":"T"}}}"#;
        let answer = r#"{"id":3,"result":{"turn":{"id":"U"}}}"#;
        let (_, notes) = run(Style::Codex, &[thread, replay, answer, &upd(100), &upd(100), &upd(250)]);
        assert_eq!(
            notes.iter().filter(|n| matches!(n, Note::Call)).count(),
            2,
            "a resumed thread's replay before the turn is none; a repeated total is the same call"
        );
        let msg = |id: &str, parent: &str, text: &str| {
            format!(
                r#"{{"type":"assistant","parent_tool_use_id":{parent},"message":{{"id":"{id}","usage":{{"input_tokens":5,"output_tokens":1}},"content":[{{"type":"text","text":"{text}"}}]}}}}"#
            )
        };
        let (_, notes) = run(
            Style::Claude,
            &[
                &msg("m1", "null", "a"),
                &msg("m1", "null", "b"),
                &msg("m2", "null", "c"),
                &msg("s1", r#""toolu_1""#, "sub"),
            ],
        );
        assert_eq!(
            notes.iter().filter(|n| matches!(n, Note::Call)).count(),
            2,
            "one per message, whatever its blocks; a subagent's calls are its own"
        );
    }

    #[test]
    fn each_call_reports_its_input_side_once() {
        let upd = |i: u64, last: u64| {
            format!(
                r#"{{"method":"thread/tokenUsage/updated","params":{{"tokenUsage":{{"total":{{"inputTokens":{i},"outputTokens":1}},"last":{{"inputTokens":{last},"outputTokens":1}}}}}}}}"#
            )
        };
        let replay = r#"{"method":"thread/tokenUsage/updated","params":{"turnId":"OLD","tokenUsage":{"total":{"inputTokens":50,"outputTokens":1},"last":{"inputTokens":50,"outputTokens":1}}}}"#;
        let thread = r#"{"id":2,"result":{"thread":{"id":"T"}}}"#;
        let answer = r#"{"id":3,"result":{"turn":{"id":"U"}}}"#;
        let inputs = |notes: &[Note]| {
            notes
                .iter()
                .filter_map(|n| if let Note::CallInput(x) = n { Some(*x) } else { None })
                .collect::<Vec<u64>>()
        };
        let calls = |notes: &[Note]| notes.iter().filter(|n| matches!(n, Note::Call)).count();
        let (_, notes) = run(
            Style::Codex,
            &[
                thread,
                &upd(40, 40),
                replay,
                answer,
                &upd(100, 100),
                &upd(100, 100),
                &upd(250, 150),
            ],
        );
        assert_eq!(
            inputs(&notes),
            [100, 150],
            "two distinct totals; a repeat, a replay and an update before the turn answer give none"
        );
        assert_eq!(inputs(&notes).len(), calls(&notes));
        let msg = |id: &str, parent: &str, cr: u64| {
            format!(
                r#"{{"type":"assistant","parent_tool_use_id":{parent},"message":{{"id":"{id}","usage":{{"input_tokens":5,"cache_read_input_tokens":{cr},"cache_creation_input_tokens":20,"output_tokens":1}},"content":[{{"type":"text","text":"x"}}]}}}}"#
            )
        };
        let (_, notes) = run(
            Style::Claude,
            &[
                &msg("m1", "null", 100),
                &msg("m1", "null", 100),
                &msg("s1", r#""toolu_1""#, 7),
            ],
        );
        assert_eq!(
            inputs(&notes),
            [125],
            "5 + 100 + 20 once for the message; a subagent's call is its own"
        );
        assert_eq!(inputs(&notes).len(), calls(&notes));
    }

    #[test]
    fn codex_tells_its_thread_usage_live() {
        // `thread/tokenUsage/updated` carries the thread's total so far, told live: before, a running codex turn
        // showed no count until turn/completed (measured 2026-11-14: real jobs to 14.8M tokens, one making 255
        // model calls that re-read ~176k cached tokens each with 3 compactions).
        let events = [
            r#"{"method":"thread/started","params":{"threadId":"t-1"}}"#,
            r#"{"method":"thread/tokenUsage/updated","params":{"threadId":"t-1","tokenUsage":{"total":{"inputTokens":150000,"cachedInputTokens":100000,"cacheWriteInputTokens":0,"outputTokens":500}}}}"#,
            r#"{"method":"thread/tokenUsage/updated","params":{"threadId":"t-1","tokenUsage":{"total":{"inputTokens":280000,"cachedInputTokens":200000,"cacheWriteInputTokens":0,"outputTokens":1000}}}}"#,
            r#"{"method":"item/completed","params":{"threadId":"t-1","item":{"type":"agentMessage","text":"done"}}}"#,
            r#"{"method":"turn/completed","params":{"threadId":"t-1","turn":{"status":"completed"}}}"#,
        ];
        let (p, notes) = run(Style::Codex, &events);
        assert_eq!(p.finish(), Ok(()));
        let live: Vec<Tokens> = notes
            .iter()
            .filter_map(|n| match n {
                Note::Live(t) => Some(*t),
                _ => None,
            })
            .collect();
        assert_eq!(
            live,
            [
                Tokens {
                    input: 50_000,
                    cache_read: 100_000,
                    cache_write: 0,
                    output: 500
                },
                Tokens {
                    input: 80_000,
                    cache_read: 200_000,
                    cache_write: 0,
                    output: 1_000
                }
            ],
            "the thread's total as each update lands (the shell takes a resumed thread's earlier turns off)"
        );
    }

    #[test]
    fn codex_compactions_reset_context_without_resetting_consumption() {
        let usage = |input, cached, output, last| {
            json!({"method": "thread/tokenUsage/updated", "params": {
                "tokenUsage": {"total": {"inputTokens": input, "cachedInputTokens": cached, "outputTokens": output},
                               "last": {"inputTokens": last, "outputTokens": 10}}
            }})
            .to_string()
        };
        let compact =
            json!({"method": "item/completed", "params": {"item": {"type": "contextCompaction"}}}).to_string();
        let events = [
            usage(65_000, 60_000, 10, 65_000),
            compact.clone(),
            usage(73_000, 62_000, 20, 8_000),
            usage(140_000, 124_000, 30, 67_000),
            compact,
            usage(148_000, 126_000, 40, 8_000),
            json!({"method": "item/completed", "params": {"item": {
                          "type": "agentMessage", "text": "done"}}})
            .to_string(),
            json!({"method": "turn/completed", "params": {"turn": {"status": "completed"}}}).to_string(),
        ];
        let (p, notes) = run(Style::Codex, &events.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(p.finish(), Ok(()));
        let context: Vec<u64> = notes
            .iter()
            .filter_map(|n| match n {
                Note::Context(n) => Some(*n),
                _ => None,
            })
            .collect();
        assert_eq!(context, [65_010, 0, 8_010, 67_010, 0, 8_010]);
        assert!(
            notes.contains(&Note::Tokens(Tokens {
                input: 22_000,
                cache_read: 126_000,
                cache_write: 0,
                output: 40
            })),
            "compaction reduces future context; already-consumed cached input is still counted"
        );
    }

    #[test]
    fn agy_reports_how_full_its_conversation_is() {
        // The latest call's read (uncached and cached) and its output, as the other adapters report theirs: before,
        // agy sent no fill at all, so its conversation was never started fresh whatever compaction was set.
        let events = [
            r#"{"event":"init","conversation_id":"c","init":{"cwd":"/w"}}"#,
            r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":1,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":3047,"cache_read_tokens":56462,"output_tokens":507}}}"#,
            r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":2,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":39498,"cache_read_tokens":99021,"output_tokens":4420,"thinking_tokens":1909,"total_tokens":43918}}}"#,
            r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":3,"state":"DONE","step_type":"agent_response","usage":{}}}"#,
        ];
        let context: Vec<u64> = run(Style::Agy, &events)
            .1
            .iter()
            .filter_map(|n| if let Note::Context(n) = n { Some(*n) } else { None })
            .collect();
        assert_eq!(context, [3_047 + 56_462 + 507, 39_498 + 99_021 + 4_420]);
    }

    #[test]
    fn claude_and_codex_report_their_model_window() {
        let init =
            r#"{"type":"system","subtype":"init","session_id":"s","model":"claude-opus-5-5","apiKeySource":"none"}"#;
        // Claude Code 2.1.339: the session model's window, not a subagent model's beside it
        let result = r#"{"type":"result","subtype":"success","result":"ok","modelUsage":{"claude-haiku-5-5":{"inputTokens":9,"outputTokens":9,"contextWindow":200000},"claude-opus-5-5":{"inputTokens":20,"outputTokens":8407,"contextWindow":1000000,"maxOutputTokens":128000}}}"#;
        let windows = |notes: Vec<Note>| -> Vec<u64> {
            notes
                .into_iter()
                .filter_map(|n| if let Note::Window(w) = n { Some(w) } else { None })
                .collect()
        };
        assert_eq!(windows(run(Style::Claude, &[init, result]).1), [1_000_000]);
        assert!(
            windows(run(Style::Claude, &[result]).1).is_empty(),
            "no session model named: no guess"
        );
        // codex-cli 0.174.0, thread/tokenUsage/updated
        let usage = CODEX[12].replace(r#""last":{"#, r#""modelContextWindow":475000,"last":{"#);
        assert_eq!(windows(run(Style::Codex, &[usage.as_str()]).1), [475_000]);
        assert!(windows(run(Style::Codex, &[CODEX[12]]).1).is_empty());
    }

    #[test]
    fn agy_reports_its_model_calls_live() {
        // A model call's own count arrives per step (`step_update` usage): summed as the turn goes, it is what the
        // live row shows while a turn runs — which for agy was nothing at all before. Cache reads come on top of
        // the input (a real call: 3,665 input, 125,311 cache reads), and the result's total is the calls' sum.
        let events = [
            r#"{"event":"init","conversation_id":"c","init":{"cwd":"/w"}}"#,
            r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":1,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":150000,"cache_read_tokens":0,"output_tokens":10}}}"#,
            r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":2,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":3665,"cache_read_tokens":125311,"output_tokens":10}}}"#,
            r#"{"event":"result","result":{"status":"SUCCESS","response":"done","usage":{"input_tokens":153665,"cache_read_tokens":125311,"output_tokens":20,"total_tokens":153685}}}"#,
        ];
        let (p, notes) = run(Style::Agy, &events);
        assert_eq!(p.finish(), Ok(()));
        let live: Vec<Tokens> = notes
            .iter()
            .filter_map(|n| match n {
                Note::Live(t) => Some(*t),
                _ => None,
            })
            .collect();
        assert_eq!(
            live,
            [
                Tokens {
                    input: 150_000,
                    cache_read: 0,
                    cache_write: 0,
                    output: 10
                },
                Tokens {
                    input: 153_665,
                    cache_read: 125_311,
                    cache_write: 0,
                    output: 20
                }
            ],
            "each model call's count, summed as the turn goes, its cache reads on top of its input"
        );
        assert!(
            notes.contains(&Note::Tokens(Tokens {
                input: 153_665,
                cache_read: 125_311,
                cache_write: 0,
                output: 20
            })),
            "the result counts the cache reads too, not only as much of them as the input"
        );
        assert_eq!(
            notes.iter().filter(|n| matches!(n, Note::Call)).count(),
            2,
            "a call a step"
        );
    }

    #[test]
    fn codex_and_agy_missing_counts_are_unknown_but_explicit_zero_is_known() {
        for usage in [
            json!(null),
            json!({}),
            json!({"inputTokens": 1}),
            json!({"outputTokens": "2"}),
        ] {
            let event = json!({"method": "thread/tokenUsage/updated", "params": {"tokenUsage": {"total": usage}}});
            let completed = r#"{"method":"turn/completed","params":{"turn":{"status":"completed"}}}"#;
            let (_, notes) = run(Style::Codex, &[&event.to_string(), completed]);
            assert!(notes.contains(&Note::Uncounted), "{notes:?}");
            assert!(!notes.iter().any(|n| matches!(n, Note::Tokens(_))));
        }
        for usage in [
            json!(null),
            json!({}),
            json!({"input_tokens": 1}),
            json!({"output_tokens": "2"}),
        ] {
            let event = json!({"event": "result", "result": {"status": "SUCCESS", "response": "ok", "usage": usage}});
            let (_, notes) = run(Style::Agy, &[&event.to_string()]);
            assert!(notes.contains(&Note::Uncounted), "{notes:?}");
            assert!(!notes.iter().any(|n| matches!(n, Note::Tokens(_))));
        }
        let event = r#"{"method":"thread/tokenUsage/updated","params":{"tokenUsage":{"total":{"inputTokens":0,"outputTokens":0}}}}"#;
        let completed = r#"{"method":"turn/completed","params":{"turn":{"status":"completed"}}}"#;
        assert!(
            run(Style::Codex, &[event, completed])
                .1
                .contains(&Note::Tokens(Tokens::default()))
        );
        let event = r#"{"event":"result","result":{"status":"SUCCESS","response":"ok","usage":{"input_tokens":0,"output_tokens":0}}}"#;
        assert!(run(Style::Agy, &[event]).1.contains(&Note::Tokens(Tokens::default())));
        for usage in [json!(null), json!({}), json!({"input_tokens": 1})] {
            assert!(claude_tokens(&json!({"usage": usage})).is_none());
        }
    }

    #[test]
    fn agy_fails_closed() {
        assert!(run(Style::Agy, &AGY[..5]).0.finish().is_err()); // no result
        let denied = r#"{"event":"result","result":{"status":"SUCCESS","response":"","usage":{},"denied_actions":[{"action":"command","display_name":"RunCommand"}]}}"#;
        assert!(
            run(Style::Agy, &[AGY[0], denied])
                .0
                .finish()
                .unwrap_err()
                .contains("permission for command")
        );
        let failed = r#"{"event":"result","result":{"status":"ERROR","response":"quota","usage":{}}}"#;
        assert!(run(Style::Agy, &[AGY[0], failed]).0.finish().is_err());
        assert!(run(Style::Agy, &[AGY[0], "not json"]).0.finish().is_err());
    }

    #[test]
    fn trace_records() {
        let started = r#"{"step":"review","backend":"codex-chatgpt","status":"started"}"#;
        let ok =
            r#"{"step":"review","status":"ok","usage":{"input":2444,"cache_write":0,"cache_read":0,"output":1324}}"#;
        let (p, notes) = run(Style::Trace, &[started, ok, "{\"step\": \"half"]);
        assert_eq!(p.finish(), Ok(()));
        assert!(notes.contains(&Note::Call));
        assert!(notes.contains(&Note::Tokens(Tokens {
            input: 2444,
            cache_write: 0,
            cache_read: 0,
            output: 1324
        })));
    }

    fn codex_open() -> Parser {
        let mut p = Parser::new(Style::Codex);
        p.line(r#"{"id":1,"result":{}}"#);
        p.line(r#"{"id":2,"result":{"thread":{"id":"T"}}}"#);
        p.line(r#"{"id":3,"result":{"turn":{"id":"U"}}}"#);
        p
    }

    /// A parser that sends its own turn/start, with the thread answered and the turn sent but not yet acknowledged.
    fn codex_sent() -> Parser {
        let mut p = Parser::new(Style::Codex).with_turn(json!({"id": 3, "method": "turn/start", "params": {}}));
        p.line(r#"{"id":1,"result":{}}"#);
        p.line(r#"{"id":2,"result":{"thread":{"id":"T"}}}"#);
        assert_eq!(p.take_writes().len(), 1, "the turn was sent");
        p
    }

    #[test]
    fn codex_a_completion_before_the_turn_answer_counts_and_must_agree_with_it() {
        // no turn/start answer at all, and a completion naming no turn: as main always accepted (the fake servers)
        let mut p = codex_sent();
        p.line(r#"{"method":"item/completed","params":{"threadId":"T","item":{"type":"agentMessage","text":"ok"}}}"#);
        p.line(r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"status":"completed"}}}"#);
        assert_eq!(p.finish(), Ok(()));
        // a completion naming its turn before the answer: adopted, and an answer naming the same turn is fine
        let mut p = codex_sent();
        p.line(r#"{"method":"item/completed","params":{"threadId":"T","item":{"type":"agentMessage","text":"ok"}}}"#);
        p.line(r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"id":"U","status":"completed"}}}"#);
        assert!(
            !p.line(r#"{"id":3,"result":{"turn":{"id":"U"}}}"#)
                .iter()
                .any(|n| matches!(n, Note::Fail(_)))
        );
        assert_eq!(p.finish(), Ok(()));
        // ... but an answer naming another turn than that completion fails closed
        let mut p = codex_sent();
        p.line(r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"id":"OLD","status":"completed"}}}"#);
        assert!(
            p.line(r#"{"id":3,"result":{"turn":{"id":"U"}}}"#)
                .iter()
                .any(|n| matches!(n, Note::Fail(_)))
        );
        assert!(p.finish().is_err());
    }

    #[test]
    fn codex_a_completion_before_the_thread_answer_is_ignored() {
        // (only a parser that sends the turn itself knows when it was requested; a bare one reads stream fragments)
        {
            let mut p = Parser::new(Style::Codex).with_turn(json!({"id": 3, "method": "turn/start", "params": {}}));
            p.line(r#"{"id":1,"result":{}}"#);
            p.line(r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"id":"OLD","status":"completed"}}}"#);
            assert!(!p.completed(), "not this turn's");
            p.line(r#"{"id":2,"result":{"thread":{"id":"T"}}}"#);
            p.line(r#"{"id":3,"result":{"turn":{"id":"U"}}}"#);
            p.line(
                r#"{"method":"item/completed","params":{"threadId":"T","item":{"type":"agentMessage","text":"ok"}}}"#,
            );
            p.line(r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"id":"U","status":"completed"}}}"#);
            assert_eq!(p.finish(), Ok(()));
        }
    }

    #[test]
    fn codex_a_turn_answer_naming_no_turn_fails() {
        let mut p = codex_sent();
        assert!(
            p.line(r#"{"id":3,"result":{}}"#)
                .iter()
                .any(|n| matches!(n, Note::Fail(_)))
        );
        assert!(p.finish().is_err());
    }

    #[test]
    fn codex_replayed_or_unrequested_answers_fail_closed() {
        for line in [
            r#"{"id":2,"result":{"thread":{"id":"OTHER"}}}"#,
            r#"{"id":3,"result":{"turn":{"id":"V"}}}"#,
            r#"{"id":9,"result":{}}"#,
        ] {
            let mut p = codex_open();
            assert!(p.line(line).iter().any(|n| matches!(n, Note::Fail(_))), "{line}");
            assert!(p.finish().is_err());
        }
    }

    #[test]
    fn codex_another_turns_or_threads_events_do_not_complete_or_count_this_one() {
        let mut p = codex_open();
        p.line(r#"{"method":"thread/tokenUsage/updated","params":{"threadId":"CHILD","tokenUsage":{"total":{"inputTokens":9,"outputTokens":9}}}}"#);
        p.line(r#"{"method":"turn/completed","params":{"threadId":"CHILD","turn":{"id":"X","status":"completed"}}}"#);
        p.line(r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"id":"OLD","status":"failed"}}}"#);
        assert!(p.finish().is_err(), "no completion of its own yet");
        assert!(!p.completed());
        p.line(r#"{"method":"item/completed","params":{"threadId":"T","item":{"type":"agentMessage","text":"ok"}}}"#);
        p.line(r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"id":"U","status":"completed"}}}"#);
        assert_eq!(p.finish(), Ok(()));
    }

    #[test]
    fn codex_duplicate_completion_fails() {
        let mut p = codex_open();
        p.line(r#"{"method":"item/completed","params":{"threadId":"T","item":{"type":"agentMessage","text":"ok"}}}"#);
        let done = r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"id":"U","status":"completed"}}}"#;
        p.line(done);
        p.line(done);
        assert!(p.finish().is_err());
    }

    #[test]
    fn codex_counters_that_are_malformed_or_go_down_are_ignored_and_known_usage_survives() {
        let mut p = codex_open();
        let upd = |i: &str, o: &str| {
            format!(
                r#"{{"method":"thread/tokenUsage/updated","params":{{"threadId":"T","tokenUsage":{{"total":{{"inputTokens":{i},"outputTokens":{o}}}}}}}}}"#
            )
        };
        assert!(p.line(&upd("100", "10")).iter().any(|n| matches!(n, Note::Live(_))));
        for bad in [upd("-5", "10"), upd("50", "10"), upd("100", "\"x\""), upd("100", "9")] {
            let notes = p.line(&bad);
            assert!(
                !notes.iter().any(|n| matches!(n, Note::Live(_) | Note::Fail(_))),
                "{bad}"
            );
        }
        p.line(r#"{"method":"item/completed","params":{"threadId":"T","item":{"type":"agentMessage","text":"ok"}}}"#);
        let notes =
            p.line(r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"id":"U","status":"completed"}}}"#);
        assert!(notes.contains(&Note::Tokens(Tokens {
            input: 100,
            cache_read: 0,
            cache_write: 0,
            output: 10
        })));
    }

    #[test]
    fn codex_server_requests_are_refused_never_served_and_error_or_eof_is_not_success() {
        let mut p = codex_open();
        p.line(r#"{"id":"abc","method":"item/tool/call","params":{"threadId":"T","tool":"shell"}}"#);
        assert_eq!(p.take_writes().len(), 1, "refused at once");
        p.line(r#"{"method":"item/completed","params":{"threadId":"T","item":{"type":"agentMessage","text":"text but no completion"}}}"#);
        assert!(p.finish().is_err(), "text without a completion is not success");
        let mut q = codex_open();
        assert!(
            q.line(r#"{"id":4,"error":{"message":"boom"}}"#)
                .iter()
                .any(|n| matches!(n, Note::Fail(_)))
        );
    }

    #[test]
    fn a_framing_violation_fails_the_turn_and_keeps_known_usage() {
        let mut p = codex_open();
        p.line(r#"{"method":"thread/tokenUsage/updated","params":{"threadId":"T","tokenUsage":{"total":{"inputTokens":7,"outputTokens":3}}}}"#);
        assert!(
            p.violation("too long".into())
                .iter()
                .any(|n| matches!(n, Note::Fail(_)))
        );
        assert!(p.finish().is_err());
        assert!(p.leftover().contains(&Note::Tokens(Tokens {
            input: 7,
            cache_read: 0,
            cache_write: 0,
            output: 3
        })));
    }

    #[test]
    fn codex_review_findings_stay_fixed() {
        // a repeated completion fails without emitting a second count
        let mut p = codex_open();
        p.line(r#"{"method":"thread/tokenUsage/updated","params":{"threadId":"T","tokenUsage":{"total":{"inputTokens":5,"outputTokens":1}}}}"#);
        let done = r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"id":"U","status":"completed"}}}"#;
        assert!(p.line(done).iter().any(|n| matches!(n, Note::Tokens(_))));
        let again = p.line(done);
        assert!(
            again.iter().any(|n| matches!(n, Note::Fail(_))) && !again.iter().any(|n| matches!(n, Note::Tokens(_)))
        );
        // after the acknowledgement, a completion naming another turn is not this turn's; one naming none counts
        let mut p = codex_sent();
        p.line(r#"{"id":3,"result":{"turn":{"id":"U"}}}"#);
        p.line(r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"id":"OLD","status":"completed"}}}"#);
        assert!(!p.completed());
        p.line(r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"status":"completed"}}}"#);
        assert!(p.completed());
        // an empty thread, a second initialize, a turn answered before it was asked for
        assert!(
            Parser::new(Style::Codex)
                .line(r#"{"id":2,"result":{"thread":{}}}"#)
                .iter()
                .any(|n| matches!(n, Note::Fail(_)))
        );
        let mut p = Parser::new(Style::Codex);
        p.line(r#"{"id":1,"result":{}}"#);
        assert!(
            p.line(r#"{"id":1,"result":{}}"#)
                .iter()
                .any(|n| matches!(n, Note::Fail(_)))
        );
        assert!(
            Parser::new(Style::Codex)
                .line(r#"{"id":3,"result":{"turn":{"id":"U"}}}"#)
                .iter()
                .any(|n| matches!(n, Note::Fail(_)))
        );
    }

    #[test]
    fn plain_needs_text() {
        assert!(run(Style::Plain, &[]).0.finish().is_err());
        assert_eq!(run(Style::Plain, &["hello"]).0.finish(), Ok(()));
    }

    // ---- limits (codex-cli 0.170.0, Claude Code 2.1.330, agy 1.4.12 shapes) ----

    /// 2026-11-23 12:00:00 UTC, as the clock of a test.
    fn at(secs: u64) -> Clock {
        static BASE: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        let base = *BASE.get_or_init(std::time::Instant::now);
        Clock {
            mono: base + std::time::Duration::from_secs(secs),
            unix: 1_795_435_200 + secs,
        }
    }

    fn run_at(style: Style, lines: &[(u64, &str)]) -> (Parser, Vec<Note>) {
        let mut p = Parser::new(style);
        let notes = lines.iter().flat_map(|(secs, l)| p.line_at(l, at(*secs))).collect();
        (p, notes)
    }

    fn limit_of(notes: &[Note]) -> Option<Limit> {
        notes.iter().find_map(|n| match n {
            Note::Limit(l) => Some(l.clone()),
            _ => None,
        })
    }

    fn failure_of(p: &Parser) -> String {
        p.finish().unwrap_err()
    }

    #[test]
    fn codex_usage_limits_are_named_with_when_they_end() {
        let open = [
            r#"{"id":1,"result":{}}"#,
            r#"{"id":2,"result":{"thread":{"id":"T"}}}"#,
            r#"{"id":3,"result":{"turn":{"id":"U"}}}"#,
        ];
        let lines = |extra: &[&'static str]| -> Vec<(u64, &'static str)> {
            open.iter().chain(extra.iter()).map(|l| (0, *l)).collect()
        };
        // the live snapshot says when the full window starts over; the failed turn is a usage limit with that time
        let snapshot = r#"{"method":"account/rateLimits/updated","params":{"rateLimits":{"limitId":"codex","planType":"plus","primary":{"usedPercent":100,"windowDurationMins":300,"resetsAt":1795438800},"secondary":{"usedPercent":40,"windowDurationMins":10080,"resetsAt":1795900000}}}}"#;
        let model_bucket = r#"{"method":"account/rateLimits/updated","params":{"rateLimits":{"limitId":"codex_bengalfox","primary":{"usedPercent":3,"resetsAt":1795500000}}}}"#;
        let error = r#"{"method":"error","params":{"threadId":"T","turnId":"U","willRetry":false,"error":{"message":"You've hit your usage limit. Try again later.","codexErrorInfo":"usageLimitExceeded"}}}"#;
        let (p, notes) = run_at(Style::Codex, &lines(&[snapshot, model_bucket, error]));
        let limit = limit_of(&notes).expect("a usage limit");
        assert_eq!(
            (limit.agent, limit.kind, limit.resets_at),
            ("codex", LimitKind::Usage, Some(1_795_438_800))
        );
        assert!(
            failure_of(&p).starts_with("codex: usage limit reached — resets at "),
            "{}",
            failure_of(&p)
        );
        assert!(notes.contains(&Note::Fail(failure_of(&p))));
        // the model's own bucket did not change the plan's snapshot: one CodexLimits note, the plan's
        let told: Vec<&Value> = notes
            .iter()
            .filter_map(|n| match n {
                Note::CodexLimits(v) => Some(v),
                _ => None,
            })
            .collect();
        assert_eq!(told.len(), 1);
        assert_eq!(told[0]["primary"]["usedPercent"], 100);
        // no snapshot: the reset is read from Codex's own words
        let wait = r#"{"method":"error","params":{"threadId":"T","turnId":"U","willRetry":false,"error":{"message":"Rate limit hit, try again in 20 minutes.","codexErrorInfo":"rateLimitExceeded"}}}"#;
        let limit = limit_of(&run_at(Style::Codex, &lines(&[wait])).1).unwrap();
        assert_eq!(
            (limit.kind, limit.resets_at),
            (LimitKind::Rate, Some(1_795_435_200 + 1200))
        );
        // retries that ran out on a 429 (the last attempt's status), in a failed turn/completed
        let exhausted = r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"id":"U","status":"failed","error":{"message":"exceeded retry limit, last status: 429 Too Many Requests","codexErrorInfo":{"responseTooManyFailedAttempts":{"httpStatusCode":429}}}}}}"#;
        let (p, notes) = run_at(Style::Codex, &lines(&[exhausted]));
        assert_eq!(
            limit_of(&notes).map(|l| (l.kind, l.resets_at)),
            Some((LimitKind::Rate, None))
        );
        assert_eq!(failure_of(&p), "codex: rate limited — try again in a few minutes");
        // a proxy that strips the error's name leaves the words
        let words = r#"{"method":"error","params":{"threadId":"T","turnId":"U","willRetry":false,"error":{"message":"You've hit your usage limit.","codexErrorInfo":null}}}"#;
        assert_eq!(
            limit_of(&run_at(Style::Codex, &lines(&[words])).1).map(|l| l.kind),
            Some(LimitKind::Usage)
        );
        // an overloaded server; and a 500 or any other error is no limit, and reads as it always did
        let busy = r#"{"method":"error","params":{"threadId":"T","turnId":"U","willRetry":false,"error":{"message":"busy","codexErrorInfo":"serverOverloaded"}}}"#;
        assert_eq!(
            limit_of(&run_at(Style::Codex, &lines(&[busy])).1).map(|l| l.kind),
            Some(LimitKind::Overloaded)
        );
        let boom = r#"{"method":"error","params":{"threadId":"T","turnId":"U","willRetry":false,"error":{"message":"boom","codexErrorInfo":{"httpConnectionFailed":{"httpStatusCode":500}}}}}"#;
        let (p, notes) = run_at(Style::Codex, &lines(&[boom]));
        assert!(limit_of(&notes).is_none());
        assert_eq!(failure_of(&p), "codex: boom");
    }

    #[test]
    fn codex_retries_with_no_progress_stop_the_turn_after_ten_minutes() {
        let err = r#"{"method":"error","params":{"threadId":"T","turnId":"U","willRetry":true,"error":{"message":"stream disconnected"}}}"#;
        let progress =
            r#"{"method":"item/started","params":{"threadId":"T","turnId":"U","item":{"type":"reasoning","id":"r"}}}"#;
        let open = [
            (0, r#"{"id":1,"result":{}}"#),
            (0, r#"{"id":2,"result":{"thread":{"id":"T"}}}"#),
            (0, r#"{"id":3,"result":{"turn":{"id":"U"}}}"#),
        ];
        let with = |more: &[(u64, &'static str)]| open.iter().chain(more.iter()).copied().collect::<Vec<_>>();
        // retries for just under ten minutes: still waiting
        let (p, notes) = run_at(Style::Codex, &with(&[(10, err), (300, err), (609, err)]));
        assert!(p.failure.is_none() && notes.contains(&Note::Log("retrying: stream disconnected".into())));
        // the retry that arrives ten minutes after the first stops it, with the last error
        let (p, notes) = run_at(Style::Codex, &with(&[(10, err), (300, err), (610, err)]));
        assert_eq!(failure_of(&p), "Codex kept retrying for 10 min: stream disconnected");
        assert!(notes.contains(&Note::Fail(
            "Codex kept retrying for 10 min: stream disconnected".into()
        )));
        // any progress in between starts the count again: 9 minutes of retries, a step, 9 more
        let (p, _) = run_at(
            Style::Codex,
            &with(&[(10, err), (550, err), (560, progress), (570, err), (1100, err)]),
        );
        assert!(p.failure.is_none(), "{:?}", p.failure);
        // a warning is not progress
        let warn = r#"{"method":"warning","params":{"message":"still trying"}}"#;
        let (p, _) = run_at(Style::Codex, &with(&[(10, err), (300, warn), (700, err)]));
        assert!(failure_of(&p).starts_with("Codex kept retrying for 10 min"));
        assert_eq!(limits::CODEX_RETRY_STALL.as_secs(), 600);
    }

    #[test]
    fn claude_limits_are_told_and_a_synthetic_notice_is_no_call() {
        let init = r#"{"type":"system","subtype":"init","session_id":"s","apiKeySource":"none"}"#;
        let rejected = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1795438800,"rateLimitType":"five_hour","overageStatus":"rejected","isUsingOverage":false}}"#;
        // the notice Claude Code writes itself: a model of "<synthetic>", no usage worth counting, no API call
        let notice = r#"{"type":"assistant","message":{"id":"n1","model":"<synthetic>","content":[{"type":"text","text":"You've hit your limit"}],"usage":{"input_tokens":0,"output_tokens":0}},"error":"rate_limit","parent_tool_use_id":null}"#;
        let result = r#"{"type":"result","subtype":"success","is_error":true,"api_error_status":429,"result":"You've hit your limit","terminal_reason":"blocking_limit"}"#;
        let (p, notes) = run_at(Style::Claude, &[(0, init), (1, rejected), (2, notice), (3, result)]);
        let told: Vec<&Limit> = notes
            .iter()
            .filter_map(|n| match n {
                Note::Limit(l) => Some(l),
                _ => None,
            })
            .collect();
        assert_eq!(
            (told[0].kind, told[0].resets_at),
            (LimitKind::Usage, Some(1_795_438_800))
        );
        assert!(
            told.iter().all(|l| l.resets_at == Some(1_795_438_800)),
            "the reset time stays: {told:?}"
        );
        assert!(
            failure_of(&p).starts_with("claude: usage limit reached — resets at "),
            "{}",
            failure_of(&p)
        );
        assert!(
            !notes
                .iter()
                .any(|n| matches!(n, Note::Call | Note::CallInput(_) | Note::Context(_) | Note::Live(_))),
            "a synthetic notice is not a model call: {notes:?}"
        );
        // a real message of the same turn still is one
        let real = r#"{"type":"assistant","message":{"id":"m1","model":"claude-opus-5-5","content":[],"usage":{"input_tokens":3,"output_tokens":2}},"parent_tool_use_id":null}"#;
        assert!(run(Style::Claude, &[real]).1.contains(&Note::Call));
        // a rejected request that overage covers is no limit
        let overage = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1795438800,"overageStatus":"allowed","isUsingOverage":true}}"#;
        assert!(limit_of(&run(Style::Claude, &[overage]).1).is_none());
        // the API's own status alone: 429 is the plan's limit, 529 a busy provider
        let status = |code: u64| {
            format!(
                r#"{{"type":"result","subtype":"success","is_error":true,"api_error_status":{code},"result":"API Error"}}"#
            )
        };
        let (p, notes) = run(Style::Claude, &[&status(429)]);
        assert_eq!(
            limit_of(&notes).map(|l| (l.kind, l.resets_at)),
            Some((LimitKind::Usage, None))
        );
        assert_eq!(
            failure_of(&p),
            "claude: usage limit reached — the reset time was not reported"
        );
        let (p, notes) = run(Style::Claude, &[&status(529)]);
        assert_eq!(limit_of(&notes).map(|l| l.kind), Some(LimitKind::Overloaded));
        assert_eq!(
            failure_of(&p),
            "claude: overloaded — the provider is busy; try again shortly"
        );
        // any other failure reads as it did
        let (p, notes) = run(Style::Claude, &[&status(500)]);
        assert!(limit_of(&notes).is_none() && failure_of(&p).starts_with("claude ended with success: API Error"));
    }

    #[test]
    fn agy_limits_come_from_its_own_error_text() {
        let quota = "Error 429, Message: Quota exhausted for test model., Status: RESOURCE_EXHAUSTED, Details: [map[@type:type.googleapis.com/google.rpc.ErrorInfo metadata:map[quotaResetDelay:3600s quotaResetTimeStamp:2026-11-24T01:05:00Z] reason:QUOTA_EXHAUSTED]]";
        let result =
            json!({"event": "result", "result": {"status": "ERROR", "error": quota, "response": "", "usage": {}}})
                .to_string();
        let (p, notes) = run_at(Style::Agy, &[(0, AGY[0]), (1, &result)]);
        let limit = limit_of(&notes).expect("a quota");
        assert_eq!(
            (limit.agent, limit.kind, limit.resets_at),
            ("agy", LimitKind::Usage, crate::iso_secs("2026-11-24T01:05:00Z"))
        );
        assert!(
            failure_of(&p).starts_with("agy: usage limit reached — resets at "),
            "{}",
            failure_of(&p)
        );
        // a stream error event says it the same way; one that is no limit reads as it did
        let event = json!({"event": "error", "message": quota}).to_string();
        assert_eq!(
            limit_of(&run(Style::Agy, &[&event]).1).map(|l| l.kind),
            Some(LimitKind::Usage)
        );
        let plain = r#"{"event":"result","result":{"status":"ERROR","response":"quota","usage":{}}}"#;
        let (p, notes) = run(Style::Agy, &[plain]);
        assert!(limit_of(&notes).is_none() && failure_of(&p).starts_with("agy ended with ERROR"));
    }

    #[test]
    fn a_lost_claude_session_is_told() {
        let gone = r#"{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["No conversation found with session ID: s-1"]}"#;
        let resumed = |lines: &[&str]| {
            let mut p = Parser::new(Style::Claude).resuming(true);
            let notes: Vec<Note> = lines.iter().flat_map(|l| p.line(l)).collect();
            (p, notes)
        };
        let (p, notes) = resumed(&[gone]);
        assert!(notes.contains(&Note::ResumeLost) && p.finish().is_err());
        // not a resumed turn: the phrase cannot be about a store it never opened
        assert!(!run(Style::Claude, &[gone]).1.contains(&Note::ResumeLost));
        // a successful reply that quotes the phrase (a log, this code) leaves the session alone
        let quoted = r#"{"type":"result","subtype":"success","is_error":false,"result":"the log says: No conversation found with session ID: s-1"}"#;
        assert!(!resumed(&[quoted]).1.contains(&Note::ResumeLost));
        // ... but it is remembered: if the process then fails, the runner treats it as the stderr case
        assert!(resumed(&[quoted]).0.lost_session_seen() && !run(Style::Claude, &[quoted]).0.lost_session_seen());
        assert!(!run(Style::Claude, &[CLAUDE[6]]).1.contains(&Note::ResumeLost));
        assert!(
            mentions_lost_session("Error: No conversation found with session ID: abc")
                && !mentions_lost_session("fine")
        );
    }

    #[test]
    fn live_thinking_deltas_surface_concise_reasoning_headlines_for_claude_and_codex() {
        // Claude thinking_delta
        let se = |ev: &str| format!(r#"{{"type":"stream_event","parent_tool_use_id":null,"event":{ev}}}"#);
        let lines = [
            se(r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#),
            se(
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"**Inspecting git status**\nChecking recent commits in cli/src"}}"#,
            ),
        ];
        let mut p = Parser::new(Style::Claude);
        let acts: Vec<String> = lines
            .iter()
            .flat_map(|l| p.line(l))
            .filter_map(|n| match n {
                Note::Activity { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(acts, ["thinking", "thinking · Checking recent commits in cli/src"]);

        // Codex item/reasoning/summaryTextDelta
        let mut cp = Parser::new(Style::Codex);
        let c1 = cp.line(r#"{"method":"item/started","params":{"item":{"type":"reasoning","id":"r1"}}}"#);
        let c2 = cp.line(
            r#"{"method":"item/reasoning/summaryTextDelta","params":{"delta":"**Auditing compaction thresholds**"}}"#,
        );
        let c_acts: Vec<String> = c1
            .into_iter()
            .chain(c2)
            .filter_map(|n| match n {
                Note::Activity { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(c_acts, ["thinking", "thinking · Auditing compaction thresholds"]);
    }

    #[test]
    fn claude_error_result_surfaces_errors_array_when_reply_is_empty() {
        let err = r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"","errors":["Prompt is too long","context limit reached"]}"#;
        let (p, _) = run(Style::Claude, &[err]);
        let reason = p.finish().unwrap_err();
        assert!(
            reason.contains("Prompt is too long"),
            "errors array should be surfaced when result text is empty: {reason}"
        );
    }

    #[test]
    fn unresumable_session_errors_are_detected_without_catching_transient_failures() {
        for bad in [
            "Error: No conversation found with session ID: s-1",
            "claude ended with error_during_execution: Prompt is too long",
            "claude ended with error_during_execution: messages.8: `tool_use` ids were found without `tool_result` blocks immediately after",
            "claude ended with error_during_execution: unexpected `tool_use_id` found in `tool_result` blocks",
            "codex: thread/resume failed: no rollout found",
            "request too large (context_length_exceeded)",
        ] {
            assert!(is_unresumable_session_error(bad), "expected unresumable: {bad}");
        }
        for transient in [
            "exit 1: cannot reach the login service",
            "no result event",
            "codex: no model work",
            "codex: stopped after compaction",
            "claude: usage limit reached — resets at 4:00 PM",
            "syntax error while checking tool_use and tool_result docs",
            "test_tool_use_and_tool_result failed on line 42",
            "fine",
        ] {
            assert!(
                !is_unresumable_session_error(transient),
                "transient error must not reset session: {transient}"
            );
        }
    }
}
