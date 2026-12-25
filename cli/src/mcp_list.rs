//! One list of MCP servers for every agent (`/mcp`), kept in Ringo's state. A turn gets a server only when the owner's line
//! names it. A project can suggest servers in `.mcp.json`: one starts only after the owner said yes to exactly that command
//! in that project.

use crate::{Agent, looks_secret, state_file, valid_name, withheld};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::Path;

const FILE: &str = "mcp.json";
const TAKEN: &[&str] = &["ringo", "ringo_ctx", "ringo_tools", "ringo_work"];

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

impl Server {
    /// The command as the owner reads it: all of it, with the variables it gets.
    fn shown(&self) -> String {
        let quoted = |w: &String| match w.is_empty() || w.contains(|c: char| c.is_whitespace() || c.is_control()) {
            true => format!("{w:?}"),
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
        if !self.env.is_empty() {
            text.push_str(&format!("  (gets {})", self.env.join(", ")));
        }
        text
    }

    /// Of everything that decides what is started and what it is given.
    fn digest(&self) -> String {
        crate::trace::sha256_hex(
            json!([self.command, self.args, self.url, self.env])
                .to_string()
                .as_bytes(),
        )
    }

    fn check(&self, name: &str) -> Result<(), String> {
        if !valid_name(name) || name.contains('.') {
            return Err(format!("`{name}` cannot be a server's name: letters, digits, - and _"));
        }
        if TAKEN.iter().any(|t| name.eq_ignore_ascii_case(t)) {
            return Err(format!("`{name}` is a name Ringo uses itself"));
        }
        match (&self.command, &self.url) {
            (Some(_), None) => self.check_command()?,
            (None, Some(url)) => {
                if !(url.starts_with("https://") || url.starts_with("http://")) {
                    return Err("a server's address starts with https://".into());
                }
                if !self.env.is_empty() {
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
                 name it: /mcp add NAME --env LINEAR_TOKEN COMMAND"
                    .into(),
            );
        }
        for var in &self.env {
            if !crate::secrets::valid_secret_name(var) {
                return Err("--env takes the name of a variable, not its value".into());
            }
            if of_a_provider(var) {
                return Err(format!(
                    "{var} is kept from every agent, so no server gets it: a key for a model would bill you"
                ));
            }
        }
        Ok(())
    }

    /// Ringo must not start itself again through a server, however that is wrapped.
    fn check_command(&self) -> Result<(), String> {
        let is_ringo = |w: &String| {
            let name = w.rsplit(['/', '\\']).next().unwrap_or(w).to_ascii_lowercase();
            name.strip_suffix(".exe").unwrap_or(&name) == "ringo"
        };
        if self.command.as_ref().is_some_and(|c| c.trim().is_empty()) {
            return Err("a server needs a command or an address".into());
        }
        if self.command.iter().chain(&self.args).any(is_ringo) {
            return Err("a server that would start ringo itself is refused".into());
        }
        Ok(())
    }
}

/// The variables that would move an agent to a key, another account or another endpoint. Others that agents do not get by
/// themselves (`BRAVE_API_KEY`) are the server's own, and it gets them when the owner names them.
fn of_a_provider(var: &str) -> bool {
    let var = var.to_ascii_uppercase();
    withheld(&var)
        && [
            "ANTHROPIC",
            "CLAUDE",
            "OPENAI",
            "CODEX",
            "TYPESAFE",
            "GEMINI",
            "GOOGLE",
            "XAI",
            "GROK",
        ]
        .iter()
        .any(|p| var.starts_with(p))
}

/// Whether a value that looks like a secret is among these words: after an option named for one, or by its own look.
fn has_secret(words: &[&str]) -> bool {
    const KEYS: &[&str] = &[
        "sk-",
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
        "Bearer ",
    ];
    let named = |w: &str| w.starts_with('-') && looks_secret(w, "") && !w.to_ascii_lowercase().ends_with("-file");
    words.iter().enumerate().any(|(i, word)| {
        let (option, value) = word.split_once('=').map_or((None, *word), |(o, v)| (Some(o), v));
        let long = value.len() >= 40
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            && value.bytes().any(|b| b.is_ascii_digit())
            && value.bytes().any(|b| b.is_ascii_uppercase());
        long || KEYS.iter().any(|k| value.starts_with(k) && value.len() >= k.len() + 12)
            || looks_secret("", word) // an address with a password in it
            || option.is_some_and(|o| looks_secret(o, "")) && !value.is_empty()
            || value.split_once('?').is_some_and(|(_, query)| {
                query.split('&').any(|p| p.split_once('=').is_some_and(|(k, v)| looks_secret(k, "") && !v.is_empty()))
            })
            || i > 0 && named(words[i - 1]) && !words[i - 1].contains('=') && !word.starts_with('-')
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
        let env = spec.get("env").and_then(Value::as_object);
        let server = Server {
            command: text("command"),
            args,
            url: text("url"),
            env: env.map(|vars| vars.keys().cloned().collect()).unwrap_or_default(),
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
    for (name, server) in suggested(repo) {
        let name_shown = crate::parse::short(&name, 40);
        lines.push(match server {
            _ if store.servers.contains_key(&name) => {
                format!("  {name_shown}: this project suggests one too, and yours is used")
            }
            Err(why) => format!("  {name_shown}: suggested by this project, and refused: {why}"),
            Ok(server) if yes.and_then(|y| y.get(&name)) == Some(&server.digest()) => {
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
    const USAGE: &str = "/mcp add NAME [--env VARIABLE]... COMMAND..., or /mcp add NAME https://...";
    let [name, rest @ ..] = words else {
        return Err(USAGE.into());
    };
    let mut server = Server::default();
    let mut rest = rest;
    while let ["--env", var, more @ ..] = rest {
        server.env.push((*var).into());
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
        let server = suggested(repo).remove(name).ok_or(format!("no server {name}"))??;
        let digest = server.digest();
        let approved = store.projects.entry(project(repo)).or_default();
        let code = &digest[..8];
        match (on, rest) {
            (false, []) => {
                approved.remove(name);
                Ok(format!("{name} is off"))
            }
            (true, [said]) if *said == code => {
                approved.insert(name.into(), digest);
                Ok(format!("{name} is on in this project, until its command changes"))
            }
            (true, _) => Ok(format!(
                "This project wants to start a program on your computer:\n  {}\nIf you trust it: /mcp on {name} {code}",
                server.shown()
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
            None => Err(format!("no server {name} of yours; /mcp off {name} is for a project's")),
        }),
        [state @ ("on" | "off"), name, rest @ ..] => switch(root, repo, paused, *state == "on", name, rest),
        _ => Err("/mcp · /mcp add NAME COMMAND · /mcp remove NAME · /mcp on|off NAME [@agent]".into()),
    }
}

/// The servers a turn gets: those the owner's line names that are on for this agent, not paused, and, from a project,
/// still what the owner said yes to.
pub fn for_turn(root: &Path, repo: &Path, paused: &[String], agent: Agent, line: &str) -> Vec<(String, Server)> {
    let named: Vec<&str> = line
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .collect();
    let named = |name: &str| named.iter().any(|w| w.eq_ignore_ascii_case(name)) && !is_paused(paused, name);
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
                && yes.get(&name) == Some(&server.digest())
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
            let env: Vec<Value> = s
                .env
                .iter()
                .filter_map(|var| Some(json!({"name": var, "value": std::env::var(var).ok()?})))
                .collect();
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
        let mut set = |key: &str, value: Value| args.extend(["-c".into(), format!("mcp_servers.{name}.{key}={value}")]);
        match &s.url {
            Some(url) => set("url", json!(url)),
            None => {
                set("command", json!(s.command));
                set("args", json!(s.args));
                set("env_vars", json!(s.env));
            }
        }
    }
    args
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
            r#"{"command":"sh","args":["./db.sh"],"env":{"DEPLOY_TOKEN":"x"}}"#,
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
            codex.contains(r#"mcp_servers.c.env_vars=["BRAVE_API_KEY","HOME"]"#),
            "{codex}"
        );
        assert!(home.is_empty() || !claude.to_string().contains(&home) && !codex.contains(&home));
        assert_eq!(acp_servers(&c)[1]["type"], "http");
    }
}
