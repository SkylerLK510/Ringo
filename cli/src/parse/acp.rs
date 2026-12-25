//! Agent Client Protocol: JSON-RPC 2.0, one message a line, over the agent's stdin and stdout.

use super::{FAILED, NULL, Note, Parser, Permission, STARTED, s, short};
use serde_json::{Value, json};
use std::collections::HashMap;

/// Protocol version Ringo speaks. An agent that answers with another is stopped.
const PROTOCOL_VERSION: u64 = 1;

/// What the agent is asked for, one at a time. The number is the request's id.
#[derive(Clone, Copy, Default, PartialEq)]
enum Step {
    #[default]
    Init = 1,
    Auth = 2,
    Session = 3,
    Prompt = 4,
    Over = 5,
}

#[derive(Default)]
pub(super) struct AcpState {
    cwd: String,
    prompt: String,
    mcp_servers: Vec<Value>,
    resume: Option<String>,
    /// The request whose answer comes next.
    step: Step,
    /// The method that goes on with `resume`, when the agent has one.
    goes_on: Option<&'static str>,
    /// Ways to sign in that were not tried yet.
    sign_ins: Vec<String>,
    session: String,
    /// Each tool call's title and kind: an update names only what is new.
    calls: HashMap<String, (String, String)>,
}

impl AcpState {
    pub(super) fn start(cwd: String, prompt: String, mcp_servers: Value, resume: Option<String>) -> Self {
        Self {
            cwd,
            prompt,
            mcp_servers: mcp_servers.as_array().cloned().unwrap_or_default(),
            resume,
            ..Self::default()
        }
    }
}

fn request(step: Step, method: &str, params: Value) -> String {
    json!({"jsonrpc": "2.0", "id": step as u64, "method": method, "params": params}).to_string()
}

/// The ways to sign in that a turn may use: with what the agent's own login left behind. Not with a key, which would
/// bill it, nor in a browser or a terminal, which a turn has not.
fn sign_ins(answer: &Value) -> Vec<String> {
    const NOT: &[&str] = &[
        "key", "api", "env", "vertex", "bedrock", "gateway", "oauth", "login", "browser", "terminal",
    ];
    let methods = answer.pointer("/result/authMethods").and_then(Value::as_array);
    methods
        .into_iter()
        .flatten()
        .filter(|m| matches!(s(m, "type"), "" | "agent"))
        .map(|m| s(m, "id"))
        .filter(|id| !id.is_empty() && !NOT.iter().any(|n| id.to_ascii_lowercase().contains(n)))
        .map(str::to_string)
        .collect()
}

/// The first line written to an ACP agent.
pub fn initialize_line() -> String {
    // no file and no terminal service is offered: the agent works with its own tools, in its copy
    let params = json!({"protocolVersion": PROTOCOL_VERSION, "clientCapabilities": {},
                        "clientInfo": {"name": "ringo", "title": "Ringo", "version": env!("CARGO_PKG_VERSION")}});
    request(Step::Init, "initialize", params)
}

/// The owner's answer to a permission request. An `allow_always` is never chosen: Ringo keeps the owner's rules.
pub fn permission_answer(p: &Permission, allow: bool) -> Value {
    let option = p.input.get(if allow { "allowOnce" } else { "rejectOnce" });
    let outcome = match option.and_then(Value::as_str) {
        Some(option_id) => json!({"outcome": "selected", "optionId": option_id}),
        None => json!({"outcome": "cancelled"}),
    };
    let id: Value = serde_json::from_str(&p.id).unwrap_or_default();
    json!({"jsonrpc": "2.0", "id": id, "result": {"outcome": outcome}})
}

/// What a turn's agent is sent when the owner stops it: the cancel, and each open question answered with it.
pub fn cancel_lines<'a>(session: &str, asks: impl Iterator<Item = &'a Permission>) -> String {
    let cancel = json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": session}});
    let mut out = format!("{cancel}\n");
    for p in asks {
        let id: Value = serde_json::from_str(&p.id).unwrap_or_default();
        let answer = json!({"jsonrpc": "2.0", "id": id, "result": {"outcome": {"outcome": "cancelled"}}});
        out.push_str(&format!("{answer}\n"));
    }
    out
}

fn chunk_text(update: &Value) -> &str {
    let content = update.get("content").unwrap_or(&NULL);
    content.as_str().unwrap_or_else(|| s(content, "text"))
}

impl Parser {
    pub(super) fn acp(&mut self, m: &Value) -> Vec<Note> {
        let method = s(m, "method");
        let params = m.get("params").unwrap_or(&NULL);
        match m.get("id") {
            Some(id) if method.is_empty() => self.acp_answer(id, m),
            Some(id) if method == "session/request_permission" => {
                let p = self.acp_permission(id, params);
                let waits = p.waits();
                waits.into_iter().chain([Note::Permission(p)]).collect()
            }
            Some(id) => {
                // it uses a service that was not offered
                let error = json!({"code": -32601, "message": "method not found"});
                self.writes
                    .push(json!({"jsonrpc": "2.0", "id": id, "error": error}).to_string());
                vec![
                    Note::UnknownEvent(super::sanitize_event_type(method)),
                    Note::Log(format!("acp: {} was not offered", short(method, 80))),
                ]
            }
            None if method == "session/update" => self.acp_update(params),
            None if method.is_empty() => Vec::new(),
            None => vec![Note::UnknownEvent(super::sanitize_event_type(method))],
        }
    }

    /// The permission request as the owner sees it. No rule stands for it, so each one is asked.
    fn acp_permission(&self, id: &Value, params: &Value) -> Permission {
        let call = params.get("toolCall").unwrap_or(&NULL);
        let known = self.acp.calls.get(s(call, "toolCallId"));
        let mut what = match (s(call, "title"), known) {
            ("", Some((title, _))) => title.clone(),
            ("", None) => "an action it does not name".into(),
            (title, _) => title.to_string(),
        };
        // the command itself, when the title is only about it
        if let Some(command) = call.pointer("/rawInput/command").and_then(Value::as_str)
            && !what.contains(command)
        {
            what.push_str(&format!(": {command}"));
        }
        let option = |kind: &str| {
            let options = params.get("options").and_then(Value::as_array);
            let of_kind = options.into_iter().flatten().find(|o| s(o, "kind") == kind);
            of_kind.and_then(|o| o.get("optionId")).cloned().unwrap_or_default()
        };
        let once = option("allow_once");
        if once.is_null() {
            what.push_str(" (it offers no yes for this once, so a yes only stops it)");
        }
        Permission {
            id: id.to_string(),
            tool: "acp".into(),
            input: json!({"allowOnce": once, "rejectOnce": option("reject_once")}),
            what,
            rule: String::new(),
            wants: Box::default(),
        }
    }

    fn acp_answer(&mut self, id: &Value, m: &Value) -> Vec<Note> {
        let step = self.acp.step;
        if step == Step::Over || id.as_u64() != Some(step as u64) {
            return self.fail(format!("acp: an answer to a request not made (id {id})"));
        }
        if let Some(e) = m.get("error") {
            // -32000: "authentication required"
            let sign_in = step == Step::Session && e.get("code").and_then(Value::as_i64) == Some(-32000);
            if sign_in && !self.acp.sign_ins.is_empty() {
                let method = self.acp.sign_ins.remove(0);
                self.acp.step = Step::Auth;
                self.writes
                    .push(request(Step::Auth, "authenticate", json!({"methodId": method})));
                return vec![Note::Log(format!("acp: signing in with {}", short(&method, 80)))];
            }
            let why = short(s(e, "message"), 200);
            return self.fail(match sign_in || step == Step::Auth {
                true => format!("not signed in ({why}): sign in with the agent's own command"),
                false => format!("acp: {why}"),
            });
        }
        let result = m.get("result").unwrap_or(&NULL);
        match step {
            Step::Init => {
                let version = result.get("protocolVersion").unwrap_or(&NULL);
                if version.as_u64() != Some(PROTOCOL_VERSION) {
                    return self.fail(format!(
                        "acp: the agent speaks protocol version {version}, and Ringo {PROTOCOL_VERSION}"
                    ));
                }
                let mut notes = Vec::new();
                let version = result.pointer("/agentInfo/version").and_then(Value::as_str);
                notes.extend(version.map(|v| Note::CliVersion(v.to_string())));
                let can = result.get("agentCapabilities").unwrap_or(&NULL);
                self.acp.goes_on = if can.pointer("/sessionCapabilities/resume").is_some_and(|r| !r.is_null()) {
                    Some("session/resume")
                } else if can.get("loadSession") == Some(&true.into()) {
                    Some("session/load")
                } else {
                    None
                };
                if self.acp.resume.is_some() && self.acp.goes_on.is_none() {
                    self.acp.resume = None;
                    notes.push(Note::Log(
                        "this agent cannot go on with an earlier conversation: it has the files, and not what was said"
                            .into(),
                    ));
                }
                if can.pointer("/mcpCapabilities/http") != Some(&true.into()) {
                    let (http, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.acp.mcp_servers)
                        .into_iter()
                        .partition(|m| s(m, "type") == "http");
                    self.acp.mcp_servers = rest;
                    for m in http {
                        notes.push(Note::Log(format!(
                            "{} is left out: this agent takes no MCP server by its address",
                            s(&m, "name")
                        )));
                    }
                }
                self.acp.sign_ins = sign_ins(m);
                self.acp_open();
                notes
            }
            Step::Auth => {
                self.acp_open();
                Vec::new()
            }
            Step::Session => {
                let new = Some(s(result, "sessionId"))
                    .filter(|id| !id.is_empty())
                    .map(str::to_string);
                let Some(session) = new.or_else(|| self.acp.resume.clone()) else {
                    return self.fail("acp: the session answer names no session".into());
                };
                self.acp.session = session.clone();
                self.acp.step = Step::Prompt;
                let prompt = json!([{"type": "text", "text": self.acp.prompt}]);
                let params = json!({"sessionId": session, "prompt": prompt});
                self.writes.push(request(Step::Prompt, "session/prompt", params));
                vec![Note::Session(session)]
            }
            Step::Prompt | Step::Over => {
                self.acp.step = Step::Over;
                self.completed = 1;
                match s(result, "stopReason") {
                    "" => self.fail("acp: the turn ended with no stopReason".into()),
                    "end_turn" if self.reply.trim().is_empty() => self.fail("no final reply".into()),
                    "end_turn" => vec![Note::Reply(self.reply.clone())],
                    reason => self.fail(format!("the agent stopped early ({})", short(reason, 80))),
                }
            }
        }
    }

    /// Asks for the turn's session: a new one, or the one it goes on with. Signing in comes only after the agent says
    /// it must.
    fn acp_open(&mut self) {
        self.acp.step = Step::Session;
        let mut params = json!({"cwd": self.acp.cwd, "mcpServers": self.acp.mcp_servers});
        let method = match (&self.acp.resume, self.acp.goes_on) {
            (Some(id), Some(method)) => {
                params["sessionId"] = id.as_str().into();
                method
            }
            _ => "session/new",
        };
        self.writes.push(request(Step::Session, method, params));
    }

    fn acp_update(&mut self, params: &Value) -> Vec<Note> {
        // before the prompt, an agent tells the conversation it was asked to load again
        if self.acp.step != Step::Prompt || s(params, "sessionId") != self.acp.session {
            return Vec::new();
        }
        let update = params.get("update").unwrap_or(&NULL);
        match s(update, "sessionUpdate") {
            "agent_message_chunk" => {
                let text = chunk_text(update).to_string();
                self.reply.push_str(&text);
                let thought = self.end_thinking();
                let partial = (!text.is_empty()).then_some(Note::Partial(text));
                thought.into_iter().chain(partial).collect()
            }
            "agent_thought_chunk" => {
                let begun = self.thinking.is_none().then(|| self.begin_thinking());
                let more = self.more_thinking(chunk_text(update), None);
                begun.into_iter().chain([more]).collect()
            }
            "tool_call" | "tool_call_update" => self.acp_call(update),
            // how full the conversation is; its cost is of the whole conversation, so no turn's
            "usage_update" => {
                let n = |key| update.get(key).and_then(Value::as_u64);
                let (used, size) = (n("used").map(Note::Context), n("size").map(Note::Window));
                used.into_iter().chain(size).collect()
            }
            "user_message_chunk"
            | "plan"
            | "available_commands_update"
            | "current_mode_update"
            | "config_option_update"
            | "session_info_update" => Vec::new(),
            other => vec![Note::UnknownEvent(super::sanitize_event_type(other))],
        }
    }

    /// A tool call when it starts and when it ends, and the files it names.
    fn acp_call(&mut self, update: &Value) -> Vec<Note> {
        let id = s(update, "toolCallId").to_string();
        let first = !self.acp.calls.contains_key(&id);
        let (title, kind) = self.acp.calls.entry(id).or_default();
        for (kept, key) in [(&mut *title, "title"), (&mut *kind, "kind")] {
            if !s(update, key).is_empty() {
                *kept = short(s(update, key), 200);
            }
        }
        let shown = if title.is_empty() { "a tool" } else { title.as_str() };
        let step = match s(update, "status") {
            "completed" => Some(shown.to_string()),
            "failed" => Some(format!("{FAILED}{shown}")),
            _ => first.then(|| format!("{STARTED}{shown}")),
        };
        let mut notes: Vec<Note> = (first && kind == "execute").then_some(Note::Ran).into_iter().collect();
        for place in update.get("locations").and_then(Value::as_array).into_iter().flatten() {
            let path = s(place, "path").to_string();
            match kind.as_str() {
                "edit" | "delete" | "move" => notes.push(Note::Touched(path)),
                "read" => notes.push(Note::Read(path)),
                _ => {}
            }
        }
        notes.extend(step.map(Note::Step));
        notes
    }
}
