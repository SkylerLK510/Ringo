//! Agent Client Protocol: JSON-RPC 2.0, one message a line, over the agent's stdin and stdout.

use super::{FAILED, NULL, Note, Parser, Permission, STARTED, edit_rows, preview, s, short};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Protocol version Ringo speaks. An agent that answers with another is stopped.
const PROTOCOL_VERSION: u64 = 1;

/// The one way to sign in that a turn uses: it takes a login the agent saved. The others want a key, which would bill
/// it, or start a sign-in in a browser or a terminal, which a turn has not.
const SAVED_LOGIN: &str = "cached_token";

/// How much of one part of a question is shown.
const SHOWN: usize = 8_000;

/// What the agent is asked for, one at a time.
#[derive(Clone, Copy, Default, PartialEq)]
enum Step {
    #[default]
    Init,
    Auth,
    Session,
    Prompt,
    Over,
}

#[derive(Default)]
pub(super) struct AcpState {
    cwd: String,
    prompt: String,
    mcp_servers: Vec<Value>,
    resume: Option<String>,
    /// The request whose answer comes next.
    step: Step,
    /// Monotonically increasing JSON-RPC request IDs.
    next_id: u64,
    /// The JSON-RPC ID of the single in-flight request (initialized to 1 for `initialize`).
    pending_id: u64,
    /// The method that goes on with `resume`, when the agent has one.
    goes_on: Option<&'static str>,
    /// The agent offers `SAVED_LOGIN`, and it was not tried yet.
    saved_login: bool,
    session: String,
    calls: HashMap<String, Call>,
    /// Pending permission request IDs keyed by `toolCallId`, so early tool completion can withdraw them.
    pending_asks: HashMap<String, Vec<String>>,
}

/// What is known of a tool call: an update names only what is new.
#[derive(Clone, Default)]
struct Call {
    seen_update: bool,
    title: String,
    kind: String,
    name: String,
    input: Value,
    content: Value,
    locations: Value,
    reported_paths: HashSet<String>,
    done: bool,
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

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Where a server's program is, as ACP wants its full path: a name is looked for on PATH, a path is from `cwd`.
fn full_path(command: &str, cwd: &str) -> Option<String> {
    full_path_in(command, cwd, std::env::var_os("PATH").as_deref())
}

pub(super) fn full_path_in(command: &str, cwd: &str, paths: Option<&std::ffi::OsStr>) -> Option<String> {
    let named = Path::new(command);
    let folders = match named.components().count() > 1 {
        true => vec![Path::new(cwd).to_path_buf()],
        false => std::env::split_paths(paths?)
            .map(|folder| Path::new(cwd).join(folder))
            .collect(),
    };
    // on Windows a program is found by the ending of its name, which is left out
    let endings: Vec<String> = if cfg!(windows) && named.extension().is_none() {
        let from_env: Vec<String> = std::env::var("PATHEXT")
            .ok()
            .into_iter()
            .flat_map(|v| {
                v.split(';')
                    .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
                    .filter(|e| !e.is_empty())
                    .collect::<Vec<_>>()
            })
            .collect();
        if from_env.is_empty() {
            vec!["exe".into(), "cmd".into(), "bat".into()]
        } else {
            from_env
        }
    } else {
        vec![String::new()]
    };
    let found = folders
        .iter()
        .flat_map(|folder| {
            endings.iter().map(move |ending| {
                if ending.is_empty() {
                    folder.join(named)
                } else {
                    folder.join(named).with_extension(ending)
                }
            })
        })
        .find(|file| is_executable_file(file))?;
    Some(std::path::absolute(found).ok()?.to_string_lossy().into_owned())
}

impl AcpState {
    pub(super) fn start(cwd: String, prompt: String, mcp_servers: Value, resume: Option<String>) -> Self {
        Self {
            cwd,
            prompt,
            mcp_servers: mcp_servers.as_array().cloned().unwrap_or_default(),
            resume,
            step: Step::Init,
            next_id: 2,
            pending_id: 1,
            ..Self::default()
        }
    }

    fn next_request(&mut self, step: Step, method: &str, params: Value) -> String {
        let id = self.next_id.max(1);
        self.next_id = id + 1;
        self.pending_id = id;
        self.step = step;
        request(id, method, params)
    }
}

fn request(id: u64, method: &str, params: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
}

/// Whether a `session/resume` or `session/load` error indicates the session itself cannot be resumed
/// rather than a rate limit, invalid `cwd`, or MCP failure that would also fail on `session/new`.
fn should_fallback_new_session(code: Option<i64>, why: &str) -> bool {
    if matches!(code, Some(-32700 | -32600 | -32000)) {
        return false;
    }
    let lower = why.to_ascii_lowercase();
    if [
        "session not found",
        "no session found",
        "unknown session",
        "no such session",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
    {
        return true;
    }
    if code == Some(-32602) {
        return false;
    }
    for non_session in [
        "cwd",
        "working directory",
        "directory does not exist",
        "no such directory",
        "mcp",
        "rate limit",
        "quota",
        "credits",
        "too many requests",
        "resource_exhausted",
        "overloaded",
        "unauthorized",
        "forbidden",
    ] {
        if lower.contains(non_session) {
            return false;
        }
    }
    true
}

/// The first line written to an ACP agent.
pub fn initialize_line() -> String {
    // no file and no terminal service is offered: the agent works with its own tools, in its copy
    let params = json!({"protocolVersion": PROTOCOL_VERSION, "clientCapabilities": {},
                        "clientInfo": {"name": "ringo", "title": "Ringo", "version": env!("CARGO_PKG_VERSION")}});
    request(1, "initialize", params)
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
    let mut out = String::new();
    if !session.is_empty() {
        let cancel = json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": session}});
        out.push_str(&format!("{cancel}\n"));
    }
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
                let session_id = s(params, "sessionId");
                let wrong_session = !session_id.is_empty() && session_id != self.acp.session;
                if self.acp.step != Step::Prompt || wrong_session {
                    let cancelled =
                        json!({"jsonrpc": "2.0", "id": id, "result": {"outcome": {"outcome": "cancelled"}}});
                    self.writes.push(cancelled.to_string());
                    return vec![Note::Log("acp: cancelled out-of-turn permission request".into())];
                }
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
    fn acp_permission(&mut self, id: &Value, params: &Value) -> Permission {
        let update = params.get("toolCall").unwrap_or(&NULL);
        let call_id = s(update, "toolCallId");
        let perm_id = id.to_string();
        let call = if !call_id.is_empty() {
            let entry = self.acp.calls.entry(call_id.to_string()).or_default();
            entry.take(update);
            self.acp
                .pending_asks
                .entry(call_id.to_string())
                .or_default()
                .push(perm_id.clone());
            entry.clone()
        } else {
            let mut ephemeral = Call::default();
            ephemeral.take(update);
            ephemeral
        };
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
            id: perm_id,
            tool: "acp".into(),
            input: json!({"allowOnce": once, "rejectOnce": option("reject_once"), "wants": call.wants()}),
            what,
            rule: String::new(),
            ..Permission::default()
        }
    }

    fn acp_answer(&mut self, id: &Value, m: &Value) -> Vec<Note> {
        let step = self.acp.step;
        if step == Step::Over || id.as_u64() != Some(self.acp.pending_id) {
            return self.fail(format!("acp: an answer to a request not made (id {id})"));
        }
        if let Some(e) = m.get("error") {
            let raw_why = s(e, "message");
            let why = short(raw_why, 200);
            let code = e.get("code").and_then(Value::as_i64);
            // -32000: "authentication required"
            let must_sign_in = code == Some(-32000);
            if step == Step::Session && must_sign_in && std::mem::take(&mut self.acp.saved_login) {
                let req = self
                    .acp
                    .next_request(Step::Auth, "authenticate", json!({"methodId": SAVED_LOGIN}));
                self.writes.push(req);
                return vec![Note::Log(format!("acp: signing in with {SAVED_LOGIN}"))];
            }
            if let Some(limit) = crate::limits::agy_limit(raw_why, self.clock.unix) {
                return self.limit_hit(limit);
            }
            if step == Step::Session
                && !must_sign_in
                && self.acp.goes_on.is_some()
                && should_fallback_new_session(code, raw_why)
                && self.acp.resume.take().is_some()
            {
                self.acp_open();
                return vec![Note::Log(format!(
                    "the agent could not go on with the earlier conversation ({why}): it starts a new one, with \
                     the files and not what was said"
                ))];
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
                let prompt = json!([{"type": "text", "text": self.acp.prompt}]);
                let params = json!({"sessionId": session, "prompt": prompt});
                let req = self.acp.next_request(Step::Prompt, "session/prompt", params);
                self.writes.push(req);
                vec![Note::Session(session)]
            }
            Step::Prompt | Step::Over => {
                self.acp.step = Step::Over;
                self.completed = 1;
                let mut notes: Vec<Note> = self.end_thinking().into_iter().collect();
                match s(result, "stopReason") {
                    "" => {
                        notes.extend(self.fail("acp: the turn ended with no stopReason".into()));
                        notes
                    }
                    "end_turn" if self.reply.trim().is_empty() => {
                        notes.extend(self.fail("no final reply".into()));
                        notes
                    }
                    "end_turn" => {
                        notes.push(Note::Reply(self.reply.clone()));
                        notes
                    }
                    reason => {
                        notes.extend(self.fail(format!("the agent stopped early ({})", short(reason, 80))));
                        notes
                    }
                }
            }
        }
    }

    /// Asks for the turn's session: a new one, or the one it goes on with. Signing in comes only after the agent says
    /// it must.
    fn acp_open(&mut self) {
        let mut params = json!({"cwd": self.acp.cwd, "mcpServers": self.acp.mcp_servers});
        let method = match (&self.acp.resume, self.acp.goes_on) {
            (Some(id), Some(method)) => {
                params["sessionId"] = id.as_str().into();
                method
            }
            _ => "session/new",
        };
        let req = self.acp.next_request(Step::Session, method, params);
        self.writes.push(req);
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
            "tool_call" | "tool_call_update" => {
                let mut notes: Vec<Note> = self.end_thinking().into_iter().collect();
                notes.extend(self.acp_call(update));
                notes
            }
            // how full the conversation is; its cost is of the whole conversation, so no turn's
            "usage_update" => {
                let n = |key| update.get(key).and_then(Value::as_u64);
                let (used, size) = (n("used").map(Note::Context), n("size").map(Note::Window));
                used.into_iter().chain(size).collect()
            }
            "current_mode_update" => {
                let mode = s(update, "currentModeId");
                if mode.is_empty() {
                    Vec::new()
                } else {
                    vec![Note::Log(format!("acp: mode changed to {}", short(mode, 80)))]
                }
            }
            "config_option_update" => {
                let id = s(update, "configId");
                let val = s(update, "currentValue");
                if !id.is_empty() {
                    if val.is_empty() {
                        vec![Note::Log(format!("acp: config {} updated", short(id, 80)))]
                    } else {
                        vec![Note::Log(format!(
                            "acp: config {} changed to {}",
                            short(id, 80),
                            short(val, 80)
                        ))]
                    }
                } else {
                    let items: Vec<String> = update["configOptions"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|opt| {
                            let id = s(opt, "id");
                            if id.is_empty() {
                                return None;
                            }
                            let val = s(opt, "currentValue");
                            Some(if val.is_empty() {
                                short(id, 40)
                            } else {
                                format!("{}={}", short(id, 40), short(val, 40))
                            })
                        })
                        .collect();
                    if items.is_empty() {
                        Vec::new()
                    } else {
                        vec![Note::Log(format!("acp: config updated ({})", items.join(", ")))]
                    }
                }
            }
            "user_message_chunk" | "plan" | "available_commands_update" | "session_info_update" => Vec::new(),
            other => vec![Note::UnknownEvent(super::sanitize_event_type(other))],
        }
    }

    /// A tool call when it starts and when it ends, and the files it names.
    fn acp_call(&mut self, update: &Value) -> Vec<Note> {
        let id = s(update, "toolCallId").to_string();
        let status = s(update, "status");
        let is_terminal = matches!(status, "completed" | "failed");
        let mut ephemeral = Call::default();
        let call = if id.is_empty() {
            &mut ephemeral
        } else {
            self.acp.calls.entry(id.clone()).or_default()
        };
        let first = !call.seen_update;
        call.seen_update = true;
        call.take(update);
        if is_terminal && call.done {
            return Vec::new();
        }
        if is_terminal {
            call.done = true;
        }
        let (title, kind) = (short(&call.title, 200), call.kind.clone());
        let shown = if title.is_empty() { "a tool" } else { title.as_str() };
        let step = match status {
            "completed" => Some(shown.to_string()),
            "failed" => Some(format!("{FAILED}{shown}")),
            _ => first.then(|| format!("{STARTED}{shown}")),
        };
        let mut notes: Vec<Note> = (first && kind == "execute").then_some(Note::Ran).into_iter().collect();
        let paths: Vec<String> = call
            .locations
            .as_array()
            .into_iter()
            .flatten()
            .map(|place| s(place, "path").to_string())
            .filter(|p| !p.is_empty())
            .collect();
        for path in paths {
            match kind.as_str() {
                "edit" | "delete" | "move" if call.reported_paths.insert(path.clone()) => {
                    notes.push(Note::Touched(path))
                }
                "read" if call.reported_paths.insert(path.clone()) => notes.push(Note::Read(path)),
                _ => {}
            }
        }
        if is_terminal
            && !id.is_empty()
            && let Some(perm_ids) = self.acp.pending_asks.remove(&id)
        {
            for perm_id in perm_ids {
                notes.push(Note::Withdraw(perm_id));
            }
        }
        notes.extend(step.map(Note::Step));
        notes
    }
}
