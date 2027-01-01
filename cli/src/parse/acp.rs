//! Agent Client Protocol: JSON-RPC 2.0, one message a line, over the agent's stdin and stdout.

use super::{FAILED, NULL, Note, Parser, Permission, ReasoningScope, STARTED, edit_rows, preview, s, short, u};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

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
    Setup,
}

pub(super) struct AcpState {
    cwd: String,
    prompt: String,
    mcp_servers: Vec<Value>,
    resume: Option<String>,
    /// The request whose answer comes next.
    step: Step,
    /// JSON-RPC id of the in-flight request (`initialize_line()` always sends id 1).
    pending_id: u64,
    /// Next monotonically increasing JSON-RPC request id to allocate.
    next_id: u64,
    /// The method that goes on with `resume`, when the agent has one.
    goes_on: Option<&'static str>,
    /// The agent offers `SAVED_LOGIN`, and it was not tried yet.
    saved_login: bool,
    session: String,
    calls: HashMap<String, Call>,
    /// The calls the owner was asked about.
    asked: HashSet<String>,
    /// Pending permission request ids keyed by `toolCallId`, so a call that finishes early withdraws its ask.
    pending_asks: HashMap<String, String>,
    /// The last of them that did not go ahead, by its title.
    refused: String,
    /// Say when a mutating or side-effectful action ran that nobody asked about.
    pub(super) tells_unasked: bool,
    /// The model the owner chose, for an agent that lists its models.
    pub(super) model: Option<String>,
    /// Requests that go before the prompt.
    setup: VecDeque<(&'static str, Value)>,
    /// Antigravity, which is known better than the protocol tells.
    pub(super) agy: Option<Agy>,
    /// Grok Build, likewise.
    pub(super) grok: Option<Grok>,
    /// The effort that was asked for last, whose refusal does not end the turn.
    trying: Option<String>,
}

impl Default for AcpState {
    fn default() -> Self {
        Self {
            cwd: String::new(),
            prompt: String::new(),
            mcp_servers: Vec::new(),
            resume: None,
            step: Step::Init,
            pending_id: 1,
            next_id: 2,
            goes_on: None,
            saved_login: false,
            session: String::new(),
            calls: HashMap::new(),
            asked: HashSet::new(),
            pending_asks: HashMap::new(),
            refused: String::new(),
            tells_unasked: false,
            model: None,
            setup: VecDeque::new(),
            agy: None,
            grok: None,
            trying: None,
        }
    }
}

/// How Antigravity is started so that it asks Ringo about everything (`agy acp`).
pub struct Agy {
    /// The folder it was told to read its settings from and to keep its log in. They are Ringo's: `agy acp` takes no
    /// `--settings`, and what the owner allowed in their own file would go ahead unasked (checked live, agy 1.6.7).
    pub folder: PathBuf,
    /// Requests that go before the prompt: the model, its effort and its mode.
    pub setup: VecDeque<(&'static str, Value)>,
}

/// How Grok Build is started (`grok agent stdio`). What is known of it here is from its published source
/// (xai-org/grok-build at 2bdd1d6), not from a run.
pub struct Grok {
    /// It puts each action to Ringo: what its owner chose in Grok itself, to approve everything or let Grok judge, is
    /// off for the session.
    pub asks: bool,
    pub effort: Option<String>,
}

/// The option of Grok's that sets its effort.
const GROK_EFFORT: &str = "reasoning_effort";

/// What Grok is told with a no, so that it goes on without the action. With no word it would end its turn there.
const GROK_GOES_ON: &str = "I said no to that action, so it did not run. Do not try it another way: go on without it, \
                            or stop and say what you need it for.";

/// The request for `effort`.
fn grok_effort(effort: &str) -> (&'static str, Value) {
    let choice = json!({"configId": GROK_EFFORT, "value": effort});
    ("session/set_config_option", choice)
}

/// The next lower effort, for a model that does not take this one. Below `high` a model that refuses takes none.
fn lower_effort(effort: &str) -> Option<&'static str> {
    match effort {
        "max" => Some("xhigh"),
        "xhigh" => Some("high"),
        _ => None,
    }
}

/// The efforts a model takes, where the agent says so beside its name, as Grok does.
pub(crate) fn acp_efforts(session: &Value, model: &str) -> Vec<String> {
    let all = session.pointer("/models/availableModels").and_then(Value::as_array);
    let this = all.into_iter().flatten().find(|m| s(m, "modelId") == model);
    let efforts = this.and_then(|m| m.pointer("/_meta/reasoningEfforts"));
    let named = |e: &Value| {
        let name = e.as_str().or(e["id"].as_str()).or(e["value"].as_str());
        name.map(String::from)
    };
    let efforts = efforts.and_then(Value::as_array).into_iter().flatten();
    efforts.filter_map(named).collect()
}

/// The part of a session's answer that says which models there are: a list of its own, or a choice among others.
fn model_choice(session: &Value) -> Option<&Value> {
    let choices = session.get("configOptions")?.as_array()?;
    choices
        .iter()
        .find(|c| s(c, "category") == "model" || s(c, "id") == "model")
}

/// The models an ACP agent offers, from its answer to `session/new`: the name to choose it by, what it is called, and
/// whether it runs now.
pub(crate) fn acp_models(session: &Value) -> Vec<(String, String, bool)> {
    let list = |v: Option<&Value>| v.and_then(Value::as_array).cloned().unwrap_or_default();
    let (all, key, now) = match model_choice(session) {
        Some(choice) => {
            // a choice may be in groups
            let options = list(choice.get("options")).into_iter();
            let flat = options.flat_map(|o| match o.get("options") {
                Some(inner) => list(Some(inner)),
                None => vec![o],
            });
            (flat.collect(), "value", s(choice, "currentValue"))
        }
        None => {
            let now = session.pointer("/models/currentModelId").and_then(Value::as_str);
            let all = list(session.pointer("/models/availableModels"));
            (all, "modelId", now.unwrap_or_default())
        }
    };
    let one = |m: Value| (s(&m, key).to_string(), s(&m, "name").to_string(), s(&m, key) == now);
    all.into_iter().map(one).filter(|(id, ..)| !id.is_empty()).collect()
}

/// The request that has the session run on `model`, when it offers it.
fn choose_model(session: &Value, model: &str) -> Option<(&'static str, Value)> {
    acp_models(session).iter().find(|(id, ..)| id == model)?;
    Some(match model_choice(session) {
        Some(choice) => (
            "session/set_config_option",
            json!({"configId": s(choice, "id"), "value": model}),
        ),
        None => ("session/set_model", json!({"modelId": model})),
    })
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
    /// It was said that it began.
    begun: bool,
    /// It reached a terminal status (`completed` or `failed`).
    done: bool,
    /// It was counted as a command that ran.
    ran: bool,
    /// Paths already reported via `Note::Touched` / `Note::Read` so merged locations are not duplicated.
    reported_paths: HashSet<String>,
}

impl Call {
    /// Whether it failed at a no. Antigravity's words for it: "user denied permission to run command", and Grok's:
    /// "User rejected the execution for tool `x`". Anchored to refusal prefixes on content text blocks so arbitrary
    /// command output containing "denied permission" does not false-positive.
    fn was_denied(&self) -> bool {
        let matches_refusal = |text: &str| {
            let lower = text.trim().to_ascii_lowercase();
            lower.starts_with("user denied permission")
                || lower.starts_with("permission denied by user")
                || lower.starts_with("user rejected the execution")
                || lower == "denied permission"
        };
        match &self.content {
            Value::String(text) => matches_refusal(text),
            Value::Array(parts) => parts.iter().any(|part| {
                if let Some(text) = part.as_str() {
                    return matches_refusal(text);
                }
                let inner = part.get("content").unwrap_or(&NULL);
                let nested = s(inner, "text");
                let direct = s(part, "text");
                (!nested.is_empty() && matches_refusal(nested)) || (!direct.is_empty() && matches_refusal(direct))
            }),
            Value::Object(_) => {
                let text = s(&self.content, "text");
                !text.is_empty() && matches_refusal(text)
            }
            _ => false,
        }
    }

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

impl Call {
    /// Antigravity's title for a file is `File a.rs`, whatever it does to it.
    fn named_as_agy_does(&mut self) {
        if let Some(file) = self.title.strip_prefix("File ")
            && !self.name.is_empty()
        {
            self.title = format!("{} {file}", self.name);
        }
    }

    /// The question as one about a command, an edit or a connected service, which rules can stand for: Antigravity says
    /// which it is.
    fn of_agy(&self, mut p: Permission, cwd: &str) -> Permission {
        let text = |key: &str| s(&self.input, key).to_string();
        let places: Vec<&str> = self
            .locations
            .as_array()
            .into_iter()
            .flatten()
            .map(|l| s(l, "path"))
            .filter(|path| !path.is_empty())
            .collect();
        let all_absolute = !places.is_empty() && places.iter().all(|path| Path::new(path).is_absolute());
        match (self.kind.as_str(), &places[..]) {
            ("execute", _) if !text("CommandLine").is_empty() => {
                let command = text("CommandLine");
                p.what = format!("Bash {command}");
                p.rule = format!("Bash({command})");
                p.tool = "Bash".into();
                p.input["command"] = command.into();
            }
            ("execute", _) if !text("ToolName").is_empty() => {
                p.tool = format!("mcp__{}__{}", text("ServerName"), text("ToolName"));
                p.rule = p.tool.clone();
                let given = self.input.get("Arguments").unwrap_or(&NULL);
                p.what = bounded(&format!("{} {given}", p.tool));
            }
            ("edit", [path]) if Path::new(path).is_absolute() => {
                p.tool = "Edit".into();
                p.input["file_path"] = (*path).into();
                p.files = vec![(*path).to_string()];
                let diff = self
                    .content
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|c| s(c, "type") == "diff");
                let rows = diff
                    .map(|d| edit_rows(s(d, "oldText"), s(d, "newText")))
                    .unwrap_or_default();
                p.what = format!("Edit {path}{}", preview(&rows, 40));
                p.rule = edit_rule(path, cwd);
            }
            ("edit", _) if all_absolute => {
                p.tool = "Edit".into();
                p.files = places.iter().map(|path| (*path).to_string()).collect();
                p.what = bounded(&format!("Edit {}", places.join(", ")));
                if places.iter().all(|path| edit_rule(path, cwd) == "Edit") {
                    p.rule = "Edit".into();
                }
            }
            ("delete" | "move", _) if all_absolute => {
                p.tool = "Edit".into();
                p.files = places.iter().map(|path| (*path).to_string()).collect();
                let verb = if self.kind == "delete" { "Delete" } else { "Move" };
                p.what = bounded(&format!("{verb} {}", places.join(", ")));
            }
            _ => {}
        }
        p
    }
}

impl Call {
    /// Takes off what Grok adds to a question Ringo's hook made it ask, and returns which tool of its own it names.
    fn as_grok_says(&mut self) -> String {
        if let Some(end) = self.title.rfind(" \u{2014} hook '") {
            self.title.truncate(end);
        }
        let input = self.input.as_object_mut();
        let named = input.and_then(|input| input.remove("variant"));
        named.and_then(|v| v.as_str().map(String::from)).unwrap_or_default()
    }

    /// The file an edit of Grok's is to: the one it says it will change, else the name its model gave, where that can
    /// only mean one file. Grok reads `~` and takes off quotes, so a name with those is not guessed at.
    fn grok_file(&self, cwd: &str) -> Option<String> {
        let parts = |v: &Value| v.as_array().cloned().unwrap_or_default();
        let diffs = parts(&self.content).into_iter().filter(|c| s(c, "type") == "diff");
        let mut told: Vec<String> = diffs
            .chain(parts(&self.locations))
            .map(|part| s(&part, "path").to_string())
            .filter(|path| Path::new(path).is_absolute())
            .collect();
        told.sort();
        told.dedup();
        match &told[..] {
            [one] => return Some(one.clone()),
            [] => {}
            _ => return None,
        }
        let named = s(&self.input, "file_path");
        let plain = named
            .strip_prefix(|c: char| c.is_alphanumeric() || matches!(c, '.' | '_' | '/' | '\\'))
            .is_some_and(|_| named.trim_end_matches(['"', '\'']).trim_end() == named);
        plain.then(|| Path::new(cwd).join(named).to_string_lossy().into_owned())
    }

    /// The question as one that rules and the mode can stand for, by the tool of Grok's it is about.
    fn of_grok(&self, variant: &str, mut p: Permission, cwd: &str) -> Permission {
        p.input["followUp"] = GROK_GOES_ON.into();
        let text = |key: &str| s(&self.input, key).to_string();
        let command = text("command");
        if (self.kind == "execute" || matches!(variant, "Bash" | "Monitor")) && !command.is_empty() {
            p.what = format!("Bash {command}");
            p.rule = format!("Bash({command})");
            p.tool = "Bash".into();
            p.input["command"] = command.into();
            return p;
        }
        match variant {
            "MCPTool" | "UseTool" if text("tool_name").contains("__") => {
                p.tool = format!("mcp__{}", text("tool_name"));
                p.rule = p.tool.clone();
                let given = self.input.get("tool_input").unwrap_or(&NULL);
                p.what = bounded(&format!("{} {given}", p.tool));
            }
            "WebFetch" if !text("url").is_empty() => {
                p.tool = "WebFetch".into();
                p.rule = format!("WebFetch({})", text("url"));
                p.what = bounded(&format!("WebFetch {}", text("url")));
            }
            "Task" => {
                p.tool = "Task".into();
                p.what = bounded(&format!("Task {}: {}", text("description"), text("prompt")));
            }
            // a patch may be of several files, and is asked about whole
            "SearchReplace" | "Write" | "HashlineEdit" => {
                let Some(path) = self.grok_file(cwd) else {
                    return p;
                };
                let diff = self.content.as_array().into_iter().flatten();
                let diff = diff.clone().find(|c| s(c, "type") == "diff");
                let rows = match diff {
                    Some(d) => edit_rows(s(d, "oldText"), s(d, "newText")),
                    None if variant == "Write" => edit_rows("", &text("content")),
                    None => edit_rows(&text("old_string"), &text("new_string")),
                };
                if !rows.is_empty() {
                    p.what = format!("Edit {path}{}", preview(&rows, 40));
                }
                p.rule = edit_rule(&path, cwd);
                p.tool = "Edit".into();
                p.input["file_path"] = path.into();
            }
            _ => {}
        }
        p
    }
}

/// What a yes for the session to an edit stands for: every file of the folder, and outside it this one.
fn edit_rule(path: &str, cwd: &str) -> String {
    let real = |path: &str| crate::resolved(Path::new(path));
    match real(path).starts_with(real(cwd)) {
        true => "Edit".into(),
        false => format!("Edit({path})"),
    }
}

/// What a turn of Grok's used: its input is told whole, with what came from the cache in it.
fn grok_tokens(usage: &Value) -> super::Tokens {
    let (cache_read, cache_write) = (u(usage, "cachedReadTokens"), u(usage, "cacheCreationTokens"));
    super::Tokens {
        input: u(usage, "inputTokens").saturating_sub(cache_read + cache_write),
        cache_read,
        cache_write,
        output: u(usage, "outputTokens"),
    }
}

/// What an error says: its message, and the words its `data` adds. Grok's says only "Rate limited", and why in there.
fn error_words(e: &Value) -> String {
    let message = s(e, "message").trim();
    let data = e.get("data").unwrap_or(&NULL);
    let more = data.as_str().or(data["message"].as_str()).unwrap_or("").trim();
    match (message, more) {
        (_, "") => short(message, 200),
        ("", more) => short(more, 300),
        (message, more) if message.contains(more) => short(message, 200),
        (message, more) => short(&format!("{message}: {more}"), 300),
    }
}

fn agy_tokens(usage: &Value) -> super::Tokens {
    super::Tokens {
        input: u(usage, "inputTokens"),
        cache_read: u(usage, "cachedReadTokens"),
        cache_write: u(usage, "cachedWriteTokens"),
        output: u(usage, "outputTokens"),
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

/// Whether `path` is an executable regular file (checking Unix execute bits on Unix platforms).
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
    let endings: Vec<String> = match cfg!(windows) && named.extension().is_none() {
        true => {
            let from_env: Vec<String> = std::env::var("PATHEXT")
                .unwrap_or_default()
                .split(';')
                .filter_map(|ext| {
                    let trimmed = ext.trim().trim_start_matches('.');
                    (!trimmed.is_empty()).then(|| trimmed.to_ascii_lowercase())
                })
                .collect();
            if from_env.is_empty() {
                vec!["exe".into(), "cmd".into(), "bat".into()]
            } else {
                from_env
            }
        }
        false => vec![String::new()],
    };
    let found = folders
        .iter()
        .flat_map(|folder| {
            endings.iter().map(move |ending| match ending.as_str() {
                "" => folder.join(named),
                ending => folder.join(named).with_extension(ending),
            })
        })
        .find(|file| is_executable_file(file))?;
    Some(std::path::absolute(found).ok()?.to_string_lossy().into_owned())
}

/// Whether a failed `session/resume` or `session/load` should fall back to `session/new`.
/// Avoids wasting a second RPC round-trip on rate limits, bad working directories, or MCP errors.
fn should_fallback_new_session(e: &Value, why: &str) -> bool {
    if e.get("code").and_then(Value::as_i64) == Some(-32000) {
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
    let fatal = [
        "rate limit",
        "rate_limit",
        "too many requests",
        "quota",
        "429",
        "invalid cwd",
        "working directory",
        "no such file or directory",
        "not a directory",
        "mcp",
        "unauthorized",
        "forbidden",
    ];
    !fatal.iter().any(|needle| lower.contains(needle))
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

    /// Allocates the next monotonically increasing JSON-RPC id and records the expected step.
    fn next_request(&mut self, step: Step, method: &str, params: Value) -> String {
        let id = self.next_id;
        self.next_id += 1;
        self.step = step;
        self.pending_id = id;
        request(id, method, params)
    }
}

fn request(id: u64, method: &str, params: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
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
    let mut result = json!({"outcome": outcome});
    if let Some(word) = p.input.get("followUp").filter(|_| !allow) {
        result["_meta"] = json!({"followup_message": word});
    }
    json!({"jsonrpc": "2.0", "id": id, "result": result})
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
        let mut call = if call_id.is_empty() {
            Call::default()
        } else {
            self.acp.calls.get(call_id).cloned().unwrap_or_default()
        };
        call.take(update);
        if self.acp.agy.is_some() {
            call.named_as_agy_does();
        }
        let variant = self.acp.grok.is_some().then(|| call.as_grok_says());
        if !call_id.is_empty() {
            self.acp.asked.insert(call_id.to_string());
            self.acp.pending_asks.insert(call_id.to_string(), id.to_string());
            self.acp.calls.insert(call_id.to_string(), call.clone());
        }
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
        let input = json!({"allowOnce": once, "rejectOnce": option("reject_once"), "wants": call.wants()});
        let p = Permission {
            id: id.to_string(),
            tool: "acp".into(),
            input,
            what,
            rule: String::new(),
            ..Permission::default()
        };
        match variant {
            _ if once.is_null() => p,
            Some(variant) => call.of_grok(&variant, p, &self.acp.cwd),
            None if self.acp.agy.is_some() => call.of_agy(p, &self.acp.cwd),
            None => p,
        }
    }

    fn acp_answer(&mut self, id: &Value, m: &Value) -> Vec<Note> {
        let step = self.acp.step;
        if step == Step::Over || id.as_u64() != Some(self.acp.pending_id) {
            return self.fail(format!("acp: an answer to a request not made (id {id})"));
        }
        if let Some(e) = m.get("error") {
            let why = error_words(e);
            // -32000: "authentication required"
            let must_sign_in = e.get("code").and_then(Value::as_i64) == Some(-32000);
            if self.acp.agy.is_some()
                && let Some(limit) = crate::limits::agy_limit(&why, self.clock.unix)
            {
                return self.limit_hit(limit);
            }
            if step == Step::Session {
                if must_sign_in && std::mem::take(&mut self.acp.saved_login) {
                    let req = self
                        .acp
                        .next_request(Step::Auth, "authenticate", json!({"methodId": SAVED_LOGIN}));
                    self.writes.push(req);
                    return vec![Note::Log(format!("acp: signing in with {SAVED_LOGIN}"))];
                }
                // the earlier conversation could not be had; asking for it again would fail every later turn too
                if should_fallback_new_session(e, &why)
                    && self.acp.goes_on.is_some()
                    && self.acp.resume.take().is_some()
                {
                    self.acp_open();
                    return vec![Note::Log(format!(
                        "the agent could not go on with the earlier conversation ({why}): it starts a new one, with \
                         the files and not what was said"
                    ))];
                }
            }
            if step == Step::Setup
                && let Some(effort) = self.acp.trying.take()
            {
                let lower = lower_effort(&effort);
                if let Some(lower) = lower {
                    self.acp.setup.push_front(grok_effort(lower));
                }
                self.acp_go_on();
                return vec![Note::Log(match lower {
                    Some(lower) => format!("this model does not take the effort {effort}: trying {lower}"),
                    None => format!("this model does not take the effort {effort}: it runs on its own"),
                })];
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
                if let Some(agy) = &self.acp.agy
                    && !agy.folder.join("log").is_dir()
                {
                    return self.fail(
                        "this version of Antigravity did not take Ringo's rules, so it was not given the task: run \
                         `agy update`"
                            .into(),
                    );
                }
                self.acp.session = session.clone();
                if let Some(agy) = &mut self.acp.agy {
                    self.acp.setup = std::mem::take(&mut agy.setup);
                }
                if let Some(model) = self.acp.model.take() {
                    match choose_model(result, &model) {
                        Some(ask) => self.acp.setup.push_back(ask),
                        None => return self.fail(format!("this agent does not offer the model {model}")),
                    }
                }
                if let Some(effort) = self.acp.grok.as_mut().and_then(|g| g.effort.take()) {
                    self.acp.setup.push_back(grok_effort(&effort));
                }
                self.acp_go_on();
                vec![Note::Session(session)]
            }
            Step::Setup => {
                self.acp_go_on();
                Vec::new()
            }
            Step::Prompt | Step::Over => {
                self.acp.step = Step::Over;
                self.completed = 1;
                let mut notes: Vec<Note> = self.end_thinking().into_iter().collect();
                if self.acp.agy.is_some() {
                    let usage = result.get("usage").unwrap_or(&NULL);
                    notes.push(match u(usage, "totalTokens") {
                        0 => Note::Uncounted,
                        _ => Note::Tokens(agy_tokens(usage)),
                    });
                    notes.extend(usage.get("thoughtTokens").and_then(Value::as_u64).map(|tokens| {
                        let scope = ReasoningScope::ResultTotal;
                        Note::ReasoningReported { tokens, scope }
                    }));
                }
                if self.acp.grok.is_some() {
                    let usage = result.pointer("/_meta/usage").unwrap_or(&NULL);
                    let used = grok_tokens(usage);
                    notes.push(match used.total() {
                        0 => Note::Uncounted,
                        _ => Note::Tokens(used),
                    });
                    if used.total() > 0 && usage.get("usageIsIncomplete") == Some(&true.into()) {
                        notes.push(Note::Log("Grok says it may have used more than it counted".into()));
                    }
                    notes.extend(usage.get("reasoningTokens").and_then(Value::as_u64).map(|tokens| {
                        let scope = ReasoningScope::ResultTotal;
                        Note::ReasoningReported { tokens, scope }
                    }));
                }
                let why = result.pointer("/_meta/cancellationCategory").and_then(Value::as_str);
                notes.extend(match s(result, "stopReason") {
                    // a Grok that did not take the word that goes with a no
                    "cancelled" if why.is_some_and(|why| why.starts_with("Permission")) => {
                        let refused = match self.acp.refused.as_str() {
                            "" => "what it asked for",
                            refused => refused,
                        };
                        let so_far = match self.reply.trim_end() {
                            "" => String::new(),
                            said => format!("{said}\n\n"),
                        };
                        self.reply = format!("{so_far}It stopped here, as this was not allowed: {refused}");
                        vec![Note::Reply(self.reply.clone())]
                    }
                    "" => self.fail("acp: the turn ended with no stopReason".into()),
                    // Antigravity stops at a no and says nothing, also where the owner added it as an agent of their own
                    "end_turn" if self.reply.trim().is_empty() && !self.acp.refused.is_empty() => {
                        self.reply = format!("It stopped here, as this was not allowed: {}", self.acp.refused);
                        vec![Note::Reply(self.reply.clone())]
                    }
                    "end_turn" if self.reply.trim().is_empty() => self.fail("no final reply".into()),
                    "end_turn" => vec![Note::Reply(self.reply.clone())],
                    reason => self.fail(format!("the agent stopped early ({})", short(reason, 80))),
                });
                notes
            }
        }
    }

    /// The next request of an open session: what is set up first, then the prompt.
    fn acp_go_on(&mut self) {
        let session = self.acp.session.clone();
        let next = self.acp.setup.pop_front();
        let effort = next.as_ref().filter(|(_, ask)| s(ask, "configId") == GROK_EFFORT);
        self.acp.trying = effort.map(|(_, ask)| s(ask, "value").to_string());
        let (step, method, params) = match next {
            Some((method, mut params)) => {
                params["sessionId"] = session.into();
                (Step::Setup, method, params)
            }
            None => {
                let prompt = json!([{"type": "text", "text": self.acp.prompt}]);
                let params = json!({"sessionId": session, "prompt": prompt});
                (Step::Prompt, "session/prompt", params)
            }
        };
        let req = self.acp.next_request(step, method, params);
        self.writes.push(req);
    }

    /// Asks for the turn's session: a new one, or the one it goes on with. Signing in comes only after the agent says
    /// it must.
    fn acp_open(&mut self) {
        let mut params = json!({"cwd": self.acp.cwd, "mcpServers": self.acp.mcp_servers});
        if let Some(grok) = &self.acp.grok {
            // both are said, as a session starts with what its owner saved, and goes on with what it had
            params["_meta"] = json!({"yoloMode": !grok.asks, "autoMode": false});
        }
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
                // Antigravity adds what the turn has used so far, after each call of its model
                let turn = update.pointer("/_meta/antigravity/turnUsage");
                let turn = turn.filter(|_| self.acp.agy.is_some()).map(agy_tokens);
                let live = turn.into_iter().flat_map(|t| [Note::Call, Note::Live(t)]);
                used.into_iter().chain(size).chain(live).collect()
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
        let terminal = matches!(status, "completed" | "failed");
        let first = !self.acp.calls.contains_key(&id);
        let was_asked = !id.is_empty() && self.acp.asked.contains(&id);
        // Grok first names only the tool, and says what it is for once it has read what its model wrote
        let named = self.acp.grok.is_none() || !first || status != "pending";
        let call = self.acp.calls.entry(id.clone()).or_default();
        call.take(update);
        if self.acp.agy.is_some() {
            call.named_as_agy_does();
        }
        let was_done = call.done;
        let (title, kind) = (short(&call.title, 200), call.kind.clone());
        let shown = if title.is_empty() { "a tool" } else { title.as_str() };
        if was_asked && status == "failed" && call.was_denied() {
            self.acp.refused = shown.to_string();
        }
        let step = match status {
            "completed" if !was_done => Some(shown.to_string()),
            "failed" if !was_done => Some(format!("{FAILED}{shown}")),
            "completed" | "failed" => None,
            _ => (named && !call.begun && !was_done).then(|| format!("{STARTED}{shown}")),
        };
        let ran = kind == "execute" && !call.ran;
        call.begun = call.begun || step.is_some();
        call.done = call.done || terminal;
        call.ran = call.ran || ran;
        let mut notes: Vec<Note> = ran.then_some(Note::Ran).into_iter().collect();
        if matches!(kind.as_str(), "edit" | "delete" | "move" | "read") {
            let paths: Vec<String> = call
                .locations
                .as_array()
                .into_iter()
                .flatten()
                .map(|place| s(place, "path").to_string())
                .filter(|path| !path.is_empty())
                .collect();
            for path in paths {
                if call.reported_paths.insert(path.clone()) {
                    match kind.as_str() {
                        "edit" | "delete" | "move" => notes.push(Note::Touched(path)),
                        "read" => notes.push(Note::Read(path)),
                        _ => {}
                    }
                }
            }
        }
        if terminal && let Some(perm_id) = self.acp.pending_asks.remove(&id) {
            notes.push(Note::Withdraw(perm_id));
        }
        let unasked = self.acp.tells_unasked && status == "completed" && !was_done && !was_asked;
        if unasked && matches!(kind.as_str(), "execute" | "edit" | "delete" | "move" | "fetch") {
            notes.push(Note::Log(format!(
                "it ran this without asking, as its own settings let it: {shown}. Ringo cannot hold this agent back"
            )));
        }
        notes.extend(step.map(Note::Step));
        notes
    }
}
