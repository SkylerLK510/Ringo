//! Codex `app-server` JSON-RPC parser and per-adapter state.

use super::{
    DefaultEffort, FAILED, NEW_FILE_PREVIEW, NULL, Note, Parser, Permission, PermissionKind, ReasoningScope, STEER_ID,
    Tokens, WORK, bare_command, base_name, diff_rows, edit_step, preview, printed, s, short, u, version_of,
    work_permission,
};
use crate::limits::{self, Limit, LimitKind};
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;

pub(super) struct CodexState {
    /// Codex: the turn/start request, sent once the thread's id is known; the thread; its usage so far.
    pub(super) turn: Option<Value>,
    pub(super) thread: String,
    pub(super) usage: Value,
    /// Codex: whether the turn's first call has been told (`Note::OpeningCache`).
    pub(super) opening_observed: bool,
    /// Codex: whether the turn's usage has been reported.
    pub(super) counted: bool,
    /// Codex: the turn's id, once its turn/start was answered; its events are the turn's own, another turn's are not.
    pub(super) turn_id: String,
    /// Codex: initialize answered; this parser sends the turn/start itself (`with_turn`); that request sent; its
    /// answer received (a completion may name the turn first: its id is adopted, and the answer must then agree).
    pub(super) init: bool,
    pub(super) sends_turn: bool,
    pub(super) turn_sent: bool,
    pub(super) acked: bool,
    /// Codex: when its `willRetry` errors began with no progress between them (`limits::CODEX_RETRY_STALL`).
    pub(super) retrying: Option<std::time::Instant>,
    /// Codex: the last `willRetry` error's text, for the stall message.
    pub(super) retry_last: String,
    /// Codex: its rate-limit snapshot so far, merged from live updates.
    pub(super) rate_limits: Value,
    /// Codex: what effort to send when the turn's request names none (given the model the thread answered with).
    pub(super) effort_default: Option<Box<DefaultEffort>>,
    /// Codex: whether `item/tool/requestUserInput` is allowed for this turn and verified CLI version.
    pub(super) questions_enabled: bool,
    /// Codex: whether command and file approval requests are served for this turn (ask mode, non-strict).
    pub(super) approvals_enabled: bool,
    /// Codex: `fileChange` items seen in this turn, keyed by `item.id`, so `requestApproval` can show their files.
    pub(super) file_changes: HashMap<String, Vec<Value>>,
}

impl Default for CodexState {
    fn default() -> Self {
        Self {
            turn: None,
            opening_observed: false,
            thread: String::new(),
            usage: Value::Null,
            counted: false,
            turn_id: String::new(),
            init: false,
            sends_turn: false,
            turn_sent: false,
            acked: false,
            retrying: None,
            retry_last: String::new(),
            rate_limits: Value::Null,
            effort_default: None,
            questions_enabled: false,
            approvals_enabled: false,
            file_changes: HashMap::new(),
        }
    }
}

/// A tool call Codex puts to its client before it runs (approval policy `granular` with `mcp_elicitations`, codex-cli
/// 0.179.0): Ringo's own tool in full mode, and any other server's tool that needs a yes there. A form a server wants
/// filled in is not one, and is refused with every other request; so is a call that comes without its arguments, since
/// a yes would be to something nobody has seen.
fn tool_approval(id: &Value, method: &str, params: &Value) -> Option<Permission> {
    let meta = params.get("_meta").unwrap_or(&NULL);
    if method != "mcpServer/elicitation/request" || s(meta, "codex_approval_kind") != "mcp_tool_call" {
        return None;
    }
    let tool = format!("mcp__{}__{}", s(params, "serverName"), s(meta, "tool_name"));
    let input = meta.get("tool_params").filter(|v| v.is_object())?;
    if tool == WORK {
        let mut p = work_permission(id.to_string(), input, Path::new(""), None);
        p.kind = PermissionKind::CodexElicitation;
        return Some(p);
    }
    Some(Permission {
        id: id.to_string(),
        kind: PermissionKind::CodexElicitation,
        what: format!("{} {} {input}", s(params, "serverName"), s(meta, "tool_name")),
        rule: tool.clone(),
        input: input.clone(),
        tool,
        ..Default::default()
    })
}

fn command_approval(id: &Value, params: &Value) -> Result<Permission, String> {
    // Codex names the shell it starts (`/bin/zsh -lc '…'`); the owner and the rules see the command in it.
    let command = bare_command(s(params, "command").trim()).trim();
    let typed = match params.get("kind") {
        None | Some(Value::Null) => false,
        Some(Value::String(kind)) if kind == "command" => false,
        Some(Value::String(kind)) if kind == "writeStdin" => true,
        // `humanCommand` is only sent to a client that says it can show one, and Ringo does not
        Some(kind) => {
            return Err(format!(
                "declined codex approval of an unknown kind: {}",
                short(&kind.to_string(), 80)
            ));
        }
    };
    let network = match params.get("networkApprovalContext") {
        None | Some(Value::Null) => None,
        Some(net) => match (s(net, "protocol").trim(), s(net, "host").trim()) {
            ("", _) | (_, "") => return Err("declined codex network approval that names no host".into()),
            (protocol, host) => Some(format!("{protocol} {host}")),
        },
    };
    if command.is_empty() && network.is_none() {
        return Err("declined codex command approval with no command text".into());
    }
    let cwd = s(params, "cwd").trim();
    let reason = s(params, "reason").trim();
    let mut what = match (&network, typed) {
        (Some(net), _) if command.is_empty() => format!("Network access: {net}"),
        (Some(net), _) => format!("Network access: {net}, for: {command}"),
        (None, true) => format!("Type into a program that is running: {command}"),
        (None, false) => format!("Bash {command}"),
    };
    if !cwd.is_empty() {
        what.push_str(&format!("\ncwd: {cwd}"));
    }
    if !reason.is_empty() {
        what.push_str(&format!("\nreason: {reason}"));
    }
    let mut input = serde_json::json!({ "command": command });
    if !cwd.is_empty() {
        input["cwd"] = cwd.into();
    }
    if !reason.is_empty() {
        input["reason"] = reason.into();
    }
    Ok(Permission {
        id: id.to_string(),
        kind: PermissionKind::CodexCommandApproval,
        tool: "Bash".into(),
        input,
        what,
        // Exact command rule only: Ringo never auto-generalizes a shell approval. What is typed into a program, or
        // the host a command reaches, is not that command: there is no rule for it, so it is asked about each time.
        rule: match typed || network.is_some() {
            true => String::new(),
            false => format!("Bash({command})"),
        },
        ..Default::default()
    })
}

fn file_approval(id: &Value, params: &Value, changes: &[Value]) -> Result<Permission, String> {
    if changes.is_empty() {
        return Err("declined codex file change approval: no files found for item".into());
    }
    let mut files = Vec::new();
    let mut lines = Vec::new();
    let mut deletes = false;
    for c in changes {
        let path = s(c, "path").trim();
        if path.is_empty() {
            return Err("declined codex file change approval: a change names no file".into());
        }
        let kind = match c.pointer("/kind/type").and_then(Value::as_str) {
            Some(kind @ ("add" | "delete" | "update")) if c.get("diff").is_some_and(Value::is_string) => kind,
            _ => {
                return Err(format!(
                    "declined codex file change approval: it does not say what happens to {}",
                    short(path, 80)
                ));
            }
        };
        deletes |= kind == "delete";
        files.push(path.to_string());
        match c.pointer("/kind/move_path") {
            None | Some(Value::Null) => lines.push(format!("{kind} {path}")),
            Some(Value::String(to)) if !to.trim().is_empty() => {
                files.push(to.trim().to_string());
                lines.push(format!("move {path} to {}", to.trim()));
            }
            Some(_) => return Err("declined codex file change approval: a move names no new place".into()),
        }
    }
    let reason = s(params, "reason").trim();
    let grant_root = s(params, "grantRoot").trim();
    let mut what = format!("Edit {}", lines.join(", "));
    if !grant_root.is_empty() {
        what.push_str(&format!("\nrequested root (ignored persistently): {grant_root}"));
    }
    if !reason.is_empty() {
        what.push_str(&format!("\nreason: {reason}"));
    }
    // Single-file edits can be allowed for this session inside Ringo's own list; multi-file bundles ask each time, and
    // so does a deletion, which a yes to edit the file does not cover.
    let rule = if files.len() == 1 && !deletes {
        format!("Edit({})", files[0])
    } else {
        String::new()
    };
    Ok(Permission {
        id: id.to_string(),
        kind: PermissionKind::CodexFileApproval,
        tool: "Edit".into(),
        input: serde_json::json!({ "file_path": files[0] }),
        what,
        rule,
        files,
        ..Default::default()
    })
}

impl Parser {
    /// Why an approval is not this turn's to answer: it names another conversation or turn, or none.
    fn codex_not_this_turns(&self, params: &Value) -> Option<String> {
        let (thread, turn) = (s(params, "threadId"), s(params, "turnId"));
        let ours = !thread.is_empty()
            && !turn.is_empty()
            && thread == self.codex.thread
            && (self.codex.turn_id.is_empty() || turn == self.codex.turn_id);
        (!ours).then(|| "declined a codex approval that is not this turn's".to_string())
    }

    /// `codex app-server` messages (JSON-RPC over stdio): the answers to Ringo's requests (1 initialize, 2 the
    /// thread, 3 the turn), the thread's notifications, and requests of the server's own. A tool call that needs a yes
    /// goes to the owner (`tool_approval`); any other request is refused at once, so the turn never waits on it.
    pub(super) fn codex(&mut self, m: &Value) -> Vec<Note> {
        let method = s(m, "method");
        if let Some(id) = m.get("id") {
            if !method.is_empty() {
                let params = m.get("params").unwrap_or(&NULL);
                if let Some(p) = tool_approval(id, method, params) {
                    let waits = p.waits();
                    return waits.into_iter().chain([Note::Permission(p)]).collect();
                }
                if method == "item/tool/requestUserInput" {
                    if !self.codex.questions_enabled {
                        self.writes.push(
                            serde_json::json!({"id": id, "error": {"code": -32601,
                                "message": "Ringo does not serve requestUserInput for this turn or Codex version"}})
                            .to_string(),
                        );
                        return vec![Note::Log("refused codex's requestUserInput request".into())];
                    }
                    return match crate::questions::parse_codex_questions(params) {
                        Ok(qs) => vec![Note::Permission(Permission {
                            id: id.to_string(),
                            kind: PermissionKind::Question,
                            tool: "requestUserInput".into(),
                            input: params.clone(),
                            what: crate::questions::summarize(&qs),
                            rule: String::new(),
                            questions: Some(qs),
                            ..Default::default()
                        })],
                        Err(why) => {
                            self.writes.push(
                                serde_json::json!({"id": id, "error": {"code": -32602, "message": why}}).to_string(),
                            );
                            vec![Note::Log(format!("refused codex's requestUserInput: {why}"))]
                        }
                    };
                }
                if let "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" = method
                    && let Some(why) = self.codex_not_this_turns(params)
                {
                    self.writes
                        .push(serde_json::json!({"id": id, "result": {"decision": "decline"}}).to_string());
                    return vec![Note::Log(why)];
                }
                if method == "item/commandExecution/requestApproval" {
                    if !self.codex.approvals_enabled {
                        self.writes
                            .push(serde_json::json!({"id": id, "result": {"decision": "decline"}}).to_string());
                        return vec![Note::Log("declined codex's command approval (not in ask mode)".into())];
                    }
                    return match command_approval(id, params) {
                        Ok(p) => vec![Note::Permission(p)],
                        Err(why) => {
                            self.writes
                                .push(serde_json::json!({"id": id, "result": {"decision": "decline"}}).to_string());
                            vec![Note::Log(why)]
                        }
                    };
                }
                if method == "item/fileChange/requestApproval" {
                    if !self.codex.approvals_enabled {
                        self.writes
                            .push(serde_json::json!({"id": id, "result": {"decision": "decline"}}).to_string());
                        return vec![Note::Log(
                            "declined codex's file change approval (not in ask mode)".into(),
                        )];
                    }
                    let item_id = s(params, "itemId");
                    let found = self.codex.file_changes.get(item_id).map(Vec::as_slice);
                    return match found
                        .ok_or_else(|| format!("declined codex file change approval: item `{item_id}` was not found"))
                        .and_then(|changes| file_approval(id, params, changes))
                    {
                        Ok(p) => vec![Note::Permission(p)],
                        Err(why) => {
                            self.writes
                                .push(serde_json::json!({"id": id, "result": {"decision": "decline"}}).to_string());
                            vec![Note::Log(why)]
                        }
                    };
                }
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
            if id.as_u64() == Some(2) {
                if !self.codex.thread.is_empty() {
                    return self.fail("codex: the thread was answered twice".into());
                }
                self.codex.thread = m
                    .pointer("/result/thread/id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if self.codex.thread.is_empty() {
                    return self.fail("codex: the thread answer names no thread".into());
                }
                let model = m
                    .pointer("/result/model")
                    .and_then(Value::as_str)
                    .filter(|m| !m.is_empty());
                let mut told = Vec::new();
                if let Some(mut turn) = self.codex.turn.take() {
                    turn["params"]["threadId"] = self.codex.thread.clone().into();
                    if turn["params"].get("effort").is_none()
                        && let Some(default) = &self.codex.effort_default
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
                    self.codex.turn_sent = true;
                }
                return [
                    Some(Note::Session(self.codex.thread.clone())),
                    model.map(|m| Note::Model(m.to_string())),
                ]
                .into_iter()
                .flatten()
                .chain(told)
                .collect();
            }
            if id.as_u64() == Some(3) {
                if self.codex.thread.is_empty() || self.codex.turn.is_some() {
                    return self.fail("codex: the turn was answered before it was asked for".into());
                }
                if std::mem::replace(&mut self.codex.acked, true) {
                    return self.fail("codex: the turn was answered twice".into());
                }
                let turn = m.pointer("/result/turn/id").and_then(Value::as_str).unwrap_or("");
                if turn.is_empty() {
                    return self.fail("codex: the turn answer names no turn".into());
                }
                if !self.codex.turn_id.is_empty() && turn != self.codex.turn_id {
                    return self.fail("codex: the turn answer names another turn than its completion".into());
                }
                self.codex.turn_id = turn.to_string();
                return vec![Note::Turn {
                    thread: self.codex.thread.clone(),
                    turn: turn.to_string(),
                }];
            }
            if id.as_u64() == Some(super::CODEX_LOGIN_ID) && self.bills_key.is_some() {
                return match m.pointer("/result/type").and_then(Value::as_str) {
                    Some("apiKey") => Vec::new(),
                    _ => self.fail("codex did not sign in with the API key that /billing chose".into()),
                };
            }
            if id.as_u64() != Some(1) {
                return self.fail(format!("codex: an answer to a request never made (id {id})"));
            }
            if std::mem::replace(&mut self.codex.init, true) {
                return self.fail("codex: initialize was answered twice".into());
            }
            let version = m
                .pointer("/result/userAgent")
                .and_then(Value::as_str)
                .and_then(version_of);
            if self.codex.questions_enabled
                && !version
                    .as_deref()
                    .is_some_and(crate::questions::codex_question_schema_supported)
            {
                self.codex.questions_enabled = false;
            }
            return match version {
                Some(version) => vec![Note::CliVersion(version)],
                None => Vec::new(),
            };
        }
        let p = m.get("params").unwrap_or(&NULL);
        if !self.codex.thread.is_empty()
            && p.get("threadId")
                .and_then(Value::as_str)
                .is_some_and(|t| t != self.codex.thread)
        {
            return Vec::new();
        }
        if !matches!(
            method,
            "error" | "warning" | "configWarning" | "account/rateLimits/updated"
        ) {
            self.codex.retrying = None;
        }
        let item = p.get("item").unwrap_or(&NULL);
        let activity = |text: String| Note::Activity { node: None, text };
        let mut notes = Vec::new();
        match (method, s(item, "type")) {
            ("account/rateLimits/updated", _) => {
                if limits::merge_codex_snapshot(&mut self.codex.rate_limits, p.get("rateLimits").unwrap_or(&NULL)) {
                    notes.push(Note::CodexLimits(self.codex.rate_limits.clone()));
                }
            }
            ("item/agentMessage/delta", _) => notes.push(Note::Partial(s(p, "delta").to_string())),
            ("item/completed", "agentMessage") => {
                self.reply = s(item, "text").to_string();
                notes.push(Note::Reply(self.reply.clone()));
            }
            ("item/started", "reasoning") => {
                notes.extend(self.end_thinking());
                notes.push(self.begin_thinking());
            }
            ("item/reasoning/summaryTextDelta", _) => notes.push(self.more_thinking(s(p, "delta"), None)),
            // each part of a summary opens with its own bold headline
            ("item/reasoning/summaryPartAdded", _) if !self.thought.is_empty() => {
                notes.push(self.more_thinking("\n\n", None));
            }
            ("item/completed", "reasoning") => {
                if self.thought.trim().is_empty() {
                    self.thought.clear();
                    self.thought_truncated = false;
                    let parts = item.get("summary").and_then(Value::as_array).into_iter().flatten();
                    for (i, part) in parts.filter_map(Value::as_str).enumerate() {
                        if i > 0 {
                            self.append_thinking("\n\n");
                        }
                        self.append_thinking(part);
                    }
                }
                notes.extend(self.end_thinking());
            }
            ("item/started", "commandExecution") => {
                notes.push(activity(format!("$ {}", short(bare_command(s(item, "command")), 80))))
            }
            ("item/completed", "commandExecution") => {
                notes.extend(self.refused(item));
                let how = match (item.get("exitCode").and_then(Value::as_i64), s(item, "status")) {
                    // A declined item can still have a zero exit code. Don't promote it (or an
                    // item with no outcome) via the selector's successful-step fallback.
                    (Some(0), status) if self.capture_commands && !matches!(status, "" | "completed") => {
                        format!(" · {status}")
                    }
                    (None, "") if self.capture_commands => " · outcome unknown".into(),
                    (Some(0), _) => String::new(),
                    (Some(code), _) => format!(" · exit {code}"),
                    (None, "" | "completed") => String::new(),
                    (None, status) => format!(" · {status}"),
                };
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
                    if self.show_output {
                        notes.push(printed(
                            bare_command(s(item, "command")),
                            s(item, "aggregatedOutput").to_string(),
                        ));
                    }
                    notes.push(Note::Step(format!(
                        "{mark}$ {}{how}",
                        short(bare_command(s(item, "command")), 300)
                    )));
                    notes.push(Note::Ran);
                    if self.capture_commands && how.is_empty() {
                        notes.push(Note::Command(crate::command_for_record(bare_command(s(item, "command")))));
                    }
                }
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
                let item_id = s(item, "id");
                if !item_id.is_empty() && !changes.is_empty() {
                    self.codex.file_changes.insert(item_id.to_string(), changes.clone());
                }
                let names = changes
                    .iter()
                    .map(|c| base_name(s(c, "path")))
                    .collect::<Vec<_>>()
                    .join(", ");
                if method == "item/started" {
                    notes.push(activity(format!("editing {names}")));
                    for change in &changes {
                        notes.push(Note::Touched(s(change, "path").to_string()));
                        // a move writes a second file
                        let to = change.pointer("/kind/move_path").and_then(Value::as_str);
                        notes.extend(to.map(str::trim).filter(|to| !to.is_empty()).map(|to| Note::Touched(to.into())));
                    }
                } else if matches!(s(item, "status"), "failed" | "declined") || changes.is_empty() {
                    let mark = if matches!(s(item, "status"), "failed" | "declined") {
                        FAILED
                    } else {
                        ""
                    };
                    notes.push(Note::Step(format!("{mark}edit {names}").trim_end().to_string()));
                } else {
                    for c in &changes {
                        let (name, diff) = (base_name(s(c, "path")), s(c, "diff"));
                        let (text, rows) = match c.pointer("/kind/type").and_then(Value::as_str) {
                            Some("delete") => (format!("Delete {name}"), String::new()),
                            Some("add") => {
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
            ("item/started", "mcpToolCall") if s(item, "server") == crate::workbench::mcp::SERVER => {
                let steps = item.pointer("/arguments/steps").and_then(Value::as_str).unwrap_or("");
                notes.push(activity(short(steps.trim().lines().next().unwrap_or("working"), 70)));
            }
            ("item/completed", "mcpToolCall")
                if s(item, "server") == crate::workbench::mcp::SERVER && s(item, "status") != "failed" =>
            {
                let result = item.get("result").unwrap_or(&NULL);
                notes.extend(self.refused(result));
                notes.extend(super::work_notes(result));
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
                notes.push(Note::Context(0));
                notes.push(Note::Compacted);
            }
            ("turn/plan/updated", _) => {
                let plan = p.get("plan").and_then(Value::as_array).cloned().unwrap_or_default();
                let finished = plan.iter().filter(|step| s(step, "status") == "completed").count();
                notes.push(activity(format!("plan {finished}/{} done", plan.len())));
            }
            ("thread/tokenUsage/updated", _) => {
                let total = p.pointer("/tokenUsage/total").cloned().unwrap_or_default();
                let whole = ["inputTokens", "outputTokens"]
                    .iter()
                    .all(|k| total.get(k).and_then(Value::as_u64).is_some());
                let behind = ["inputTokens", "outputTokens"]
                    .iter()
                    .any(|k| u(&total, k) < u(&self.codex.usage, k));
                if !whole || behind {
                    return vec![Note::Log("ignored a token count that is malformed or went down".into())];
                }
                let tagged = p.get("turnId").and_then(Value::as_str);
                if total != self.codex.usage
                    && p.pointer("/tokenUsage/last").is_some()
                    && !self.codex.turn_id.is_empty()
                    && tagged.is_none_or(|t| t == self.codex.turn_id)
                {
                    if !self.codex.opening_observed {
                        self.codex.opening_observed = true;
                        let last = |k: &str| p.pointer("/tokenUsage/last").and_then(|l| l.get(k)).and_then(Value::as_u64);
                        notes.push(Note::OpeningCache {
                            read: last("cachedInputTokens"),
                            write: Some(last("cacheWriteInputTokens").unwrap_or(0)),
                        });
                    }
                    notes.push(Note::Call);
                    notes.push(Note::CallInput(
                        p.pointer("/tokenUsage/last").map_or(0, |last| u(last, "inputTokens")),
                    ));
                }
                self.codex.usage = total;
                if let Some(n) = self
                    .codex
                    .usage
                    .get("reasoningOutputTokens")
                    .and_then(Value::as_u64)
                {
                    notes.push(Note::ReasoningReported {
                        tokens: n,
                        scope: ReasoningScope::ThreadTotal,
                    });
                }
                notes.push(Note::Live(self.thread_tokens()));
                if let Some(last) = p.pointer("/tokenUsage/last") {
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
                let other = s(p.get("turn").unwrap_or(&NULL), "id");
                if (self.codex.sends_turn && !self.codex.turn_sent)
                    || (!self.codex.turn_id.is_empty() && !other.is_empty() && other != self.codex.turn_id)
                {
                    return vec![Note::Log("ignored a completion that is not this turn's".into())];
                }
                if self.codex.turn_id.is_empty() && !other.is_empty() && self.completed == 0 {
                    self.codex.turn_id = other.to_string();
                }
                if self.completed > 0 {
                    return self.fail("codex: more than one turn/completed".into());
                }
                self.completed += 1;
                notes.extend(self.end_thinking());
                let turn = p.get("turn").unwrap_or(&NULL);
                if s(turn, "status") == "failed" {
                    let error = turn.get("error").cloned().unwrap_or(Value::Null);
                    notes.extend(self.codex_failure(&error, "the turn failed"));
                } else {
                    notes.push(self.codex_tokens());
                }
            }
            ("error", _) if p.get("willRetry").and_then(Value::as_bool) == Some(true) => {
                let why = short(p.pointer("/error/message").and_then(Value::as_str).unwrap_or(""), 200);
                let since = *self.codex.retrying.get_or_insert(self.clock.mono);
                self.codex.retry_last = why.clone();
                let stall_limit = limits::codex_retry_stall();
                if self.clock.mono.saturating_duration_since(since) >= stall_limit {
                    return self.fail(limits::retry_stall_message_for(stall_limit, &why));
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
            ("serverRequest/resolved", _) => {
                if let Some(id) = p.get("requestId").filter(|v| !v.is_null()) {
                    notes.push(Note::Withdraw(id.to_string()));
                }
            }
            (
                "thread/started"
                | "turn/started"
                | "turn/diff/updated"
                | "item/commandExecution/outputDelta"
                | "item/fileChange/outputDelta"
                | "item/mcpToolCall/progress"
                | "item/reasoning/textDelta"
                | "item/reasoning/summaryPartAdded"
                | "account/updated"
                | "codex/event/exec_command_output_delta"
                // codex-cli 0.179.0 app-server, on every turn: the thread's state and the remote-control daemon's
                | "thread/status/changed"
                | "thread/readState/changed"
                | "remoteControl/status/changed"
                // codex-cli 0.180.0 app-server: MCP startup progress and watched skill file changes
                | "mcpServer/startupStatus/updated"
                | "skills/changed",
                _,
            ) => {}
            (
                "item/started" | "item/completed",
                "userMessage" | "enteredReviewMode" | "exitedReviewMode" | "agentMessage" | "collabAgentToolCall",
            ) => {}
            (other, item_ty) if !other.is_empty() => {
                let raw = if item_ty.is_empty() {
                    other.to_string()
                } else {
                    format!("{other}:{item_ty}")
                };
                notes.push(Note::UnknownEvent(super::sanitize_event_type(&raw)));
            }
            _ => {}
        }
        notes
    }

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
            _ if message.contains("hit your usage limit") => Some(LimitKind::Usage),
            _ => None,
        };
        let Some(kind) = kind else {
            return self.fail(format!("codex: {}", short(message, 200)));
        };
        let (now, offset) = (self.clock.unix, limits::local_offset(self.clock.unix));
        let resets_at = (kind != LimitKind::Overloaded)
            .then(|| {
                limits::codex_reset_from_snapshot(&self.codex.rate_limits, now)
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

    pub(super) fn codex_tokens(&mut self) -> Note {
        self.codex.counted = true;
        if !["inputTokens", "outputTokens"]
            .iter()
            .all(|k| self.codex.usage.get(k).and_then(Value::as_u64).is_some())
        {
            return Note::Uncounted;
        }
        Note::Tokens(self.thread_tokens())
    }

    fn thread_tokens(&self) -> Tokens {
        let usage = &self.codex.usage;
        let cached = u(usage, "cachedInputTokens").min(u(usage, "inputTokens"));
        Tokens {
            input: u(usage, "inputTokens") - cached,
            cache_read: cached,
            cache_write: u(usage, "cacheWriteInputTokens"),
            output: u(usage, "outputTokens"),
        }
    }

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
}
