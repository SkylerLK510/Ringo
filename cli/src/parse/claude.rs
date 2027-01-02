//! Claude Code `stream-json` parser and per-adapter state.

use super::{
    FAILED, NEW_FILE_PREVIEW, NULL, Note, Parser, Permission, Tokens, UNFINISHED, WORK, base_name, edit_rows,
    edit_step, fmt_tokens, looked, mentions_lost_session, outcome, preview, printed, result_text, s, short, u,
    work_notes, work_permission,
};
use crate::limits::{self, Limit, LimitKind};
use serde_json::Value;

#[derive(Default)]
pub(super) struct ClaudeState {
    /// Only the main agent's Bash calls awaiting confirmation. An unanswered call is not a command it ran.
    pending_commands: std::collections::HashMap<String, String>,
    /// By call, while it runs (`Parser::show_output`).
    shown_commands: std::collections::HashMap<String, String>,
    /// Claude's tool calls waiting for their result (tool_use id, tool, how the call reads, an edit's changed lines).
    pub(super) calls: Vec<(String, String, String, String)>,
    /// Claude's usage per API message so far (message id, usage): each id counts once.
    pub(super) seen: Vec<(String, Tokens)>,
    opening_observed: bool,
    /// Claude reported a compaction (`/compact`), whose result may carry no text.
    pub(super) compacted: bool,
    /// The session model whose window is reported in the result.
    pub(super) model: String,
    /// Whether a result came after the last steered user message.
    pub(super) answered: bool,
    /// Whether the turn's opening user message has been replayed.
    pub(super) heard: bool,
    /// Claude: the tool call whose input is being written (tool, characters so far).
    pub(super) writing: Option<(String, usize)>,
    /// Claude: the index of the thinking block now streaming, whose stop ends it.
    pub(super) thinking_at: Option<u64>,
}

/// Claude's tokens for this run, every model and subagent included.
pub(super) fn claude_tokens(e: &Value) -> Option<Note> {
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

impl Parser {
    pub(super) fn claude(&mut self, e: &Value) -> Vec<Note> {
        let parent = e.get("parent_tool_use_id").and_then(Value::as_str).map(str::to_string);
        let mut notes = Vec::new();
        match (s(e, "type"), s(e, "subtype")) {
            ("system", "init") => {
                let source = s(e, "apiKeySource");
                match (self.bills_key, source) {
                    (None, "" | "none") => {}
                    (Some(chosen), source) if source == chosen => {}
                    (None, _) => {
                        return self.fail(format!(
                            "claude is using an API key ({source}), not the subscription login"
                        ));
                    }
                    (Some(_), _) => {
                        return self.fail("claude is not using the API key that /billing chose".into());
                    }
                }
                notes.push(Note::Session(s(e, "session_id").to_string()));
                if parent.is_none() {
                    if !s(e, "claude_code_version").is_empty() {
                        notes.push(Note::CliVersion(s(e, "claude_code_version").to_string()));
                    }
                    let count = |key: &str| e.get(key).and_then(Value::as_array).map(Vec::len);
                    let (tools, mcp, plugins) = (count("tools"), count("mcp_servers"), count("plugins"));
                    if tools.or(mcp).or(plugins).is_some() {
                        notes.push(Note::InitMeta { tools, mcp, plugins });
                    }
                }
                if !s(e, "model").is_empty() {
                    if parent.is_none() {
                        self.claude.model = s(e, "model").to_string();
                    }
                    notes.push(Note::Model(s(e, "model").to_string()));
                }
            }
            ("system", "status") if s(e, "status") == "requesting" && parent.is_none() => {
                notes.push(Note::Activity {
                    node: None,
                    text: "thinking".into(),
                });
            }
            ("system", "status") if s(e, "status") == "compacting" && parent.is_none() => {
                notes.push(Note::Activity {
                    node: None,
                    text: "compacting the conversation".into(),
                });
            }
            ("system", "thinking_tokens") if parent.is_none() => {
                notes.push(self.more_thinking("", Some(u(e, "estimated_tokens"))));
            }
            ("stream_event", _) if parent.is_none() => {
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
                        notes.extend(self.end_thinking());
                        self.claude.thinking_at = Some(u(event, "index"));
                        notes.push(self.begin_thinking());
                    }
                    ("content_block_delta", "thinking_delta", _) => {
                        let delta = event.pointer("/delta/thinking").and_then(Value::as_str).unwrap_or("");
                        notes.push(self.more_thinking(delta, None));
                    }
                    ("content_block_start", _, "text") => {
                        self.claude.thinking_at = None;
                        notes.extend(self.end_thinking());
                        notes.push(Note::Activity {
                            node: None,
                            text: "writing".into(),
                        });
                    }
                    ("content_block_start", _, "tool_use") => {
                        self.claude.thinking_at = None;
                        notes.extend(self.end_thinking());
                        self.claude.writing = Some((s(block, "name").to_string(), 0));
                        notes.push(Note::Activity {
                            node: None,
                            text: s(block, "name").to_string(),
                        });
                    }
                    ("content_block_delta", "input_json_delta", _) => {
                        if let Some((name, n)) = self.claude.writing.as_mut() {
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
                    ("content_block_stop", _, _) => {
                        self.claude.writing = None;
                        if self.claude.thinking_at == Some(u(event, "index")) {
                            self.claude.thinking_at = None;
                            notes.extend(self.end_thinking());
                        }
                    }
                    _ => {}
                }
            }
            ("rate_limit_event", _) => {
                if let Some(info) = e.get("rate_limit_info").filter(|i| i.is_object()) {
                    notes.push(Note::Limits(info.clone()));
                    let status_raw = s(info, "overageStatus");
                    let using_overage = info.get("isUsingOverage").and_then(Value::as_bool);
                    let overage_allows = status_raw.starts_with("allowed") || using_overage == Some(true);
                    if using_overage.is_some() || !status_raw.is_empty() {
                        notes.push(Note::Overage {
                            using_overage,
                            status: (!status_raw.is_empty()).then(|| status_raw.to_string()),
                        });
                    }
                    if s(info, "status") == "rejected" && !overage_allows {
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
                self.claude.compacted = true;
                if parent.is_none() {
                    notes.push(Note::Context(
                        e.pointer("/compact_metadata/post_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                    ));
                    notes.push(Note::Compacted);
                }
            }
            ("assistant", _) => {
                // a block's message can come before its stop event: the reasoning ended with it
                if parent.is_none() && self.claude.thinking_at.take().is_some() {
                    notes.extend(self.end_thinking());
                }
                if s(e, "error") == "rate_limit" {
                    notes.extend(self.claude_limit(LimitKind::Usage, None, "rate_limit".into()));
                }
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
                    match self.claude.seen.iter_mut().find(|(seen, _)| seen == id) {
                        Some((_, before)) if t.total() > before.total() => *before = t,
                        Some(_) => {}
                        None => {
                            self.claude.seen.push((id.to_string(), t));
                            if parent.is_none() {
                                if !self.claude.opening_observed {
                                    self.claude.opening_observed = true;
                                    notes.push(Note::OpeningCache {
                                        read: usage.get("cache_read_input_tokens").and_then(Value::as_u64),
                                        write: usage.get("cache_creation_input_tokens").and_then(Value::as_u64),
                                    });
                                    let cc = usage.get("cache_creation");
                                    let ephemeral_5m = cc
                                        .and_then(|c| c.get("ephemeral_5m_input_tokens"))
                                        .and_then(Value::as_u64);
                                    let ephemeral_1h = cc
                                        .and_then(|c| c.get("ephemeral_1h_input_tokens"))
                                        .and_then(Value::as_u64);
                                    if ephemeral_5m.is_some() || ephemeral_1h.is_some() {
                                        notes.push(Note::OpeningCacheTtl {
                                            ephemeral_5m,
                                            ephemeral_1h,
                                        });
                                    }
                                }
                                notes.push(Note::Call);
                                notes.push(Note::CallInput(t.input + t.cache_read + t.cache_write));
                            }
                        }
                    }
                    let mut so_far = Tokens::default();
                    self.claude.seen.iter().for_each(|(_, t)| so_far.add(*t));
                    notes.push(Note::Live(so_far));
                    if parent.is_none() {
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
                if self.claude.heard {
                    self.steered += 1;
                    self.claude.answered = false;
                }
                self.claude.heard = true;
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
                    } else if let Some(at) = self.claude.calls.iter().position(|(call, ..)| call == id) {
                        let (_, tool, text, rows) = self.claude.calls.remove(at);
                        if matches!(tool.as_str(), "Bash" | "PowerShell")
                            && !id.is_empty()
                            && let Some(command) = self.claude.pending_commands.remove(id)
                            && ok
                        {
                            notes.push(Note::Command(command));
                        }
                        notes.extend(self.refused(block));
                        if tool == WORK && ok {
                            let mut did = work_notes(block);
                            // a subagent's steps are not listed, but what it touched counts
                            did.retain(|n| parent.is_none() || !matches!(n, Note::Step(_) | Note::Looked { .. }));
                            notes.extend(did);
                            continue;
                        }
                        let shown = (!id.is_empty())
                            .then(|| self.claude.shown_commands.remove(id))
                            .flatten();
                        let text = format!("{text}{}", outcome(&tool, block, ok));
                        notes.extend(shown.map(|command| printed(&command, result_text(block))));
                        notes.push(match (ok, looked(&tool)) {
                            (true, Some(kind)) => Note::Looked { kind, text },
                            (true, None) => Note::Step(format!("{text}{rows}")),
                            (false, _) => Note::Step(format!("{FAILED}{text}")),
                        });
                    }
                }
            }
            ("result", subtype) => {
                self.claude.thinking_at = None;
                notes.extend(self.end_thinking());
                self.completed += 1;
                self.claude.answered = true;
                self.claude.seen.clear();
                self.claude.pending_commands.clear();
                self.claude.shown_commands.clear();
                notes.extend(
                    self.claude
                        .calls
                        .drain(..)
                        .map(|(_, _, text, _)| Note::Step(format!("{UNFINISHED}{text}"))),
                );
                notes.extend(claude_tokens(e));
                if let Some(usd) = e
                    .get("total_cost_usd")
                    .and_then(Value::as_f64)
                    .filter(|c| c.is_finite() && *c >= 0.0)
                {
                    notes.push(Note::CostUsd(usd));
                }
                // the session model's window (Claude Code 2.1.339: claude-opus-5-5 reports 1,000,000), not a
                // subagent model's that may sit beside it
                if let Some(window) = e
                    .get("modelUsage")
                    .and_then(|m| m.get(&self.claude.model))
                    .and_then(|m| m.get("contextWindow"))
                    .and_then(Value::as_u64)
                    .filter(|w| *w > 0)
                {
                    notes.push(Note::Window(window));
                }
                if let Some(text) = e.get("result").and_then(Value::as_str) {
                    self.reply = text.to_string();
                }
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
                if self.claude.compacted && self.reply.trim().is_empty() {
                    self.reply = "compacted the conversation".into();
                }
                if failed {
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
                if tool == "AskUserQuestion" {
                    return match crate::questions::parse_claude_questions(input) {
                        Ok(qs) => vec![Note::Permission(Permission {
                            id,
                            kind: super::PermissionKind::Question,
                            tool,
                            input: input.clone(),
                            what: crate::questions::summarize(&qs),
                            rule: String::new(),
                            questions: Some(qs),
                            ..Default::default()
                        })],
                        Err(why) => vec![Note::Log(format!("refused AskUserQuestion: {why}")), Note::Unserved(id)],
                    };
                }
                if tool == super::WORK {
                    let p = work_permission(id, input, std::path::Path::new(""), None);
                    notes.extend(p.waits());
                    notes.push(Note::Permission(p));
                    return notes;
                }
                let target = ["command", "file_path", "url", "path", "pattern", "query"]
                    .iter()
                    .map(|k| s(input, k))
                    .find(|v| !v.is_empty());
                let name = match s(r, "display_name") {
                    "" => tool.as_str(),
                    shown => shown,
                };
                let what = match target {
                    Some(t) => format!("{name} {t}"),
                    None => format!("{name} {input}"),
                };
                // an edit is agreed to by what it changes, and not by the file's name alone
                let rows = match tool.as_str() {
                    "Edit" => super::edit_rows(s(input, "old_string"), s(input, "new_string")),
                    "Write" => super::edit_rows("", s(input, "content")),
                    _ => Vec::new(),
                };
                let what = what + &super::preview(&rows, 40);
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
                let p = Permission {
                    id,
                    tool,
                    input: input.clone(),
                    what,
                    rule,
                    ..Default::default()
                };
                notes.extend(p.waits());
                notes.push(Note::Permission(p));
            }
            (
                "system",
                "hook_started" | "hook_progress" | "hook_response" | "task_notification" | "status" | "thinking_tokens",
            ) => {}
            ("stream_event", _) => {}
            // Claude Code 2.1.353 sends both before `system/init` on every turn: the session's goal (null when none)
            // and its own auto-compact settings. Neither changes the turn Ringo shows.
            ("active_goal" | "autocompact_state", _) => {}
            (ty, sub) => {
                let raw = if sub.is_empty() {
                    ty.to_string()
                } else {
                    format!("{ty}:{sub}")
                };
                notes.push(Note::UnknownEvent(super::sanitize_event_type(&raw)));
            }
        }
        notes
    }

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
            let path = ["file_path", "notebook_path"].map(|k| s(input, k));
            let path = path.into_iter().find(|path| !path.is_empty());
            notes.extend(path.map(|path| Note::Touched(path.to_string())));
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
        if matches!(name, "Bash" | "PowerShell") {
            notes.push(Note::Ran);
            let id = s(block, "id");
            if self.show_output && parent.is_none() && !id.is_empty() {
                let command = s(input, "command").to_string();
                self.claude.shown_commands.insert(id.to_string(), command);
            }
            if self.capture_commands && parent.is_none() && !id.is_empty() {
                let command = crate::command_for_record(s(input, "command"));
                if !command.is_empty() {
                    self.claude.pending_commands.insert(id.to_string(), command);
                }
            }
        }
        if name == WORK {
            // its reply says what it did; until then, its first step is what it is at
            let first = s(input, "steps").trim().lines().next().unwrap_or("");
            notes = vec![Note::Activity {
                node: parent.clone(),
                text: short(first, 70),
            }];
            self.claude.calls.push((
                s(block, "id").to_string(),
                name.to_string(),
                short(first, 120),
                String::new(),
            ));
            return notes;
        }
        if name.starts_with("mcp__") {
            notes.push(Note::Connector);
        }
        if parent.is_none() {
            let place = match s(input, "path") {
                "" => String::new(),
                path if !s(input, "pattern").is_empty() => format!(" in {}", base_name(path.trim_end_matches('/'))),
                _ => String::new(),
            };
            let (text, rows) = match name {
                "Bash" | "PowerShell" if !s(input, "description").is_empty() => {
                    (short(s(input, "description"), 120), String::new())
                }
                "Bash" | "PowerShell" => (format!("$ {}", short(target, 300)), String::new()),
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
            self.claude
                .calls
                .push((s(block, "id").to_string(), name.to_string(), text, rows));
        }
        notes
    }
}
