//! Agent Client Protocol: JSON-RPC 2.0, one message a line, over the agent's stdin and stdout.

use super::{FAILED, NULL, Note, Parser, Permission, STARTED, s, short};
use serde_json::{Value, json};

/// Protocol version Ringo speaks. An agent that answers with another is stopped.
pub const PROTOCOL_VERSION: u64 = 1;

const INIT_ID: u64 = 1;
const AUTH_ID: u64 = 2;
const SESSION_ID: u64 = 3;
const PROMPT_ID: u64 = 4;

#[derive(Default)]
pub(super) struct AcpState {
    pub(super) cwd: String,
    pub(super) prompt: String,
    pub(super) mcp_servers: Value,
    pub(super) resume: Option<String>,
    pub(super) init: bool,
    pub(super) authed: bool,
    pub(super) auth_in_flight: bool,
    pub(super) tried_auth: Vec<String>,
    pub(super) session: String,
    pub(super) prompt_sent: bool,
    pub(super) prompt_acked: bool,
    pub(super) load_session: bool,
    pub(super) can_resume: bool,
    pub(super) auth_methods: Vec<String>,
    pub(super) open_asks: Vec<Value>,
    pub(super) cancelled: bool,
}

impl AcpState {
    pub(super) fn start(cwd: String, prompt: String, mcp_servers: Value, resume: Option<String>) -> Self {
        Self {
            cwd,
            prompt,
            mcp_servers,
            resume,
            ..Self::default()
        }
    }
}

fn rpc_id(id: &Value) -> String {
    id.to_string()
}

fn method_not_found(id: &Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "method not found"}}).to_string()
}

fn option_of<'a>(options: &'a [Value], kind: &str) -> Option<&'a str> {
    options.iter().find_map(|o| {
        (s(o, "kind") == kind)
            .then(|| o.get("optionId").and_then(Value::as_str))
            .flatten()
    })
}

/// The permission request as the owner sees it. `allow_always` is never chosen.
pub(super) fn permission_of(id: &Value, params: &Value) -> Permission {
    let tool_call = params.get("toolCall").unwrap_or(&NULL);
    let title = s(tool_call, "title");
    let kind = s(tool_call, "kind");
    let name = s(tool_call, "name");
    let what = if !title.is_empty() {
        title.to_string()
    } else if !name.is_empty() {
        name.to_string()
    } else {
        "an action".into()
    };
    let options = params
        .get("options")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Permission {
        id: rpc_id(id),
        tool: if name.is_empty() {
            kind.to_string()
        } else {
            name.to_string()
        },
        input: json!({
            "allowOnce": option_of(&options, "allow_once"),
            "rejectOnce": option_of(&options, "reject_once"),
            "toolCall": tool_call,
        }),
        what,
        rule: String::new(),
        wants: Box::default(),
    }
}

pub fn permission_answer(p: &Permission, allow: bool) -> Value {
    let id: Value = serde_json::from_str(&p.id).unwrap_or(Value::Null);
    let option = if allow {
        p.input.get("allowOnce").and_then(Value::as_str)
    } else {
        p.input.get("rejectOnce").and_then(Value::as_str)
    };
    let outcome = match option {
        Some(option_id) => json!({"outcome": "selected", "optionId": option_id}),
        None => json!({"outcome": "cancelled"}),
    };
    json!({"jsonrpc": "2.0", "id": id, "result": {"outcome": outcome}})
}

pub(super) fn cancelled_answer(id: &Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": {"outcome": {"outcome": "cancelled"}}})
}

fn chunk_text(update: &Value) -> String {
    let content = update.get("content").unwrap_or(&NULL);
    if let Some(text) = content.as_str() {
        return text.to_string();
    }
    s(content, "text").to_string()
}

impl Parser {
    pub(super) fn acp(&mut self, m: &Value) -> Vec<Note> {
        let method = s(m, "method");
        if let Some(id) = m.get("id") {
            if !method.is_empty() {
                return self.acp_request(id, method, m.get("params").unwrap_or(&NULL));
            }
            return self.acp_answer(id, m);
        }
        if method == "session/update" {
            return self.acp_update(m.get("params").unwrap_or(&NULL));
        }
        if !method.is_empty() {
            let name = super::sanitize_event_type(method);
            return vec![Note::UnknownEvent(name), Note::Log(format!("acp: skipped {method}"))];
        }
        Vec::new()
    }

    fn acp_request(&mut self, id: &Value, method: &str, params: &Value) -> Vec<Note> {
        if method == "session/request_permission" {
            if self.acp.cancelled {
                self.writes.push(cancelled_answer(id).to_string());
                return vec![Note::Log("acp: permission asked while cancelling; cancelled".into())];
            }
            self.acp.open_asks.push(id.clone());
            let p = permission_of(id, params);
            let waits = p.waits();
            return waits.into_iter().chain([Note::Permission(p)]).collect();
        }
        // File and terminal services were not offered. A call anyway is method not found.
        self.writes.push(method_not_found(id));
        let name = super::sanitize_event_type(method);
        vec![
            Note::UnknownEvent(name),
            Note::Log(format!("acp: {method} was not offered")),
        ]
    }

    fn acp_answer(&mut self, id: &Value, m: &Value) -> Vec<Note> {
        if let Some(e) = m.get("error") {
            let message = e.get("message").and_then(Value::as_str).unwrap_or("an error");
            let code = e.get("code").and_then(Value::as_i64).unwrap_or(0);
            if id.as_u64() == Some(AUTH_ID) {
                self.acp.auth_in_flight = false;
            }
            if id.as_u64() == Some(SESSION_ID) && (code == -32000 || message.to_ascii_lowercase().contains("auth")) {
                if let Some(method) = self
                    .acp
                    .auth_methods
                    .iter()
                    .find(|m| {
                        let lower = m.to_ascii_lowercase();
                        !lower.contains("oauth")
                            && !lower.contains("login")
                            && !self.acp.tried_auth.iter().any(|t| t == *m)
                    })
                    .cloned()
                {
                    self.acp.tried_auth.push(method.clone());
                    self.acp.authed = false;
                    self.acp.auth_in_flight = true;
                    self.writes.push(
                        json!({"jsonrpc": "2.0", "id": AUTH_ID, "method": "authenticate",
                               "params": {"methodId": method}})
                        .to_string(),
                    );
                    return vec![Note::Log(format!("acp: signing in with {method}"))];
                }
                if !self.acp.tried_auth.is_empty() {
                    return self.fail(format!("acp: authentication failed ({})", short(message, 200)));
                }
                return self.fail(
                    "acp: the agent needs a sign-in that Ringo does not take in a turn; sign in with the agent's own command"
                        .into(),
                );
            }
            return self.fail(format!("acp: {}", short(message, 200)));
        }
        let n = id.as_u64();
        if n == Some(INIT_ID) {
            if std::mem::replace(&mut self.acp.init, true) {
                return self.fail("acp: initialize was answered twice".into());
            }
            let version = m.pointer("/result/protocolVersion").and_then(Value::as_u64);
            if version != Some(PROTOCOL_VERSION) {
                return self.fail(format!(
                    "acp: the agent answered protocol version {}, and Ringo speaks {PROTOCOL_VERSION}",
                    version.map(|v| v.to_string()).unwrap_or_else(|| "none".into())
                ));
            }
            let caps = m.pointer("/result/agentCapabilities").unwrap_or(&NULL);
            self.acp.load_session = caps.get("loadSession").and_then(Value::as_bool).unwrap_or(false);
            self.acp.can_resume = caps.pointer("/sessionCapabilities/resume").is_some();
            self.acp.auth_methods = m
                .pointer("/result/authMethods")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let mut notes = Vec::new();
            if let Some(version) = m
                .pointer("/result/agentInfo/version")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
            {
                notes.push(Note::CliVersion(version.to_string()));
            }
            // Try the session first. Authenticate only if the agent then says it must, and only with a
            // method that does not open a browser or a terminal.
            self.acp.authed = true;
            self.acp_send_session();
            return notes;
        }
        if n == Some(AUTH_ID) {
            if !self.acp.init {
                return self.fail("acp: authenticate was answered before initialize".into());
            }
            if !std::mem::replace(&mut self.acp.auth_in_flight, false) {
                return self.fail("acp: authenticate was answered unexpectedly".into());
            }
            self.acp.authed = true;
            self.acp.session.clear();
            self.acp.prompt_sent = false;
            self.acp_send_session();
            return Vec::new();
        }
        if n == Some(SESSION_ID) {
            if !self.acp.authed {
                return self.fail("acp: the session was answered before the start finished".into());
            }
            if !self.acp.session.is_empty() && self.acp.prompt_sent {
                return self.fail("acp: the session was answered twice".into());
            }
            let session = m
                .pointer("/result/sessionId")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| self.acp.resume.clone())
                .unwrap_or_default();
            if session.is_empty() {
                return self.fail("acp: the session answer names no session".into());
            }
            self.acp.session = session.clone();
            self.writes.push(
                json!({"jsonrpc": "2.0", "id": PROMPT_ID, "method": "session/prompt",
                       "params": {"sessionId": session, "prompt": [{"type": "text", "text": self.acp.prompt}]}})
                .to_string(),
            );
            self.acp.prompt_sent = true;
            return vec![Note::Session(self.acp.session.clone())];
        }
        if n == Some(PROMPT_ID) {
            if !self.acp.prompt_sent {
                return self.fail("acp: the turn was answered before it was asked for".into());
            }
            if std::mem::replace(&mut self.acp.prompt_acked, true) {
                return self.fail("acp: the turn was answered twice".into());
            }
            let reason = m.pointer("/result/stopReason").and_then(Value::as_str).unwrap_or("");
            if reason.is_empty() {
                return self.fail("acp: the turn ended with no stopReason".into());
            }
            if !self.reply.is_empty() {
                // already collected from chunks
            }
            self.completed = 1;
            if reason == "end_turn" {
                if self.reply.trim().is_empty() {
                    return self.fail("no final reply".into());
                }
                return vec![Note::Reply(self.reply.clone())];
            }
            return self.fail(format!("acp: the turn stopped ({reason})"));
        }
        self.fail(format!("acp: an answer to a request never made (id {id})"))
    }

    fn acp_send_session(&mut self) {
        let cwd = self.acp.cwd.clone();
        let servers = if self.acp.mcp_servers.is_array() {
            self.acp.mcp_servers.clone()
        } else {
            json!([])
        };
        let (method, mut params) = match &self.acp.resume {
            Some(id) if self.acp.can_resume => (
                "session/resume",
                json!({"sessionId": id, "cwd": cwd, "mcpServers": servers}),
            ),
            Some(id) if self.acp.load_session => (
                "session/load",
                json!({"sessionId": id, "cwd": cwd, "mcpServers": servers}),
            ),
            _ => ("session/new", json!({"cwd": cwd, "mcpServers": servers})),
        };
        if method == "session/new" {
            params = json!({"cwd": cwd, "mcpServers": servers});
        }
        self.writes
            .push(json!({"jsonrpc": "2.0", "id": SESSION_ID, "method": method, "params": params}).to_string());
    }

    fn acp_update(&mut self, params: &Value) -> Vec<Note> {
        if !self.acp.session.is_empty()
            && params
                .get("sessionId")
                .and_then(Value::as_str)
                .is_some_and(|id| id != self.acp.session)
        {
            return Vec::new();
        }
        let update = params.get("update").unwrap_or(&NULL);
        let kind = s(update, "sessionUpdate");
        match kind {
            "agent_message_chunk" => {
                let text = chunk_text(update);
                if text.is_empty() {
                    return Vec::new();
                }
                self.reply.push_str(&text);
                vec![Note::Partial(text)]
            }
            "agent_thought_chunk" => {
                let text = chunk_text(update);
                if self.thinking.is_none() {
                    let mut notes = vec![self.begin_thinking()];
                    if !text.is_empty() {
                        notes.push(self.more_thinking(&text, None));
                    }
                    notes
                } else if !text.is_empty() {
                    vec![self.more_thinking(&text, None)]
                } else {
                    Vec::new()
                }
            }
            "user_message_chunk" => Vec::new(),
            "tool_call" | "tool_call_update" => {
                let title = s(update, "title");
                let status = s(update, "status");
                let kind = s(update, "kind");
                let mut notes = Vec::new();
                if kind == "execute" {
                    notes.push(Note::Ran);
                }
                if let Some(locs) = update.get("locations").and_then(Value::as_array) {
                    for loc in locs {
                        let path = s(loc, "path");
                        if !path.is_empty() {
                            if kind == "read" || kind == "search" {
                                notes.push(Note::Read(path.to_string()));
                            } else {
                                notes.push(Note::Touched(path.to_string()));
                            }
                        }
                    }
                }
                let line = if title.is_empty() {
                    format!("{STARTED}{}", s(update, "toolCallId"))
                } else if status == "failed" {
                    format!("{FAILED}{title}")
                } else if status == "completed" {
                    title.to_string()
                } else {
                    format!("{STARTED}{title}")
                };
                notes.push(Note::Step(line));
                notes
            }
            "usage_update" => {
                let mut notes = Vec::new();
                if let Some(used) = update.get("used").and_then(Value::as_u64) {
                    notes.push(Note::Context(used));
                }
                if let Some(size) = update.get("size").and_then(Value::as_u64) {
                    notes.push(Note::Window(size));
                }
                if let Some(cost) = update
                    .pointer("/cost/amount")
                    .and_then(Value::as_f64)
                    .or_else(|| update.get("cost").and_then(Value::as_f64))
                {
                    notes.push(Note::CostUsd(cost));
                }
                notes
            }
            "plan"
            | "available_commands_update"
            | "current_mode_update"
            | "config_option_update"
            | "session_info_update" => Vec::new(),
            "" => self.fail("acp: a session update with no name".into()),
            other => {
                let name = super::sanitize_event_type(other);
                vec![
                    Note::UnknownEvent(name),
                    Note::Log(format!("acp: skipped update {other}")),
                ]
            }
        }
    }

    /// Stop the turn: `session/cancel`, then every open permission as cancelled.
    pub fn acp_cancel(&mut self) -> Vec<String> {
        if self.style != super::Style::Acp || self.acp.session.is_empty() {
            return Vec::new();
        }
        self.acp.cancelled = true;
        let mut out = vec![
            json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": self.acp.session}})
                .to_string(),
        ];
        for id in self.acp.open_asks.drain(..) {
            out.push(cancelled_answer(&id).to_string());
        }
        out
    }
}

/// The first line written to an ACP agent.
pub fn initialize_line() -> String {
    json!({
        "jsonrpc": "2.0",
        "id": INIT_ID,
        "method": "initialize",
        "params": {
            "protocolVersion": PROTOCOL_VERSION,
            "clientCapabilities": {},
            "clientInfo": {"name": "ringo", "title": "Ringo", "version": env!("CARGO_PKG_VERSION")}
        }
    })
    .to_string()
}
