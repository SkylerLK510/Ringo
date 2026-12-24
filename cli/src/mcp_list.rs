//! One MCP list for every agent: kept in Ringo's state, given to a turn only when the line names it.

use crate::state_file;
use crate::{looks_secret, state_root, valid_name};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

const TAKEN: &[&str] = &["ringo", "ringo_ctx", "ringo_tools", "ringo_work"];

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Server {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Names of variables the server needs. Never the values.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,
    #[serde(default = "yes")]
    pub on: bool,
    /// Agents this server is on for. Empty: every agent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<String>,
    /// Came from a project's `.mcp.json`.
    #[serde(default)]
    pub project: bool,
    /// Digest of the command the owner approved, for a project server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved: Option<String>,
}

fn yes() -> bool {
    true
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    servers: BTreeMap<String, Server>,
}

fn path() -> PathBuf {
    state_root().join("mcp.json")
}

fn load() -> Result<File, String> {
    let path = path();
    if !path.exists() {
        return Ok(File::default());
    }
    let bytes = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("{} cannot be read: {e}", path.display()))
}

fn save(file: &File) -> Result<(), String> {
    let path = path();
    let _lock = state_file::lock(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let bytes = serde_json::to_vec_pretty(file).map_err(|e| e.to_string())?;
    state_file::replace(&path, &bytes).map_err(|e| format!("{}: {e}", path.display()))
}

fn digest_of(server: &Server) -> String {
    let text = format!(
        "{} {:?} {}",
        server.command.as_deref().unwrap_or(""),
        server.args,
        server.url.as_deref().unwrap_or("")
    );
    format!("{:x}", sha2_32(text.as_bytes()))
}

fn sha2_32(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

fn reserved(name: &str) -> bool {
    TAKEN.iter().any(|t| name.eq_ignore_ascii_case(t))
}

fn starts_ringo(command: &str) -> bool {
    Path::new(command)
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("ringo"))
}

fn refuse_secret(text: &str) -> Result<(), String> {
    let keyish = text.starts_with("sk-")
        || text.contains("sk-ant-")
        || (text.len() > 40 && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    if keyish || looks_secret("ARG", text) || looks_secret(text, text) {
        return Err(
            "that looks like a secret. Put the name of a variable in the entry (`env`: [\"LINEAR_TOKEN\"]), not the value: arguments can be read by other programs on this machine"
                .into(),
        );
    }
    Ok(())
}

fn check_server(name: &str, server: &Server) -> Result<(), String> {
    if !valid_name(name) {
        return Err(format!("`{name}` cannot be a server name"));
    }
    if reserved(name) {
        return Err(format!("`{name}` is a name Ringo uses"));
    }
    if let Some(command) = &server.command {
        if starts_ringo(command) {
            return Err("a server that would start ringo itself is refused".into());
        }
        refuse_secret(command)?;
        for arg in &server.args {
            refuse_secret(arg)?;
        }
    }
    if let Some(url) = &server.url {
        refuse_secret(url)?;
    }
    for var in &server.env {
        if looks_secret(var, "") {
            // the name looks like a secret: that is the point, the value stays in the environment
        }
        if var.contains('=') {
            return Err("env names a variable, not a value".into());
        }
    }
    if server.command.is_none() && server.url.is_none() {
        return Err("a server needs a command or a URL".into());
    }
    Ok(())
}

/// Project `.mcp.json` servers, off until the owner says yes to that command.
pub fn project_suggestions(repo: &Path) -> Vec<(String, Server)> {
    let path = repo.join(".mcp.json");
    let Ok(bytes) = fs::read(&path) else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    let Some(map) = v.get("mcpServers").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (name, spec) in map {
        let command = spec.get("command").and_then(Value::as_str).map(str::to_string);
        let args = spec
            .get("args")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        let url = spec.get("url").and_then(Value::as_str).map(str::to_string);
        let env = spec
            .get("env")
            .and_then(Value::as_object)
            .map(|o| o.keys().cloned().collect())
            .unwrap_or_default();
        out.push((
            name.clone(),
            Server {
                command,
                args,
                url,
                env,
                on: false,
                agents: Vec::new(),
                project: true,
                approved: None,
            },
        ));
    }
    out
}

pub fn list_text(repo: &Path, paused: &[String], theirs: &[String]) -> String {
    let file = load().unwrap_or_default();
    let mut lines = vec![
        "MCP servers. The agent can use what the server can do, and the server sees each named variable's value."
            .into(),
        "A project cannot start a program until you say yes to that command.".into(),
    ];
    if file.servers.is_empty() {
        lines.push("  (none added)".into());
    }
    for (name, server) in &file.servers {
        let how = server
            .command
            .as_ref()
            .map(|c| format!("{c} {}", server.args.join(" ")))
            .or_else(|| server.url.clone())
            .unwrap_or_default();
        let state = if !server.on {
            "off"
        } else if paused.iter().any(|p| p.eq_ignore_ascii_case(name)) {
            "paused by /connect"
        } else {
            "on"
        };
        let who = if server.agents.is_empty() {
            "every agent".into()
        } else {
            server.agents.join(", ")
        };
        lines.push(format!("  {name}  {state}  {who}  {how}"));
        if !server.env.is_empty() {
            lines.push(format!("    env {}", server.env.join(", ")));
        }
    }
    for (name, server) in project_suggestions(repo) {
        let digest = digest_of(&server);
        let approved = file.servers.get(&name).and_then(|s| s.approved.as_deref()) == Some(digest.as_str());
        if !approved {
            let how = server.command.clone().or(server.url.clone()).unwrap_or_default();
            lines.push(format!(
                "  {name}  suggested by this project, off until you say yes  {how}"
            ));
        }
    }
    if !theirs.is_empty() {
        lines.push(format!(
            "  Claude's and Codex's own settings also name: {} (Ringo does not edit those)",
            theirs.join(", ")
        ));
    }
    lines.join("\n")
}

pub fn add_command(name: &str, command: &str, args: &[String], env: &[String]) -> Result<String, String> {
    let server = Server {
        command: Some(command.into()),
        args: args.to_vec(),
        env: env.to_vec(),
        on: true,
        ..Server::default()
    };
    check_server(name, &server)?;
    let mut file = load()?;
    file.servers.insert(name.into(), server);
    save(&file)?;
    Ok(format!("added {name}"))
}

pub fn add_url(name: &str, url: &str, env: &[String]) -> Result<String, String> {
    let server = Server {
        url: Some(url.into()),
        env: env.to_vec(),
        on: true,
        ..Server::default()
    };
    check_server(name, &server)?;
    let mut file = load()?;
    file.servers.insert(name.into(), server);
    save(&file)?;
    Ok(format!("added {name}"))
}

pub fn remove(name: &str) -> Result<String, String> {
    let mut file = load()?;
    if file.servers.remove(name).is_none() {
        return Err(format!("no server {name}"));
    }
    save(&file)?;
    Ok(format!("removed {name}"))
}

pub fn set_on(name: &str, on: bool, agent: Option<&str>, repo: &Path, paused: &[String]) -> Result<String, String> {
    if on && paused.iter().any(|p| p.eq_ignore_ascii_case(name)) {
        return Err(format!("/connect has {name} paused, so /mcp cannot turn it on"));
    }
    let mut file = load()?;
    if !file.servers.contains_key(name) {
        if let Some((_, mut server)) = project_suggestions(repo).into_iter().find(|(n, _)| n == name) {
            if on {
                server.approved = Some(digest_of(&server));
                server.on = true;
                server.project = true;
                check_server(name, &server)?;
                file.servers.insert(name.into(), server);
            } else {
                return Ok(format!("{name} is already off"));
            }
        } else {
            return Err(format!("no server {name}"));
        }
    } else if let Some(server) = file.servers.get_mut(name) {
        if server.project && on {
            let current = project_suggestions(repo)
                .into_iter()
                .find(|(n, _)| n == name)
                .map(|(_, s)| digest_of(&s));
            if current.as_deref() != server.approved.as_deref() {
                return Err(format!(
                    "{name} in this project changed; say yes again with /mcp on {name}"
                ));
            }
        }
        server.on = on;
        if let Some(agent) = agent {
            if on {
                if !server.agents.iter().any(|a| a == agent) {
                    server.agents.push(agent.into());
                }
            } else {
                server.agents.retain(|a| a != agent);
                if server.agents.is_empty() {
                    server.on = false;
                }
            }
        }
    }
    save(&file)?;
    Ok(format!("{name} is {}", if on { "on" } else { "off" }))
}

/// Servers a turn may load: on, not paused, for this agent, named in the line or its service, and not in read mode.
pub fn for_turn(text: &str, agent: &str, read_mode: bool, paused: &[String], repo: &Path) -> Vec<(String, Server)> {
    if read_mode {
        return Vec::new();
    }
    let file = load().unwrap_or_default();
    let words: BTreeSet<String> = text
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .filter(|w| !w.is_empty())
        .map(|w| w.to_ascii_lowercase())
        .collect();
    let mut out = Vec::new();
    for (name, server) in file.servers {
        if !server.on {
            continue;
        }
        if paused.iter().any(|p| p.eq_ignore_ascii_case(&name)) {
            continue;
        }
        if !server.agents.is_empty() && !server.agents.iter().any(|a| a == agent) {
            continue;
        }
        if server.project {
            let current = project_suggestions(repo)
                .into_iter()
                .find(|(n, _)| n == &name)
                .map(|(_, s)| digest_of(&s));
            if current.as_deref() != server.approved.as_deref() {
                continue;
            }
        }
        let named = words.contains(&name.to_ascii_lowercase())
            || server
                .command
                .as_ref()
                .is_some_and(|c| words.iter().any(|w| c.to_ascii_lowercase().contains(w) && w.len() > 2));
        if named {
            out.push((name, server));
        }
    }
    out
}

pub fn claude_config(servers: &[(String, Server)]) -> Option<Value> {
    if servers.is_empty() {
        return None;
    }
    let mut map = serde_json::Map::new();
    for (name, server) in servers {
        let mut entry = serde_json::Map::new();
        if let Some(command) = &server.command {
            entry.insert("command".into(), json!(command));
            entry.insert("args".into(), json!(server.args));
        }
        if let Some(url) = &server.url {
            entry.insert("url".into(), json!(url));
        }
        if !server.env.is_empty() {
            let mut env = serde_json::Map::new();
            for var in &server.env {
                if let Ok(value) = std::env::var(var) {
                    env.insert(var.clone(), json!(value));
                }
            }
            entry.insert("env".into(), Value::Object(env));
        }
        map.insert(name.clone(), Value::Object(entry));
    }
    Some(json!({"mcpServers": map}))
}

pub fn acp_servers(servers: &[(String, Server)]) -> Value {
    let mut list = Vec::new();
    for (name, server) in servers {
        if let Some(command) = &server.command {
            let mut env = Vec::new();
            for var in &server.env {
                if let Ok(value) = std::env::var(var) {
                    env.push(json!({"name": var, "value": value}));
                }
            }
            list.push(json!({"name": name, "command": command, "args": server.args, "env": env}));
        } else if let Some(url) = &server.url {
            list.push(json!({"type": "http", "name": name, "url": url, "headers": []}));
        }
    }
    json!(list)
}

pub fn codex_args(servers: &[(String, Server)]) -> Vec<String> {
    let mut args = Vec::new();
    for (name, server) in servers {
        if let Some(command) = &server.command {
            args.push("-c".into());
            args.push(format!("mcp_servers.{name}.command={}", json!(command)));
            args.push("-c".into());
            args.push(format!("mcp_servers.{name}.args={}", json!(server.args)));
            if !server.env.is_empty() {
                args.push("-c".into());
                args.push(format!("mcp_servers.{name}.env_vars={}", json!(server.env)));
            }
        } else if let Some(url) = &server.url {
            args.push("-c".into());
            args.push(format!("mcp_servers.{name}.url={}", json!(url)));
        }
    }
    args
}

pub fn names() -> Vec<String> {
    load().map(|f| f.servers.keys().cloned().collect()).unwrap_or_default()
}

/// Handle `/mcp` and `ringo mcp`.
pub fn handle(args: &str, repo: &Path, paused: &[String], theirs: &[String]) -> Result<String, String> {
    let mut words = args.split_whitespace();
    match words.next() {
        None => Ok(list_text(repo, paused, theirs)),
        Some("add") => {
            let name = words.next().ok_or("/mcp add NAME COMMAND... or /mcp add NAME URL")?;
            let rest: Vec<&str> = words.collect();
            if rest.is_empty() {
                return Err("/mcp add NAME COMMAND... or /mcp add NAME URL".into());
            }
            if rest[0].contains("://") {
                add_url(name, rest[0], &[])
            } else {
                let command = rest[0];
                let args: Vec<String> = rest[1..].iter().map(|s| (*s).to_string()).collect();
                add_command(name, command, &args, &[])
            }
        }
        Some("remove") => {
            let name = words.next().ok_or("/mcp remove NAME")?;
            remove(name)
        }
        Some("on" | "off") => {
            let on = args.split_whitespace().next() == Some("on");
            let name = words.next().ok_or("/mcp on|off NAME [@agent]")?;
            let agent = words.next().and_then(|w| w.strip_prefix('@'));
            set_on(name, on, agent, repo, paused)
        }
        Some(other) => Err(format!("unknown /mcp word `{other}`")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_and_ringo_are_refused() {
        assert!(
            check_server(
                "ringo",
                &Server {
                    command: Some("npx".into()),
                    ..Server::default()
                }
            )
            .is_err()
        );
        assert!(
            check_server(
                "linear",
                &Server {
                    command: Some("ringo".into()),
                    ..Server::default()
                }
            )
            .is_err()
        );
    }

    #[test]
    fn a_secret_value_is_refused() {
        let err = refuse_secret("sk-secret-token-value").unwrap_err();
        assert!(err.contains("secret"));
    }
}
