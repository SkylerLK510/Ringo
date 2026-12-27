//! Agent Client Protocol: JSON-RPC 2.0, one message a line, over the agent's stdin and stdout.

use super::{FAILED, NULL, Note, Parser, Permission, STARTED, edit_rows, preview, s, short};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;

/// Protocol version Ringo speaks. An agent that answers with another is stopped.
const PROTOCOL_VERSION: u64 = 1;

/// The one way to sign in that a turn uses: it takes a login the agent saved. The others want a key, which would bill
/// it, or start a sign-in in a browser or a terminal, which a turn has not.
const SAVED_LOGIN: &str = "cached_token";

/// How much of one part of a question is shown.
const SHOWN: usize = 8_000;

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
    /// The agent offers `SAVED_LOGIN`, and it was not tried yet.
    saved_login: bool,
    session: String,
    calls: HashMap<String, Call>,
}

/// What is known of a tool call: an update names only what is new.
#[derive(Clone, Default)]
struct Call {
    title: String,
    kind: String,
    name: String,
    input: Value,
    content: Value,
    locations: Value,
}

impl Call {
    fn take(&mut self, update: &Value) {
        for (kept, key) in [
            (&mut self.title, "title"),
            (&mut self.kind, "kind"),
            (&mut self.name, "name"),
        ] {
            if !s(update, key).is_empty() {
                *kept = s(update, key).to_string();
            }
        }
        for (kept, key) in [
            (&mut self.input, "rawInput"),
            (&mut self.content, "content"),
            (&mut self.locations, "locations"),
        ] {
            if let Some(new) = update.get(key).filter(|v| !v.is_null()) {
                *kept = new.clone();
            }
        }
    }

    /// What the agent wants to do, in a few words.
    fn wants(&self) -> String {
        match self.kind.as_str() {
            "execute" => "run a command".into(),
            "edit" => "change a file".into(),
            "delete" => "delete a file".into(),
            "move" => "move a file".into(),
            "read" => "read a file".into(),
            "search" => "search".into(),
            "fetch" => "fetch from the network".into(),
            "switch_mode" => "change its mode".into(),
            _ if !self.name.is_empty() => format!("use {}", short(&self.name, 40)),
            _ => "use a tool".into(),
        }
    }

    /// The call as the owner is asked about it: its title, then all that says what it would do.
    fn question(&self) -> String {
        let title = match self.title.as_str() {
            "" => "an action it does not name",
            title => title,
        };
        let mut what = bounded(title);
        let mut input = self.input.clone();
        let command = input.as_object_mut().and_then(|input| {
            let line = match input.get("command")? {
                Value::String(line) => line.clone(),
                Value::Array(words) => words.iter().map(Value::as_str).collect::<Option<Vec<_>>>()?.join(" "),
                _ => return None,
            };
            input.remove("command");
            Some(line)
        });
        let command = command.unwrap_or_default();
        if !command.is_empty() && command != self.title {
            what.push_str(&format!(": {}", bounded(&command)));
        }
        let input = match input {
            Value::Null => String::new(),
            Value::String(text) => text,
            Value::Object(rest) if rest.is_empty() => String::new(),
            other => other.to_string(),
        };
        if !input.is_empty() && input != self.title {
            what.push_str(&format!("\ninput: {}", bounded(&input)));
        }
        let mut content = Vec::new();
        for part in self.content.as_array().into_iter().flatten() {
            match s(part, "type") {
                "content" => {
                    let inner = part.get("content").unwrap_or(&NULL);
                    match s(inner, "text") {
                        "" => content.push(inner.to_string()),
                        text if text != self.title && text != command => content.push(text.to_string()),
                        _ => {}
                    }
                }
                "diff" => {
                    let rows = edit_rows(s(part, "oldText"), s(part, "newText"));
                    content.push(format!("change to {}:{}", s(part, "path"), preview(&rows, 40)));
                }
                // one that runs already, and Ringo offers none
                "terminal" => {}
                _ => content.push(part.to_string()),
            }
        }
        if !content.is_empty() {
            what.push_str(&format!("\n{}", bounded(&content.join("\n"))));
        }
        let places: Vec<String> = self
            .locations
            .as_array()
            .into_iter()
            .flatten()
            .map(|place| match place.get("line").and_then(Value::as_u64) {
                Some(line) => format!("{}:{line}", s(place, "path")),
                None => s(place, "path").to_string(),
            })
            .collect();
        if !places.is_empty() {
            what.push_str(&format!("\nfiles: {}", bounded(&places.join(", "))));
        }
        what
    }
}

/// Text for the owner, cut only where it is very long, and then saying so.
fn bounded(text: &str) -> String {
    match text.char_indices().nth(SHOWN) {
        Some((end, _)) => format!(
            "{}… (cut: {} more characters are not shown)",
            &text[..end],
            text[end..].chars().count()
        ),
        None => text.to_string(),
    }
}

/// Where a server's program is, as ACP wants its full path: a name is looked for on PATH, a path is from `cwd`.
fn full_path(command: &str, cwd: &str) -> Option<String> {
    let named = Path::new(command);
    let folders = match named.components().count() > 1 {
        true => vec![Path::new(cwd).to_path_buf()],
        false => std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|folder| Path::new(cwd).join(folder))
            .collect(),
    };
    // on Windows a program is found by the ending of its name, which is left out
    let endings: &[&str] = match cfg!(windows) && named.extension().is_none() {
        true => &["exe", "cmd", "bat"],
        false => &[""],
    };
    let found = folders
        .iter()
        .flat_map(|folder| {
            endings.iter().map(move |ending| match *ending {
                "" => folder.join(named),
                ending => folder.join(named).with_extension(ending),
            })
        })
        .find(|file| file.is_file())?;
    Some(std::path::absolute(found).ok()?.to_string_lossy().into_owned())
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
    /// Whether an ACP agent was given the prompt: until then it is still starting.
    pub fn acp_prompted(&self) -> bool {
        matches!(self.acp.step, Step::Prompt | Step::Over)
    }

    pub(super) fn acp(&mut self, m: &Value) -> Vec<Note> {
        let method = s(m, "method");
        let params = m.get("params").unwrap_or(&NULL);
        match m.get("id") {
            // neither a request nor an answer to one: the request it was meant for would be waited on forever
            None | Some(Value::Null) if method.is_empty() => {
                if self.acp.step == Step::Over {
                    return Vec::new();
                }
                let why = m.pointer("/error/message").and_then(Value::as_str).unwrap_or("");
                let why = match why {
                    "" => String::new(),
                    why => format!(" ({})", short(why, 200)),
                };
                self.fail(format!("acp: the agent sent a message with no method and no id{why}"))
            }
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
            None => vec![Note::UnknownEvent(super::sanitize_event_type(method))],
        }
    }

    /// The permission request as the owner sees it. No rule stands for it, so each one is asked.
    fn acp_permission(&self, id: &Value, params: &Value) -> Permission {
        let update = params.get("toolCall").unwrap_or(&NULL);
        let known = self.acp.calls.get(s(update, "toolCallId"));
        let mut call = known.cloned().unwrap_or_default();
        call.take(update);
        let mut what = call.question();
        let option = |kind: &str| {
            let options = params.get("options").and_then(Value::as_array);
            let of_kind = options.into_iter().flatten().find(|o| s(o, "kind") == kind);
            of_kind.and_then(|o| o.get("optionId")).cloned().unwrap_or_default()
        };
        let once = option("allow_once");
        if once.is_null() {
            what.push_str("\n(it offers no yes for this once, so a yes only stops it)");
        }
        Permission {
            id: id.to_string(),
            tool: "acp".into(),
            input: json!({"allowOnce": once, "rejectOnce": option("reject_once"), "wants": call.wants()}),
            what,
            rule: String::new(),
            ..Permission::default()
        }
    }

    fn acp_answer(&mut self, id: &Value, m: &Value) -> Vec<Note> {
        let step = self.acp.step;
        if step == Step::Over || id.as_u64() != Some(step as u64) {
            return self.fail(format!("acp: an answer to a request not made (id {id})"));
        }
        if let Some(e) = m.get("error") {
            let why = short(s(e, "message"), 200);
            // -32000: "authentication required"
            let must_sign_in = e.get("code").and_then(Value::as_i64) == Some(-32000);
            if step == Step::Session {
                if must_sign_in && std::mem::take(&mut self.acp.saved_login) {
                    self.acp.step = Step::Auth;
                    self.writes
                        .push(request(Step::Auth, "authenticate", json!({"methodId": SAVED_LOGIN})));
                    return vec![Note::Log(format!("acp: signing in with {SAVED_LOGIN}"))];
                }
                // the earlier conversation could not be had; asking for it again would fail every later turn too
                if !must_sign_in && self.acp.goes_on.is_some() && self.acp.resume.take().is_some() {
                    self.acp_open();
                    return vec![Note::Log(format!(
                        "the agent could not go on with the earlier conversation ({why}): it starts a new one, with \
                         the files and not what was said"
                    ))];
                }
            }
            return self.fail(match must_sign_in || step == Step::Auth {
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
                let by_address = can.pointer("/mcpCapabilities/http") == Some(&true.into());
                for mut server in std::mem::take(&mut self.acp.mcp_servers) {
                    let left_out = match s(&server, "type") {
                        "http" if !by_address => Some("this agent takes no MCP server by its address".into()),
                        "http" => None,
                        _ => match full_path(s(&server, "command"), &self.acp.cwd) {
                            Some(path) => {
                                server["command"] = path.into();
                                None
                            }
                            None => Some(format!("no program {} was found", short(s(&server, "command"), 200))),
                        },
                    };
                    match left_out {
                        Some(why) => notes.push(Note::Log(format!("{} is left out: {why}", s(&server, "name")))),
                        None => self.acp.mcp_servers.push(server),
                    }
                }
                let offered = result.get("authMethods").and_then(Value::as_array);
                self.acp.saved_login = offered
                    .into_iter()
                    .flatten()
                    .any(|m| s(m, "id") == SAVED_LOGIN && matches!(s(m, "type"), "" | "agent"));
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
        let call = self.acp.calls.entry(id).or_default();
        call.take(update);
        let (title, kind) = (short(&call.title, 200), call.kind.as_str());
        let shown = if title.is_empty() { "a tool" } else { title.as_str() };
        let step = match s(update, "status") {
            "completed" => Some(shown.to_string()),
            "failed" => Some(format!("{FAILED}{shown}")),
            _ => first.then(|| format!("{STARTED}{shown}")),
        };
        let mut notes: Vec<Note> = (first && kind == "execute").then_some(Note::Ran).into_iter().collect();
        for place in update.get("locations").and_then(Value::as_array).into_iter().flatten() {
            let path = s(place, "path").to_string();
            match kind {
                "edit" | "delete" | "move" => notes.push(Note::Touched(path)),
                "read" => notes.push(Note::Read(path)),
                _ => {}
            }
        }
        notes.extend(step.map(Note::Step));
        notes
    }
}
