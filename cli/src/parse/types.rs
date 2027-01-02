//! Core parser domain types and structured step classification.

use crate::limits::Limit;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How a step's display text starts when it failed, and when the turn ended before its result came.
pub const FAILED: &str = "✗ ";
pub const UNFINISHED: &str = "◌ ";
/// A step whose start is all its agent reports (an agy tool, a Codex edit): shown without a claim about its outcome.
pub const STARTED: &str = "· ";

/// What Claude says when the session a turn resumes is not in its store any more (Claude Code 2.1.330).
pub const RESUME_GONE: &str = "No conversation found with session ID";

/// The id of the owner's first `turn/steer` request for a running Codex turn; the nth is STEER_ID + n.
pub const STEER_ID: u64 = 100;
/// The id of the request that signs a Codex turn in with the owner's API key.
pub const CODEX_LOGIN_ID: u64 = 4;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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

/// Structured status of a parsed tool/command step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Ok,
    Failed,
    Unfinished,
    Started,
}

/// Structured category of a parsed tool/command step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    Command,
    Edit,
    Write,
    Delete,
    Search,
    Connector,
    Other,
}

/// Structured representation of a step parsed from an adapter stream.
/// Decouples downstream consumers (`trace`, `conversation_record`, `tui`) from ad-hoc string prefix checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepMeta {
    pub status: StepStatus,
    pub kind: StepKind,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
}

impl StepMeta {
    /// Classifies a display step line (its first line, without diff preview rows) into typed fields.
    pub fn from_display(step: &str) -> Self {
        let first_line = step.lines().next().unwrap_or("");
        let (status, body) = if let Some(b) = first_line.strip_prefix(FAILED) {
            (StepStatus::Failed, b)
        } else if let Some(b) = first_line.strip_prefix(UNFINISHED) {
            (StepStatus::Unfinished, b)
        } else if let Some(b) = first_line.strip_prefix(STARTED) {
            (StepStatus::Started, b)
        } else {
            (StepStatus::Ok, first_line)
        };
        let (summary, outcome) = match body.rsplit_once(" · ") {
            Some((head, tail)) => (head.to_string(), Some(tail.to_string())),
            None => (body.to_string(), None),
        };
        let kind = if summary.starts_with("$ ") || summary.starts_with("run ") {
            StepKind::Command
        } else if summary.starts_with("Edit ") || summary.starts_with("edit ") {
            StepKind::Edit
        } else if summary.starts_with("Write ") {
            StepKind::Write
        } else if summary.starts_with("Delete ") {
            StepKind::Delete
        } else if summary.starts_with("search ") || summary.starts_with("Grep ") || summary.starts_with("Glob ") {
            StepKind::Search
        } else if summary.starts_with("mcp__") || summary.contains('.') && !summary.contains(' ') {
            StepKind::Connector
        } else {
            StepKind::Other
        };
        Self {
            status,
            kind,
            summary,
            outcome,
        }
    }

    pub fn is_failed(&self) -> bool {
        self.status == StepStatus::Failed
    }
}

/// Protocol flavor of a waiting [`Permission`] request, so responses and policy checks never rely
/// on string heuristics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PermissionKind {
    #[default]
    Claude,
    CodexElicitation,
    CodexCommandApproval,
    CodexFileApproval,
    Question,
}

/// An agent asking before it acts (Claude's `can_use_tool`, Codex approvals, or a structured question card).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Permission {
    /// The id the answer must carry.
    pub id: String,
    pub kind: PermissionKind,
    pub tool: String,
    /// The tool's input exactly as sent: an allow answer returns it unchanged (or with `answers` for questions).
    pub input: Value,
    /// What it wants to do, for the prompt: the command, the file, the address, or the connector tool and input.
    pub what: String,
    /// The permission rule an "allow for this session" answer adds, as Claude writes rules: `Bash(git status)`, a
    /// tool name.
    pub rule: String,
    /// Files touched by a Codex `fileChange` approval request (checked against always-ask rules for every file).
    pub files: Vec<String>,
    /// Structured questions when `kind == PermissionKind::Question`.
    pub questions: Option<Vec<crate::questions::Question>>,
    /// For a call to Ringo's own tool, what is in it that the owner has a say in.
    pub wants: Box<crate::workbench::gate::Wants>,
}

impl Permission {
    pub fn is_question(&self) -> bool {
        self.kind == PermissionKind::Question && self.questions.is_some()
    }
}

/// Whose total a reported reasoning-token count belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReasoningScope {
    /// A thread-cumulative total (Codex `reasoningOutputTokens` on `tokenUsage.total`).
    ThreadTotal,
    /// One model call's own count (agy `step_update` usage).
    Call,
    /// Conversation total from agy's final result. Its delta replaces the per-call sum.
    ResultTotal,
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
    /// A stretch of the agent's own reasoning (not a subagent's), once it ends.
    Thought(Thought),
    /// Reasoning tokens the subscription CLI reported. A present zero is a real report; a missing field emits nothing.
    ReasoningReported {
        tokens: u64,
        scope: ReasoningScope,
    },
    /// A step the agent took (a tool call or a command) and, once known, what came of it. An edit's step carries its
    /// changed lines after the first line, each starting with `-` or `+` (see `preview`).
    Step(String),
    /// The command of the step told of next and what it printed, only when asked for (`Session::show_output`).
    Printed(String),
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
    /// The turn's first top-level request, as Claude and Codex report it. Absent counters stay unknown.
    OpeningCache {
        read: Option<u64>,
        write: Option<u64>,
    },
    /// Optional 5m / 1h ephemeral cache creation token breakdown on the opening top-level assistant event (`None` when absent).
    OpeningCacheTtl {
        ephemeral_5m: Option<u64>,
        ephemeral_1h: Option<u64>,
    },
    /// Counts reported in Claude's `system/init` event (`tools`, `mcp_servers`, `plugins`); `None` for one not reported.
    InitMeta {
        tools: Option<usize>,
        mcp: Option<usize>,
        plugins: Option<usize>,
    },
    /// Provider overage billing status from `rate_limit_event` (`isUsingOverage`, `overageStatus`).
    Overage {
        /// Whether the turn is paid from it, when the event says so: that it would be allowed is not that.
        using_overage: Option<bool>,
        status: Option<String>,
    },
    /// The agent is editing this file (as the agent reported it, usually an absolute path).
    Touched(String),
    /// The agent read this file (as the agent reported it, usually an absolute path): the working set of the turn.
    Read(String),
    /// The agent ran a shell command, which may have written files it does not report (see `Session::end_with`).
    Ran,
    /// A successful shell command for an opt-in record, after its result arrived.
    Command(String),
    /// The agent called one of the owner's connectors (an MCP tool): the conversation's next turn keeps them.
    Connector,
    /// The turn cannot succeed; the runner stops the job.
    Fail(String),
    /// The agent waits for the owner's answer before it acts.
    Permission(Permission),
    /// A pending server request (its id) was withdrawn before the owner answered it.
    Withdraw(String),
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
    /// tool use; Codex's completed `contextCompaction` item on this turn's own thread).
    Compacted,
    /// What the turn cost in USD, as the agent's CLI reports it (Claude Code's `total_cost_usd`); agents on plan
    /// credits report none.
    CostUsd(f64),
    /// An unrecognized vendor stream event type/method. Carries only a sanitized identifier
    /// (`^[a-zA-Z0-9._:/-]{1,64}$`), never event content or payloads.
    UnknownEvent(String),
}

/// Sanitizes an unrecognized vendor event type or method name so only safe identifier characters
/// (`^[a-zA-Z0-9._:/-]{1,64}$`) ever reach trace logs or `/doctor`. Never includes event payloads.
pub fn sanitize_event_type(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '/' | '-'))
        .take(64)
        .collect();
    if cleaned.is_empty() { "unknown".into() } else { cleaned }
}

/// A stretch of reasoning, as its agent shows it: how long it took, about how many tokens it spent (0: not told), and
/// its headlines, or its last line when it has none (empty when the agent shows no reasoning text, as Claude Code's
/// print mode does not).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Thought {
    pub duration: std::time::Duration,
    pub tokens: u64,
    pub summary: String,
}

impl Thought {
    /// Whether it earns a row in the transcript: it says what the agent thought, or it took a while. A short
    /// stretch with no text (Claude's between two tool calls) is counted in the turn's total instead.
    pub fn worth_a_row(&self) -> bool {
        !self.summary.is_empty() || self.duration >= std::time::Duration::from_secs(3)
    }

    /// Its transcript row: `thought for 12s · Reading the parser → Planning the fix · ~1.3k tokens`.
    pub fn line(&self) -> String {
        let mut line = match super::rounded_secs(self.duration) {
            0 => "thought".to_string(),
            n => format!("thought for {}", super::fmt_secs(n)),
        };
        if !self.summary.is_empty() {
            line += &format!(" · {}", self.summary);
        }
        if self.tokens > 0 {
            line += &format!(" · ~{} tokens", super::fmt_tokens(self.tokens));
        }
        line
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    /// `codex app-server` JSON-RPC messages.
    Codex,
    /// `claude -p --output-format stream-json --verbose` events.
    Claude,
    /// `agy --input-format stream-json --output-format stream-json` events.
    Agy,
    /// `ringo local-worker` OpenAI-compatible local model JSONL events.
    Local,
    /// Plain text: every line is reply text.
    Plain,
    /// A Ringo trace.jsonl, read as it grows.
    Trace,
    /// Agent Client Protocol JSON-RPC messages.
    Acp,
}
