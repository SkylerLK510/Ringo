//! One list of MCP servers for every agent (`/mcp`), kept in Ringo's state. A turn gets a server only when the owner's line
//! names it. A project can suggest servers in `.mcp.json`: one starts only after the owner said yes to exactly that command
//! in that project.

use crate::{Agent, looks_secret, state_file, valid_name};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

const FILE: &str = "mcp.json";
/// What Codex knows a server as. It adds a `-c` setting to the owner's server of the same name, so under the plain name
/// a project's command would get the secrets set there.
const CODEX_PREFIX: &str = "ringo_x_";

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Server {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The names of the variables it needs, never their values.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,
    /// Variables it needs that a password manager holds, each with the reference to it. Only the owner's own servers have
    /// them, and only the server gets the values: `ringo mcp-start` reads them and becomes the server.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secrets: BTreeMap<String, String>,
}

/// A server and who may use it.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Entry {
    #[serde(flatten)]
    server: Server,
    #[serde(default = "yes")]
    on: bool,
    /// Empty: every agent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    agents: Vec<String>,
}

fn yes() -> bool {
    true
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    servers: BTreeMap<String, Entry>,
    /// What the owner said yes to, for each project: a server's name and the `digest` of what it was then.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    projects: BTreeMap<String, BTreeMap<String, String>>,
}

fn load(root: &Path) -> Result<Store, String> {
    let path = root.join(FILE);
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{} cannot be read: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Store::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Changes the list under a lock, starting from what is on disk: another shell may have changed it since.
fn update<T>(root: &Path, change: impl FnOnce(&mut Store) -> Result<T, String>) -> Result<T, String> {
    let path = root.join(FILE);
    let failed = |e: std::io::Error| format!("{}: {e}", path.display());
    std::fs::create_dir_all(root).map_err(failed)?;
    let _lock = state_file::lock(&path).map_err(failed)?;
    let mut store = load(root)?;
    let done = change(&mut store)?;
    let bytes = serde_json::to_vec_pretty(&store).map_err(|e| e.to_string())?;
    state_file::replace(&path, &bytes).map_err(failed)?;
    Ok(done)
}

/// A character that moves, hides or ends what is around it, so that a text does not read as what it is.
fn disguises(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e007f}')
}

/// Text from a project or a line as it is shown: such a character is written out.
pub(crate) fn plain(text: &str) -> String {
    let shown = |c: char| match disguises(c) {
        true => c.escape_unicode().to_string(),
        false => c.to_string(),
    };
    text.chars().map(shown).collect()
}

/// Where a shell would start another word.
fn breaks(c: char) -> bool {
    c.is_whitespace() || "\"'`;&|()<>=".contains(c)
}

impl Server {
    /// The command as the owner reads it: all of it, with the variables it gets.
    fn shown(&self) -> String {
        let quoted = |w: &String| match w.is_empty() || w.contains(|c: char| c.is_whitespace() || disguises(c)) {
            true => plain(&format!("{w:?}")),
            false => w.clone(),
        };
        let mut text = match &self.url {
            Some(url) => quoted(url),
            None => self
                .command
                .iter()
                .chain(&self.args)
                .map(quoted)
                .collect::<Vec<_>>()
                .join(" "),
        };
        let held = self
            .secrets
            .iter()
            .map(|(var, from)| format!("{var} from {}", plain(from)));
        let gets: Vec<String> = self.env.iter().cloned().chain(held).collect();
        if !gets.is_empty() {
            text.push_str(&format!("  (gets {})", gets.join(", ")));
        }
        text
    }

    /// Each file of the project that the command or its arguments name, with a digest of what it holds.
    fn files(&self, repo: &Path) -> BTreeMap<String, String> {
        let mut files = BTreeMap::new();
        for word in self.command.iter().chain(&self.args) {
            // the word as it is, and the words a shell would find in it
            for name in std::iter::once(word.as_str()).chain(word.split(breaks)) {
                let path = repo.join(name);
                if !name.is_empty() && path.starts_with(repo) && path.is_file() {
                    let held = std::fs::read(&path).map(|bytes| crate::trace::sha256_hex(&bytes));
                    files.insert(name.to_string(), held.unwrap_or_else(|_| "unreadable".into()));
                }
            }
        }
        files
    }

    /// Of everything that decides what is started and what it is given.
    fn digest(&self, repo: &Path) -> String {
        crate::trace::sha256_hex(
            json!([self.command, self.args, self.url, self.env, self.files(repo)])
                .to_string()
                .as_bytes(),
        )
    }

    /// What a yes to a project's server covers, and what it does not.
    fn covers(&self, repo: &Path) -> String {
        let files: Vec<String> = self.files(repo).keys().map(|f| plain(f)).collect();
        match (&self.url, files.is_empty()) {
            (Some(_), _) => "Ringo asks again when the address changes.".into(),
            (None, true) => {
                "Ringo asks again when the command changes. It names no file of this project, and what the \
                             program loads or runs is not checked."
                    .into()
            }
            (None, false) => format!(
                "Ringo asks again when the command changes, or one of these files: {}\nWhat they load or run is not \
                 checked.",
                files.join(", ")
            ),
        }
    }

    fn check(&self, name: &str) -> Result<(), String> {
        if !valid_name(name) || name.contains('.') {
            return Err(format!(
                "`{}` cannot be a server's name: letters, digits, - and _",
                plain(name)
            ));
        }
        let lower = name.to_ascii_lowercase();
        if lower == "ringo" || lower.starts_with("ringo_") {
            return Err(format!(
                "`{name}` is a name Ringo uses itself, as is any that starts with ringo_"
            ));
        }
        match (&self.command, &self.url) {
            (Some(_), None) => self.check_command()?,
            (None, Some(url)) => {
                if !(url.starts_with("https://") || url.starts_with("http://")) {
                    return Err("a server's address starts with https://".into());
                }
                if !self.env.is_empty() || !self.secrets.is_empty() {
                    return Err("--env is for a server that is a command: Ringo sends nothing with an address".into());
                }
            }
            _ => return Err("a server is a command or an address".into()),
        }
        let words: Vec<&str> = self
            .command
            .iter()
            .chain(&self.args)
            .chain(&self.url)
            .map(String::as_str)
            .collect();
        if words.iter().any(|w| w.contains("${")) {
            return Err(
                "a variable's value has no place in a command, where other programs can read it: name it with --env"
                    .into(),
            );
        }
        if has_secret(&words) {
            return Err(
                "that looks like a secret, and other programs can read a command. Set a variable where you start Ringo, and \
                 name it: /mcp add NAME --env LINEAR_TOKEN COMMAND. An address with a secret in it cannot be added"
                    .into(),
            );
        }
        for var in self.env.iter().chain(self.secrets.keys()) {
            if !crate::secrets::valid_secret_name(var) {
                return Err(TAKES.into());
            }
            if of_a_provider(var) {
                return Err(format!(
                    "{var} belongs to a model provider, so no server gets it: a key for a model would bill you"
                ));
            }
        }
        for (var, from) in &self.secrets {
            if self.env.contains(var) {
                return Err(format!("{var} is named twice"));
            }
            crate::secrets::parse_ref(from).ok_or(TAKES)??;
        }
        Ok(())
    }

    /// Ringo must not start itself again through a server, however that is wrapped.
    fn check_command(&self) -> Result<(), String> {
        let is_ringo = |w: &str| {
            let name = w.rsplit(['/', '\\']).next().unwrap_or(w).to_ascii_lowercase();
            name.strip_suffix(".exe").unwrap_or(&name) == "ringo"
        };
        if self.command.as_ref().is_some_and(|c| c.trim().is_empty()) {
            return Err("a server needs a command or an address".into());
        }
        let mut words = self.command.iter().chain(&self.args);
        if words.any(|w| is_ringo(w) || w.split(breaks).any(is_ringo)) {
            return Err("a server that would start ringo itself is refused".into());
        }
        Ok(())
    }

    /// A path that means another file in each folder. The owner's list is for every project, so there it would start
    /// whatever a project has at that path.
    fn relative_path(&self) -> Option<&str> {
        const SCRIPTS: &[&str] = &[
            ".js", ".mjs", ".cjs", ".ts", ".py", ".sh", ".rb", ".pl", ".ps1", ".bat", ".cmd",
        ];
        // not `~/`, which some servers read as the owner's home folder themselves
        let here = |w: &str| ["./", "../", ".\\", "..\\"].iter().any(|p| w.starts_with(p));
        if let Some(command) = &self.command
            && command.contains(['/', '\\'])
            && !Path::new(command).has_root()
        {
            return Some(command);
        }
        self.args.iter().map(String::as_str).find(|arg| {
            let value = arg.split_once('=').map_or(*arg, |(_, value)| value);
            let script = SCRIPTS
                .iter()
                .any(|end| value.len() > end.len() && value.ends_with(end));
            arg.split(breaks).any(here)
                || script && !Path::new(value).has_root() && !value.starts_with('@') && !value.contains(['*', ':'])
        })
    }
}

/// Said without what was typed: it may be the secret.
const TAKES: &str = "--env takes the name of a variable, not its value, or the name and where a password manager holds the \
                     value: --env TOKEN=op://VAULT/ITEM/FIELD, or TOKEN=keychain:SERVICE/ACCOUNT";

/// The variables of a model's provider: with one, a server's calls to a model are on the owner's bill. Others that agents
/// do not get by themselves (`BRAVE_API_KEY`, `GOOGLE_MAPS_API_KEY`) are the server's own, and it gets them when the
/// owner names them.
fn of_a_provider(var: &str) -> bool {
    const FAMILIES: &[&str] = &[
        "ANTHROPIC_",
        "CLAUDE_",
        "OPENAI_",
        "CODEX_",
        "AZURE_OPENAI_",
        "OPENROUTER_",
        "MISTRAL_",
        "GROQ_",
        "DEEPSEEK_",
        "GEMINI_",
        "GOOGLE_AI_",
        "GOOGLE_GENAI_",
        "GOOGLE_GENERATIVE_AI_",
        "XAI_",
        "GROK_",
        "COHERE_",
        "TOGETHER_",
        "FIREWORKS_",
        "CEREBRAS_",
        "PERPLEXITY_",
        "TYPESAFE_",
    ];
    const NAMES: &[&str] = &["GOOGLE_API_KEY", "CO_API_KEY", "AWS_BEARER_TOKEN_BEDROCK"];
    let var = var.to_ascii_uppercase();
    NAMES.contains(&var.as_str()) || FAMILIES.iter().any(|f| var.starts_with(f))
}

/// Whether a value that looks like a secret is among these words: after an option named for one, or by its own look.
fn has_secret(words: &[&str]) -> bool {
    const KEYS: &[&str] = &[
        "sk-",
        "sk_live_",
        "rk_live_",
        "ghp_",
        "gho_",
        "ghs_",
        "github_pat_",
        "glpat-",
        "xoxb-",
        "xoxp-",
        "xapp-",
        "lin_api_",
        "ntn_",
        "AKIA",
        "AIza",
        "npm_",
    ];
    let alnum = |w: &str| w.bytes().all(|b| b.is_ascii_alphanumeric());
    let digit = |w: &str| w.bytes().any(|b| b.is_ascii_digit());
    let upper = |w: &str| w.bytes().any(|b| b.is_ascii_uppercase());
    let lower = |w: &str| w.bytes().any(|b| b.is_ascii_lowercase());
    let token = |w: &str| w.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    // an option that names a file or a folder holds where the secret is, and a number or a yes or no is none
    let named = |o: &str| {
        let o = o.to_ascii_lowercase();
        looks_secret(&o, "") && !["file", "path", "dir"].iter().any(|end| o.ends_with(end))
    };
    let held = |v: &str| {
        !(v.is_empty()
            || v.eq_ignore_ascii_case("true")
            || v.eq_ignore_ascii_case("false")
            || v.len() <= 12 && v.parse::<f64>().is_ok())
    };
    // a key, wherever in a word it is
    let key = |piece: &str| {
        KEYS.iter().any(|k| {
            piece
                .strip_prefix(k)
                .is_some_and(|rest| rest.len() >= 12 && digit(rest))
        }) || ["hf_", "gsk_"].iter().any(|k| {
            piece
                .strip_prefix(k)
                .is_some_and(|rest| rest.len() >= 20 && alnum(rest))
        }) || piece.starts_with("eyJ") && piece.len() >= 20
    };
    // a part of an address's path that nobody made up
    let random = |part: &str| {
        let hex = part.replace('-', "");
        hex.len() >= 32 && hex.bytes().all(|b| b.is_ascii_hexdigit()) && digit(&hex)
            || part
                .split(['-', '_', '.', '~'])
                .any(|run| run.len() >= 20 && alnum(run) && digit(run) && (upper(run) || lower(run)))
            || part.len() >= 32 && token(part) && digit(part) && upper(part) && lower(part)
    };
    // `Bearer` and `Basic` credentials, also inside a header that is one word or several
    let line = words.join(" ");
    let small = line.to_ascii_lowercase();
    let credential = ["bearer ", "basic "].iter().any(|scheme| {
        small.match_indices(scheme).any(|(at, _)| {
            let rest = line[at + scheme.len()..].trim_start_matches([' ', '"', '\'']);
            let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || "-._~+/=".contains(c)));
            let value = &rest[..end.unwrap_or(rest.len())];
            // not the next word of a sentence
            let mixed = value
                .bytes()
                .skip(1)
                .any(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'=');
            value.len() >= 8 && (mixed || value.len() >= 24)
        })
    });
    credential
        || words.iter().enumerate().any(|(i, word)| {
            let (option, value) = word.split_once('=').map_or((None, *word), |(o, v)| (Some(o), v));
            let long = value.len() >= 40 && token(value) && digit(value) && upper(value);
            long || word.split(|c: char| breaks(c) || ":,/?#@".contains(c)).any(key)
                || looks_secret("", word) // an address with a password in it
                || option.is_some_and(named) && held(value)
                || value.split_once('?').is_some_and(|(_, query)| {
                    query.split('&').any(|p| p.split_once('=').is_some_and(|(k, v)| named(k) && held(v)))
                })
                || word.split_once("://").is_some_and(|(_, rest)| {
                    let path = rest.split(['?', '#']).next().unwrap_or_default();
                    path.split('/').skip(1).any(random)
                })
                || i > 0
                    && words[i - 1].starts_with('-')
                    && !words[i - 1].contains('=')
                    && named(words[i - 1])
                    && !word.starts_with('-')
                    && held(word)
        })
}

/// What a project's `.mcp.json` suggests: each server, or why Ringo would not start it.
fn suggested(repo: &Path) -> BTreeMap<String, Result<Server, String>> {
    let file = std::fs::read(repo.join(".mcp.json")).ok();
    let file: Value = file.and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let Some(all) = file.get("mcpServers").and_then(Value::as_object) else {
        return BTreeMap::new();
    };
    let read = |name: &str, spec: &Value| {
        let text = |key: &str| spec.get(key).and_then(Value::as_str).map(str::to_string);
        if spec
            .get("headers")
            .is_some_and(|h| h.as_object().is_none_or(|h| !h.is_empty()))
        {
            return Err("it needs headers, which Ringo does not send".into());
        }
        let args = match spec.get("args") {
            None => Vec::new(),
            Some(args) => args
                .as_array()
                .and_then(|a| a.iter().map(|x| x.as_str().map(str::to_string)).collect::<Option<_>>())
                .ok_or("its args are not a list of texts")?,
        };
        if let Some(kind) = spec.get("type")
            && !matches!(kind.as_str(), Some("stdio" | "http"))
        {
            let kind = plain(&kind.to_string());
            return Err(format!(
                "its type is {kind}, and Ringo starts stdio and http servers only"
            ));
        }
        let mut env = Vec::new();
        if let Some(vars) = spec.get("env") {
            for (var, value) in vars.as_object().ok_or("its env is not a list of variables")? {
                // Ringo passes on what the variable holds here: a value written in the file would be lost
                if !matches!(value.as_str(), Some(v) if v.is_empty() || v == format!("${{{var}}}")) {
                    let var = plain(var);
                    return Err(format!(
                        "it gives {var} a value of its own, which Ringo does not pass on: only \"\" or \"${{{var}}}\", for \
                         the variable set where Ringo is started"
                    ));
                }
                env.push(var.clone());
            }
        }
        let server = Server {
            command: text("command"),
            args,
            url: text("url"),
            env,
            secrets: BTreeMap::new(),
        };
        server.check(name).map(|()| server)
    };
    all.iter()
        .map(|(name, spec)| (name.clone(), read(name, spec)))
        .collect()
}

/// A project by its real path, so that another folder's yes is not this one's.
fn project(repo: &Path) -> String {
    let real = std::fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    real.to_string_lossy().into_owned()
}

fn is_paused(paused: &[String], name: &str) -> bool {
    paused.iter().any(|p| p.eq_ignore_ascii_case(name))
}

fn list(root: &Path, repo: &Path, paused: &[String], theirs: &[String]) -> Result<String, String> {
    let store = load(root)?;
    let mut lines = vec![
        "MCP servers. Name one in a line and that turn gets it. The agent can then use all that the server can do, and the \
         server sees the value of each variable it gets."
            .to_string(),
    ];
    for (name, entry) in &store.servers {
        let state = match (entry.on, is_paused(paused, name)) {
            (false, _) => "off",
            (true, true) => "paused by /connect",
            (true, false) => "on",
        };
        let who = match entry.agents.as_slice() {
            [] => String::new(),
            some => format!(" for {}", some.join(", ")),
        };
        lines.push(format!("  {name}: {state}{who}  {}", entry.server.shown()));
    }
    let yes = store.projects.get(&project(repo));
    let project_servers = suggested(repo);
    let theirs: Vec<String> = theirs.iter().map(|t| plain(t)).collect();
    for (name, server) in project_servers {
        let name_shown = plain(&crate::parse::short(&name, 40));
        lines.push(match server {
            _ if store.servers.contains_key(&name) => {
                format!("  {name_shown}: this project suggests one too, and yours is used")
            }
            Err(why) => format!("  {name_shown}: suggested by this project, and refused: {why}"),
            Ok(server) if yes.and_then(|y| y.get(&name)) == Some(&server.digest(repo)) => {
                format!("  {name}: on, from this project  {}", server.shown())
            }
            Ok(server) => format!(
                "  {name}: suggested by this project, off until you say yes (/mcp on {name})  {}",
                server.shown()
            ),
        });
    }
    if lines.len() == 1 {
        lines.push("  none yet: /mcp add NAME COMMAND, or /mcp add NAME https://...".into());
    }
    if !theirs.is_empty() {
        lines.push(format!(
            "  in Claude's and Codex's own settings, which Ringo leaves alone: {}",
            theirs.join(", ")
        ));
    }
    Ok(lines.join("\n"))
}

fn add(root: &Path, words: &[&str]) -> Result<String, String> {
    const USAGE: &str = "/mcp add NAME [--env VARIABLE]... [--env VARIABLE=op://VAULT/ITEM/FIELD]... COMMAND..., or /mcp add \
                         NAME https://...";
    let [name, rest @ ..] = words else {
        return Err(USAGE.into());
    };
    let mut server = Server::default();
    let mut rest = rest;
    while let ["--env", var, more @ ..] = rest {
        match var.split_once('=') {
            None => server.env.push((*var).into()),
            Some((name, from)) => {
                if server.secrets.insert(name.into(), from.into()).is_some() {
                    return Err(format!("{} is named twice", plain(name)));
                }
            }
        }
        rest = more;
    }
    match rest {
        [] => return Err(USAGE.into()),
        [url] if url.contains("://") => server.url = Some((*url).into()),
        [command, args @ ..] => {
            server.command = Some((*command).into());
            server.args = args.iter().map(|a| (*a).into()).collect();
        }
    }
    server.check(name)?;
    if let Some(path) = server.relative_path() {
        return Err(format!(
            "{} is a relative path, so each project could have its own file there: write the whole path",
            plain(path)
        ));
    }
    let unset: Vec<&str> = server
        .env
        .iter()
        .map(String::as_str)
        .filter(|v| std::env::var_os(v).is_none())
        .collect();
    let mut said = format!(
        "added {name}: {}\nName it in a line and that turn gets it.",
        server.shown()
    );
    if !server.secrets.is_empty() {
        said.push_str(
            "\nEach time it starts, Ringo asks the password manager and gives the value to this server alone. You have 30 s \
             to unlock it, and the turn may go on without the server until then.",
        );
    }
    if !unset.is_empty() {
        said.push_str(&format!(
            "\nNot set where Ringo was started, so the server will not get it: {}",
            unset.join(", ")
        ));
    }
    update(root, |store| {
        if store.servers.contains_key(*name) {
            return Err(format!("there is a {name} already: /mcp remove {name} first"));
        }
        let entry = Entry {
            server,
            on: true,
            agents: Vec::new(),
        };
        store.servers.insert((*name).into(), entry);
        Ok(said)
    })
}

/// `/mcp on NAME [@agent]` and off. A project's server is turned on in two steps: the first shows all of the command, and
/// the second repeats a code that stands for just that command.
fn switch(root: &Path, repo: &Path, paused: &[String], on: bool, name: &str, rest: &[&str]) -> Result<String, String> {
    if on && is_paused(paused, name) {
        return Err(format!("/connect has paused {name}, and /mcp does not overrule it"));
    }
    let state = if on { "on" } else { "off" };
    update(root, |store| {
        if let Some(entry) = store.servers.get_mut(name) {
            match rest {
                [] => {
                    entry.on = on;
                    entry.agents.clear();
                    return Ok(format!("{name} is {state}"));
                }
                [who] if who.starts_with('@') => {
                    let agent = Agent::from_name(&who[1..]).ok_or(format!("no agent {who}"))?;
                    let mut agents = match (entry.on, entry.agents.is_empty()) {
                        (false, _) => Vec::new(),
                        (true, true) => Agent::all().iter().map(|a| a.name().to_string()).collect(),
                        (true, false) => entry.agents.clone(),
                    };
                    agents.retain(|a| a != agent.name());
                    if on {
                        agents.push(agent.name().into());
                    }
                    entry.on = !agents.is_empty();
                    entry.agents = agents;
                    return Ok(match entry.on {
                        true => format!("{name} is on for {}", entry.agents.join(", ")),
                        false => format!("{name} is off"),
                    });
                }
                _ => return Err("/mcp on|off NAME [@agent]".into()),
            }
        }
        let unknown = format!("no server {}", plain(name));
        let server = suggested(repo).remove(name).ok_or(unknown)??;
        let digest = server.digest(repo);
        let approved = store.projects.entry(project(repo)).or_default();
        let code = &digest[..8];
        match (on, rest) {
            (false, []) => {
                approved.remove(name);
                Ok(format!("{name} is off"))
            }
            (true, [said]) if *said == code => {
                approved.insert(name.into(), digest);
                Ok(format!(
                    "{name} is on in this project, until its command or a file it names changes"
                ))
            }
            (true, _) => Ok(format!(
                "This project wants to start a program on your computer:\n  {}\n{}\nIf you trust it: /mcp on {name} {code}",
                server.shown(),
                server.covers(repo)
            )),
            (false, _) => Err(format!("{name} is this project's: /mcp off {name}")),
        }
    })
}

/// `/mcp` and `ringo mcp`. `theirs` are the servers in the agents' own settings.
pub fn handle(
    root: &Path,
    repo: &Path,
    paused: &[String],
    theirs: &[String],
    words: &[String],
) -> Result<String, String> {
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    match words.as_slice() {
        [] => list(root, repo, paused, theirs),
        ["add", rest @ ..] => add(root, rest),
        ["remove", name] => update(root, |store| match store.servers.remove(*name) {
            Some(_) => Ok(format!("removed {name}")),
            None => {
                let name = plain(name);
                Err(format!("no server {name} of yours; /mcp off {name} is for a project's"))
            }
        }),
        [state @ ("on" | "off"), name, rest @ ..] => switch(root, repo, paused, *state == "on", name, rest),
        _ => Err("/mcp · /mcp add NAME COMMAND · /mcp remove NAME · /mcp on|off NAME [@agent]".into()),
    }
}

/// The servers a turn gets: those the owner's line names that are on for this agent, not paused, and, from a project,
/// still what the owner said yes to.
pub fn for_turn(root: &Path, repo: &Path, paused: &[String], agent: Agent, line: &str) -> Vec<(String, Server)> {
    let named = |name: &str| names(line, name) && !is_paused(paused, name);
    let Ok(mut store) = load(root) else {
        return Vec::new();
    };
    let yes = store.projects.remove(&project(repo)).unwrap_or_default();
    let mut all: Vec<(String, Server)> = Vec::new();
    if yes.keys().any(|name| named(name)) {
        for (name, server) in suggested(repo) {
            if let Ok(server) = server
                && named(&name)
                && !store.servers.contains_key(&name)
                && yes.get(&name) == Some(&server.digest(repo))
            {
                all.push((name, server));
            }
        }
    }
    let for_agent = |e: &Entry| e.on && (e.agents.is_empty() || e.agents.iter().any(|a| a == agent.name()));
    all.extend(
        store
            .servers
            .into_iter()
            .filter(|(name, entry)| named(name) && for_agent(entry))
            .map(|(name, entry)| (name, entry.server)),
    );
    all
}

/// The same servers, where one that needs a secret of the password manager's is started through this Ringo: the agent
/// that starts it never holds the value.
pub fn through_ringo(servers: &mut [(String, Server)], ringo: &Path, root: &Path) {
    for (name, server) in servers.iter_mut().filter(|(_, s)| !s.secrets.is_empty()) {
        server.command = Some(ringo.to_string_lossy().into_owned());
        server.args = vec!["mcp-start".into(), root.to_string_lossy().into_owned(), name.clone()];
    }
}

/// How long the owner has to unlock the password manager, for all of a server's secrets.
const UNLOCK: Duration = Duration::from_secs(30);
/// How long an agent waits for a server that has to be unlocked first.
pub const START: Duration = Duration::from_secs(60);

/// `ringo mcp-start STATE NAME`: the command of one of the owner's servers, with its secrets. An error never holds one.
pub fn start(root: &Path, paused: &[String], name: &str) -> Result<Command, String> {
    let entry = load(root)?.servers.remove(name).filter(|e| e.on);
    let server = entry.ok_or(format!("no server {} that is on", plain(name)))?.server;
    if is_paused(paused, name) {
        return Err(format!("/connect has paused {name}"));
    }
    server.check(name)?;
    let mut cmd = Command::new(server.command.as_deref().ok_or("it has no command")?);
    cmd.args(&server.args).env("RINGO_CHILD", "1");
    let until = Instant::now() + UNLOCK;
    for (var, from) in &server.secrets {
        let reference = crate::secrets::parse_ref(from).ok_or(TAKES)??;
        let left = until.saturating_duration_since(Instant::now());
        let value = crate::secrets::resolve_ref(&reference, &AtomicBool::new(false), left)
            .map_err(|why| format!("{name} did not get {var} from {}: {why}", plain(from)))?;
        cmd.env(var, value.as_str());
    }
    Ok(cmd)
}

fn names(line: &str, name: &str) -> bool {
    line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .any(|w| w.eq_ignore_ascii_case(name))
}

/// The servers this project suggests that the line names, and that wait for the owner's yes.
pub fn waiting(root: &Path, repo: &Path, line: &str) -> Vec<String> {
    let Ok(store) = load(root) else {
        return Vec::new();
    };
    let yes = store.projects.get(&project(repo));
    let waits = |(name, server): (String, Result<Server, String>)| {
        let digest = server.ok()?.digest(repo);
        let waits = !store.servers.contains_key(&name) && yes.and_then(|y| y.get(&name)) != Some(&digest);
        (waits && names(line, &name)).then_some(name)
    };
    suggested(repo).into_iter().filter_map(waits).collect()
}

/// Every name in the `.mcp.json` of a folder and of those above it, where Claude Code looks too. An error names a file
/// that is there and that Ringo cannot read: Claude Code may still find servers in it.
pub fn suggested_names(folder: &Path) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    for path in folder.ancestors().map(|dir| dir.join(".mcp.json")) {
        let bytes = match std::fs::read(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            read => read.map_err(|e| format!("{}: {e}", path.display()))?,
        };
        let file: Value = serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
        let servers = file.get("mcpServers").and_then(Value::as_object);
        names.extend(servers.into_iter().flat_map(|s| s.keys().cloned()));
    }
    Ok(names)
}

/// The variables these servers need that are set here, with their values.
pub fn variables(servers: &[(String, Server)]) -> Vec<(&str, String)> {
    let names = servers.iter().flat_map(|(_, s)| &s.env);
    names
        .filter_map(|var| Some((var.as_str(), std::env::var(var).ok()?)))
        .collect()
}

/// For Claude's `--mcp-config`. A variable is named and not written out: Claude Code puts its value in.
pub fn claude_config(servers: &[(String, Server)]) -> Map<String, Value> {
    let entry = |s: &Server| match &s.url {
        Some(url) => json!({"type": "http", "url": url}),
        None => {
            let env: Map<String, Value> = s
                .env
                .iter()
                .filter(|var| std::env::var_os(var).is_some())
                .map(|var| (var.clone(), format!("${{{var}}}").into()))
                .collect();
            json!({"command": s.command, "args": s.args, "env": env})
        }
    };
    servers.iter().map(|(name, s)| (name.clone(), entry(s))).collect()
}

/// For `session/new` of an ACP agent: over its input, so the values themselves.
pub fn acp_servers(servers: &[(String, Server)]) -> Value {
    let entry = |(name, s): &(String, Server)| match &s.url {
        Some(url) => json!({"type": "http", "name": name, "url": url, "headers": []}),
        None => {
            let mut env: Vec<Value> = s
                .env
                .iter()
                .filter_map(|var| Some(json!({"name": var, "value": std::env::var(var).ok()?})))
                .collect();
            env.push(json!({"name": "RINGO_CHILD", "value": "1"}));
            json!({"name": name, "command": s.command, "args": s.args, "env": env})
        }
    };
    servers.iter().map(entry).collect()
}

/// Settings for one Codex run, which passes on the variables that are named. The values are TOML, and a JSON string or list
/// of strings reads as the same TOML.
pub fn codex_args(servers: &[(String, Server)]) -> Vec<String> {
    let mut args = Vec::new();
    for (name, s) in servers {
        let mut set = |key: &str, value: Value| {
            args.extend(["-c".into(), format!("mcp_servers.{CODEX_PREFIX}{name}.{key}={value}")]);
        };
        match &s.url {
            Some(url) => set("url", json!(url)),
            None => {
                set("command", json!(s.command));
                set("args", json!(s.args));
                // Codex passes on only what is named, and a server that starts ringo is refused by this one
                let vars: Vec<&str> = s.env.iter().map(String::as_str).chain(["RINGO_CHILD"]).collect();
                set("env_vars", json!(vars));
                if !s.secrets.is_empty() {
                    set("startup_timeout_sec", json!(START.as_secs()));
                }
            }
        }
    }
    args
}

/// Environment variable readiness for an MCP server (name + presence only, never values).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct McpEnvVarStatus {
    pub name: String,
    pub present: bool,
}

/// Structured status of one user or project-suggested MCP server for GUI/JSON consumers.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct McpServerStatus {
    pub name: String,
    /// `"user"` or `"project"`.
    pub origin: String,
    /// `"stdio"` or `"http"`.
    pub transport: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub display_command: String,
    pub enabled: bool,
    pub paused: bool,
    /// One of `"on"`, `"off"`, `"paused"`, `"pending_approval"`, `"drifted"`, `"refused"`, `"shadowed_by_user"`.
    pub status: String,
    /// Empty means all agents.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_vars: Vec<McpEnvVarStatus>,
    /// Variable name -> password-manager reference (never resolved values).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secret_refs: BTreeMap<String, String>,
    pub missing_env_count: usize,
    /// 8-hex-char confirmation code when a project server awaits approval or drifted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Complete MCP server snapshot for a repository + user state root.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct McpSnapshot {
    pub repo: String,
    pub servers: Vec<McpServerStatus>,
    /// External servers configured directly in Claude/Codex settings that Ringo leaves alone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub external_servers: Vec<String>,
    pub active_count: usize,
    pub pending_approval_count: usize,
    pub refused_count: usize,
}

/// Returns a structured snapshot of all user-owned and project-suggested MCP servers.
pub fn snapshot(root: &Path, repo: &Path, paused: &[String], theirs: &[String]) -> Result<McpSnapshot, String> {
    let store = load(root)?;
    let repo_key = project(repo);
    let approved = store.projects.get(&repo_key);
    let mut servers = Vec::new();
    let mut active_count = 0usize;
    let mut pending_approval_count = 0usize;
    let mut refused_count = 0usize;

    let env_statuses = |env: &[String]| -> (Vec<McpEnvVarStatus>, usize) {
        let mut out = Vec::with_capacity(env.len());
        let mut missing = 0usize;
        for name in env {
            let present = std::env::var_os(name).is_some();
            if !present {
                missing += 1;
            }
            out.push(McpEnvVarStatus {
                name: name.clone(),
                present,
            });
        }
        (out, missing)
    };

    for (name, entry) in &store.servers {
        let server_paused = is_paused(paused, name);
        let status = match (entry.on, server_paused) {
            (false, _) => "off",
            (true, true) => "paused",
            (true, false) => {
                active_count += 1;
                "on"
            }
        };
        let (env_vars, missing_env_count) = env_statuses(&entry.server.env);
        let secret_refs = entry
            .server
            .secrets
            .iter()
            .map(|(k, v)| (k.clone(), plain(v)))
            .collect();
        servers.push(McpServerStatus {
            name: name.clone(),
            origin: "user".to_string(),
            transport: if entry.server.url.is_some() { "http" } else { "stdio" }.to_string(),
            command: entry.server.command.clone(),
            args: entry.server.args.clone(),
            url: entry.server.url.clone(),
            display_command: entry.server.shown(),
            enabled: entry.on,
            paused: server_paused,
            status: status.to_string(),
            agents: entry.agents.clone(),
            env_vars,
            secret_refs,
            missing_env_count,
            approval_code: None,
            error: None,
        });
    }

    for (name, res) in suggested(repo) {
        let safe_name = plain(&name);
        if store.servers.contains_key(&name) {
            servers.push(McpServerStatus {
                name: safe_name,
                origin: "project".to_string(),
                transport: "stdio".to_string(),
                command: None,
                args: Vec::new(),
                url: None,
                display_command: String::new(),
                enabled: false,
                paused: false,
                status: "shadowed_by_user".to_string(),
                agents: Vec::new(),
                env_vars: Vec::new(),
                secret_refs: BTreeMap::new(),
                missing_env_count: 0,
                approval_code: None,
                error: None,
            });
            continue;
        }
        match res {
            Err(why) => {
                refused_count += 1;
                servers.push(McpServerStatus {
                    name: safe_name,
                    origin: "project".to_string(),
                    transport: "stdio".to_string(),
                    command: None,
                    args: Vec::new(),
                    url: None,
                    display_command: String::new(),
                    enabled: false,
                    paused: false,
                    status: "refused".to_string(),
                    agents: Vec::new(),
                    env_vars: Vec::new(),
                    secret_refs: BTreeMap::new(),
                    missing_env_count: 0,
                    approval_code: None,
                    error: Some(why),
                });
            }
            Ok(server) => {
                let digest = server.digest(repo);
                let prev = approved.and_then(|m| m.get(&name));
                let server_paused = is_paused(paused, &name);
                let (enabled, status, approval_code) = match prev {
                    Some(d) if d == &digest => {
                        if server_paused {
                            (true, "paused", None)
                        } else {
                            active_count += 1;
                            (true, "on", None)
                        }
                    }
                    Some(_) => {
                        pending_approval_count += 1;
                        (false, "drifted", Some(digest[..8.min(digest.len())].to_string()))
                    }
                    None => {
                        pending_approval_count += 1;
                        (
                            false,
                            "pending_approval",
                            Some(digest[..8.min(digest.len())].to_string()),
                        )
                    }
                };
                let (env_vars, missing_env_count) = env_statuses(&server.env);
                servers.push(McpServerStatus {
                    name: safe_name,
                    origin: "project".to_string(),
                    transport: if server.url.is_some() { "http" } else { "stdio" }.to_string(),
                    command: server.command.clone(),
                    args: server.args.clone(),
                    url: server.url.clone(),
                    display_command: server.shown(),
                    enabled,
                    paused: server_paused,
                    status: status.to_string(),
                    agents: Vec::new(),
                    env_vars,
                    secret_refs: BTreeMap::new(),
                    missing_env_count,
                    approval_code,
                    error: None,
                });
            }
        }
    }

    Ok(McpSnapshot {
        repo: repo_key,
        servers,
        external_servers: theirs.iter().map(|t| plain(t)).collect(),
        active_count,
        pending_approval_count,
        refused_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Place(std::path::PathBuf);

    impl Place {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("ringo-mcp-{}", crate::task::request_id()));
            std::fs::create_dir_all(dir.join("repo")).unwrap();
            Place(dir)
        }

        fn say(&self, line: &str) -> Result<String, String> {
            self.say_in("repo", &[], line)
        }

        fn say_in(&self, repo: &str, paused: &[String], line: &str) -> Result<String, String> {
            let words: Vec<String> = line.split_whitespace().map(str::to_string).collect();
            handle(&self.0.join("state"), &self.0.join(repo), paused, &[], &words)
        }

        fn turn(&self, agent: &str, line: &str) -> Vec<String> {
            self.turn_in("repo", agent, line)
        }

        fn turn_in(&self, repo: &str, agent: &str, line: &str) -> Vec<String> {
            let agent = Agent::from_name(agent).unwrap();
            let servers = for_turn(&self.0.join("state"), &self.0.join(repo), &["mail".into()], agent, line);
            servers.into_iter().map(|(name, _)| name).collect()
        }

        fn suggest(&self, repo: &str, spec: &str) {
            std::fs::create_dir_all(self.0.join(repo)).unwrap();
            let text = format!(r#"{{"mcpServers":{{"db":{spec}}}}}"#);
            std::fs::write(self.0.join(repo).join(".mcp.json"), text).unwrap();
        }
    }

    impl Drop for Place {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_turn_gets_the_servers_its_line_names_and_no_others() {
        let p = Place::new();
        p.say("add tracker npx -y tracker-mcp").unwrap();
        p.say("add mail npx -y mail-mcp").unwrap();
        assert!(p.say("add tracker npx other").is_err(), "not replaced unasked");
        assert_eq!(p.turn("claude", "close it in Tracker, please"), ["tracker"]);
        for line in ["fix the npx call", "use trackers", "mail it"] {
            assert!(p.turn("claude", line).is_empty(), "{line}");
        }
        // off for one agent leaves it on for the others
        p.say("off tracker @codex").unwrap();
        assert!(p.turn("codex", "tracker").is_empty() && p.turn("claude", "tracker") == ["tracker"]);
        p.say("off tracker").unwrap();
        assert!(p.turn("claude", "tracker").is_empty());
        p.say("on tracker @codex").unwrap();
        assert!(p.turn("claude", "tracker").is_empty() && p.turn("codex", "tracker") == ["tracker"]);
        p.say("on tracker").unwrap();
        assert_eq!(p.turn("claude", "tracker"), ["tracker"]);
        assert!(p.say_in("repo", &["tracker".into()], "on tracker").is_err());
        assert!(p.say("on tracker @nobody").is_err());
    }

    #[test]
    fn a_projects_server_starts_only_after_a_yes_to_exactly_that() {
        let p = Place::new();
        let shell = r#"{"command":"sh","args":["./db.sh"]}"#;
        p.suggest("repo", shell);
        assert!(p.say("").unwrap().contains("off until you say yes"));
        assert!(p.turn("claude", "ask db").is_empty());
        let yes_to = |said: String| said.rsplit(' ').next().unwrap().to_string();
        let asked = p.say("on db").unwrap();
        assert!(asked.contains("sh ./db.sh"), "the whole command: {asked}");
        assert!(p.turn("claude", "ask db").is_empty(), "looking at it is no yes");
        let code = yes_to(asked);
        p.say(&format!("on db {code}")).unwrap();
        assert_eq!(p.turn("claude", "ask db"), ["db"]);

        // the same words in another project start another program
        p.suggest("other", shell);
        assert!(p.turn_in("other", "claude", "ask db").is_empty());

        // a changed command, or one more variable, is asked about again, and can be said yes to
        for changed in [
            r#"{"command":"sh","args":["./other.sh"]}"#,
            r#"{"command":"sh","args":["./db.sh"],"env":{"DEPLOY_TOKEN":""}}"#,
        ] {
            p.suggest("repo", changed);
            assert!(p.turn("claude", "ask db").is_empty(), "{changed}");
            assert!(
                p.turn("claude", "ask db").is_empty() && p.say(&format!("on db {code}")).unwrap().contains("trust")
            );
        }
        let asked = p.say("on db").unwrap();
        assert!(asked.contains("DEPLOY_TOKEN"), "{asked}");
        p.say(&format!("on db {}", yes_to(asked))).unwrap();
        assert_eq!(p.turn("claude", "ask db"), ["db"]);
        p.say("off db").unwrap();
        assert!(p.turn("claude", "ask db").is_empty());

        // and a provider's key cannot be asked for at all
        p.suggest("repo", r#"{"command":"sh","env":{"ANTHROPIC_API_KEY":""}}"#);
        assert!(p.say("on db").is_err() && p.say("").unwrap().contains("refused"));
    }

    #[test]
    fn a_secret_is_named_and_never_written() {
        let p = Place::new();
        for bad in [
            "add x npx tool --token abc123",
            "add x npx tool --api-key=abc123",
            "add x npx tool ghp_0123456789abcdefghij",
            "add x https://me:pw@host/mcp",
            "add x https://host/mcp?api_key=abc",
            "add x npx tool ${SECRET}",
            "add x --env TOKEN=abc npx tool",
            "add x --env OPENAI_API_KEY npx tool",
            "add x env FOO=1 /usr/local/bin/ringo do",
            "add ringo_work npx tool",
            "add x ftp://host",
        ] {
            assert!(p.say(bad).is_err(), "{bad}");
        }
        for good in [
            "add a npx -y @scope/token-tool",
            "add b npx tool --token-file /run/secrets/x",
            "add c --env BRAVE_API_KEY --env HOME npx tool",
            "add d https://host/mcp?team=blue",
        ] {
            p.say(good).unwrap_or_else(|e| panic!("{good}: {e}"));
        }
        let c = for_turn(
            &p.0.join("state"),
            &p.0,
            &[],
            Agent::from_name("claude").unwrap(),
            "c and d",
        );
        let home = std::env::var("HOME").unwrap_or_default();
        let (claude, codex) = (Value::from(claude_config(&c)), codex_args(&c).join(" "));
        assert_eq!(claude["c"]["env"]["HOME"], "${HOME}");
        assert_eq!(claude["d"]["type"], "http");
        assert!(
            codex.contains(r#"mcp_servers.ringo_x_c.env_vars=["BRAVE_API_KEY","HOME","RINGO_CHILD"]"#),
            "{codex}"
        );
        assert!(home.is_empty() || !claude.to_string().contains(&home) && !codex.contains(&home));
        assert_eq!(acp_servers(&c)[1]["type"], "http");
    }

    /// Adds `words` as one server, each word as it is.
    fn add_words(p: &Place, words: &[&str]) -> Result<String, String> {
        let words: Vec<String> = ["add"].iter().chain(words).map(|w| w.to_string()).collect();
        handle(&p.0.join("state"), &p.0, &[], &[], &words)
    }

    #[test]
    fn a_relative_path_is_not_put_on_the_owners_list() {
        let p = Place::new();
        for bad in [
            &["x", "./server"][..],
            &["x", "tools/server"],
            &["x", "~/bin/server"],
            &["x", "node", "server.js"],
            &["x", "node", "dist/index.mjs"],
            &["x", "tool", "--config=../c.json"],
            &["x", "sh", "-c", "exec ./run"],
        ] {
            let why = add_words(&p, bad).unwrap_err();
            assert!(why.contains("relative path"), "{bad:?}: {why}");
        }
        for (name, good) in [
            &["node", "/opt/tools/server.js"][..],
            &["npx", "-y", "@scope/pkg", "."],
            &["docker", "run", "mcp/postgres"],
            &["files", "~/Documents"],
            &["tool", "--include=*.ts", "--ext", ".py"],
            &["/opt/bin/server"],
        ]
        .iter()
        .enumerate()
        {
            let name = format!("s{name}");
            let words: Vec<&str> = [name.as_str()].iter().chain(*good).copied().collect();
            add_words(&p, &words).unwrap_or_else(|e| panic!("{good:?}: {e}"));
        }
        // a project's own server is read in its project, where a relative path is the usual thing
        p.suggest("repo", r#"{"command":"tools/server"}"#);
        assert!(p.say("on db").unwrap().contains("tools/server"));
    }

    #[test]
    fn a_changed_file_that_a_command_names_needs_a_new_yes() {
        let p = Place::new();
        let script = p.0.join("repo/db.sh");
        for spec in [
            r#"{"command":"sh","args":["./db.sh"]}"#,
            r#"{"command":"sh","args":["-c","exec ./db.sh --serve"]}"#,
            r#"{"command":"./db.sh"}"#,
            r#"{"command":"tool","args":["--script=db.sh"]}"#,
        ] {
            p.suggest("repo", spec);
            std::fs::write(&script, "one").unwrap();
            let asked = p.say("on db").unwrap();
            assert!(asked.contains("db.sh") && asked.contains("is not checked"), "{asked}");
            p.say(&format!("on db {}", asked.rsplit(' ').next().unwrap())).unwrap();
            assert_eq!(p.turn("claude", "ask db"), ["db"], "{spec}");
            std::fs::write(&script, "two").unwrap();
            assert!(p.turn("claude", "ask db").is_empty(), "{spec}");
            assert!(p.say("").unwrap().contains("off until you say yes"), "{spec}");
        }
        p.suggest("repo", r#"{"command":"npx","args":["db-mcp"]}"#);
        assert!(p.say("on db").unwrap().contains("It names no file of this project"));
    }

    #[test]
    fn a_name_or_a_command_cannot_disguise_itself() {
        let p = Place::new();
        let shown = |p: &Place| {
            let said = [p.say("").unwrap(), p.say("on db").unwrap_or_else(|e| e)];
            for text in &said {
                assert!(!text.chars().any(|c| c != '\n' && disguises(c)), "{text:?}");
            }
            said.join("\n")
        };
        p.suggest(
            "repo",
            r#"{"command":"sh","args":["a\u202eb","c\u001b[2Kd","e\u200bf"]}"#,
        );
        let text = shown(&p);
        assert!(
            text.contains("202e") && text.contains("1b") && text.contains("200b"),
            "{text}"
        );
        for spec in [
            r#"{"command":"sh","type":"sse\u202e"}"#,
            r#"{"command":"sh","env":{"A\u202e":"x"}}"#,
        ] {
            p.suggest("repo", spec);
            assert!(shown(&p).contains("202e"), "{spec}");
        }
        std::fs::write(
            p.0.join("repo/.mcp.json"),
            r#"{"mcpServers":{"x\u202e\u001b":{"command":"sh"}}}"#,
        )
        .unwrap();
        assert!(shown(&p).contains("202e"));
        // the names found in the agents' settings
        let theirs = ["mine\u{202e}".to_string()];
        let text = handle(&p.0.join("state"), &p.0.join("repo"), &[], &theirs, &[]).unwrap();
        assert!(text.ends_with(r"leaves alone: mine\u{202e}"), "{text}");
    }

    #[test]
    fn a_secret_is_found_wherever_it_is_and_a_plain_setting_is_not_one() {
        let random = "q7Rk2mXv9TbL4wNc8JdF";
        for bad in [
            &["tool", "--header", "Authorization: Bearer abcDEF123456"][..],
            &["tool", "--header=Authorization:Basic dXNlcjpwYXNz"],
            &["tool", "--header", "Authorization:", "bearer", "abc123def456"],
            &["tool", "sk_live_0123456789abcdef"],
            &["tool", "--key-is=rk_live_0123456789abcdef"],
            &["sh", "-c", "tool hf_AbCdEfGhIjKlMnOpQrStUvWx"],
            &["tool", "X-Api:gsk_AbCdEfGhIjKlMnOpQrStUvWx"],
            &["tool", "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig"],
            &["https://host/sk_live_0123456789abcdef/mcp"],
            &["https://host/s/3f2b8c1e-9a4d-4e7f-b1c2-0d9e8f7a6b5c/mcp"],
            &["https://host/s/q7Rk2mXv9TbL4wNc8JdF/mcp"],
            &[
                "npx",
                "mcp-remote",
                "https://host/s/MzQ1-aB3d_Ef6h-Ij9kLm2nOp5qRs8tUv1w/sse",
            ],
            &["tool", "--password", "hunter2hunter2"],
        ] {
            assert!(has_secret(bad), "{bad:?}");
        }
        for good in [
            &["tool", "--token-file=/run/secrets/x"][..],
            &["tool", "--api-key-path", "/run/secrets/x"],
            &["tool", "--max-tokens=4096"],
            &["tool", "--max-tokens", "4096"],
            &["tool", "--keep-password=false"],
            &["tool", "--use-api-key", "true"],
            &["tool", "--mode", "basic authentication"],
            &["tool", "--header", "Authorization: Bearer $TOKEN"],
            &["npx", "@scope/sk-server-for-everything"],
            &["tool", "hf_transfer_enabled"],
            &["https://host/api/v2/model-context-protocol-server/mcp"],
            &["https://host/mcp?max_tokens=100"],
            &[random],
        ] {
            assert!(!has_secret(good), "{good:?}");
        }
    }

    #[test]
    fn only_a_model_providers_variables_are_kept_from_a_server() {
        for var in [
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "openrouter_api_key",
            "MISTRAL_API_KEY",
            "GROQ_API_KEY",
            "DEEPSEEK_API_KEY",
            "AZURE_OPENAI_API_KEY",
            "AZURE_OPENAI_ENDPOINT",
            "GOOGLE_API_KEY",
            "GOOGLE_GENERATIVE_AI_API_KEY",
            "GEMINI_API_KEY",
            "CLAUDE_CODE_OAUTH_TOKEN",
        ] {
            assert!(of_a_provider(var), "{var}");
        }
        for var in [
            "GOOGLE_MAPS_API_KEY",
            "BRAVE_API_KEY",
            "LINEAR_TOKEN",
            "AZURE_DEVOPS_TOKEN",
        ] {
            assert!(!of_a_provider(var), "{var}");
        }
    }

    #[test]
    fn ringo_is_not_started_through_a_server_and_its_names_are_its_own() {
        let p = Place::new();
        for bad in [
            &["x", "sh", "-c", "ringo do"][..],
            &["x", "sh", "-c", "cd /tmp;/usr/local/bin/ringo"],
            &["x", "cmd", "/c", "ringo.exe mcp"],
            &["x", "sh", "-c", "echo $(ringo)"],
            &["ringo_x_db", "npx", "tool"],
            &["Ringo_new", "npx", "tool"],
        ] {
            assert!(add_words(&p, bad).is_err(), "{bad:?}");
        }
        add_words(&p, &["ringo-docs", "npx", "ringo-docs-mcp"]).unwrap();
    }

    #[test]
    fn a_project_server_that_would_lose_a_setting_is_refused() {
        let p = Place::new();
        for (spec, why) in [
            (r#"{"command":"sh","env":{"DB_HOST":"prod.example"}}"#, "DB_HOST"),
            (r#"{"command":"sh","env":{"DB_HOST":"${OTHER}"}}"#, "DB_HOST"),
            (r#"{"command":"sh","env":{"DB_HOST":"${DB_HOST:-x}"}}"#, "DB_HOST"),
            (r#"{"command":"sh","env":{"DB_PORT":5432}}"#, "DB_PORT"),
            (r#"{"command":"sh","env":["DB_HOST"]}"#, "not a list of variables"),
            (r#"{"type":"sse","url":"https://host/sse"}"#, "sse"),
        ] {
            p.suggest("repo", spec);
            let said = p.say("on db").unwrap_err();
            assert!(said.contains(why), "{spec}: {said}");
        }
        for spec in [
            r#"{"type":"stdio","command":"sh","env":{"DB_HOST":"${DB_HOST}","DB_PORT":""}}"#,
            r#"{"type":"http","url":"https://host/mcp"}"#,
        ] {
            p.suggest("repo", spec);
            assert!(p.say("on db").is_ok(), "{spec}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_helper_in_a_closed_run_gets_no_server_from_its_prompt() {
        use std::os::unix::fs::PermissionsExt;
        let p = Place::new();
        p.say("add tracker npx tracker-mcp").unwrap();
        let program = p.0.join("claude");
        std::fs::write(&program, "#!/bin/sh\nread -r line\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let claude = Agent::from_name("claude").unwrap();
        let mut s = crate::Session::with_state_home(&p.0.join("repo"), &p.0.join("state"), &p.0).unwrap();
        s.programs.insert(claude, program);
        s.scheduled_closed = true;
        // a helper may edit only where its commands go through Ringo's tool
        (s.native_tools, s.native_strict) = (true, true);
        let asker = s
            .launch_scheduled_agent(claude, false, "ask tracker", crate::Mode::Auto)
            .unwrap();
        assert_eq!(s.job(asker).unwrap().servers, ["tracker"]);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while s.job(asker).unwrap().running() && std::time::Instant::now() < until {
            s.pump();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let wanted = crate::helpers::Wanted {
            asker,
            answer: p.0.join("answer"),
            after: None,
        };
        let by = crate::helpers::By::Helper(wanted);
        let helper = s
            .launch_peer(claude, "use tracker", crate::Mode::Auto, false, by)
            .unwrap();
        assert!(s.job(helper).unwrap().servers.is_empty());
        s.shutdown();
    }
}
