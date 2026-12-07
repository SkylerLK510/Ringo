//! Load Cursor/Claude-style `{ "mcpServers": { name: { command, args, env } } }` configs and
//! resolve the built-in deepiri-polylogue server when the vendor tree or PATH binary is present.

use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Built-in server name for deepiri-polylogue (journal + live bridge).
pub const POLYLOGUE_SERVER: &str = "deepiri-polylogue";

/// One stdio MCP server: a command to spawn with optional args and env.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerConfig {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// Where this entry came from (path or "built-in"), for `/mcp` display.
    pub source: Option<String>,
}

impl ServerConfig {
    /// JSON blob suitable for Claude `--mcp-config` / Cursor-style `mcpServers` one entry.
    pub fn as_mcp_servers_json(&self) -> Value {
        let mut server = serde_json::json!({
            "command": self.command,
            "args": self.args,
        });
        if !self.env.is_empty() {
            server["env"] = Value::Object(
                self.env
                    .iter()
                    .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                    .collect(),
            );
        }
        serde_json::json!({ "mcpServers": { self.name.clone(): server } })
    }
}

/// Parse a Cursor/Claude MCP config document. Accepts a top-level `mcpServers` object, or a bare
/// map of server name → config (some tools write that).
pub fn parse_mcp_servers(raw: &str, source: &str) -> Result<Vec<ServerConfig>, String> {
    let value: Value = serde_json::from_str(raw).map_err(|e| format!("{source}: {e}"))?;
    let servers = value
        .get("mcpServers")
        .or_else(|| {
            value
                .as_object()
                .filter(|o| !o.contains_key("mcpServers"))
                .map(|_| &value)
        })
        .ok_or_else(|| format!("{source}: missing mcpServers object"))?;
    let obj = servers
        .as_object()
        .ok_or_else(|| format!("{source}: mcpServers must be an object"))?;
    let mut out = Vec::new();
    for (name, entry) in obj {
        let command = entry
            .get("command")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{source}: server {name} needs a command string"))?
            .to_string();
        let args = entry
            .get("args")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let mut env = BTreeMap::new();
        if let Some(map) = entry.get("env").and_then(Value::as_object) {
            for (k, v) in map {
                if let Some(s) = v.as_str() {
                    env.insert(k.clone(), s.to_string());
                }
            }
        }
        out.push(ServerConfig {
            name: name.clone(),
            command,
            args,
            env,
            source: Some(source.to_string()),
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

fn read_file_servers(path: &Path) -> Vec<ServerConfig> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    parse_mcp_servers(&raw, &path.display().to_string()).unwrap_or_default()
}

/// Merge configs. Later sources in `files` win on name collision. Built-in polylogue is added only
/// when no server already uses that name and the vendor tree or PATH binary is available.
pub fn load_servers(repo: &Path, home: &Path, ringo_state: &Path, ringo_checkout: &Path) -> Vec<ServerConfig> {
    // Lowest → highest priority so project `.mcp.json` wins.
    let files = [
        ringo_state.join("mcp.json"),
        ringo_checkout.join("mcp.json"),
        home.join(".cursor").join("mcp.json"),
        home.join(".claude.json"), // Claude Desktop sometimes nests MCP elsewhere; ignore if wrong shape
        repo.join(".mcp.json"),
        repo.join(".cursor").join("mcp.json"),
    ];
    let mut by_name: BTreeMap<String, ServerConfig> = BTreeMap::new();
    for path in &files {
        // Skip Claude Desktop's full config unless it actually has mcpServers.
        if path.file_name().and_then(|n| n.to_str()) == Some(".claude.json") {
            let Ok(raw) = fs::read_to_string(path) else { continue };
            if !raw.contains("mcpServers") {
                continue;
            }
        }
        for server in read_file_servers(path) {
            by_name.insert(server.name.clone(), server);
        }
    }
    if !by_name.contains_key(POLYLOGUE_SERVER) {
        if let Some(poly) = resolve_polylogue(repo, ringo_checkout) {
            by_name.insert(POLYLOGUE_SERVER.to_string(), poly);
        }
    }
    by_name.into_values().collect()
}

/// Prefer vendor venv/script, then `python3 -m deepiri_polylogue.mcp` with vendor src on PYTHONPATH,
/// then `deepiri-polylogue-mcp` on PATH. Returns None when nothing is available (missing submodule).
pub fn resolve_polylogue(repo: &Path, ringo_checkout: &Path) -> Option<ServerConfig> {
    let vendor_candidates = [
        repo.join("vendor/deepiri-polylogue"),
        ringo_checkout.join("vendor/deepiri-polylogue"),
    ];
    let vendor = vendor_candidates
        .into_iter()
        .find(|p| p.join("pyproject.toml").is_file() || p.join("src/deepiri_polylogue").is_dir());

    let mut env = BTreeMap::new();
    env.insert("POLYLOGUE_MCP_CWD".into(), repo.to_string_lossy().into_owned());
    // Default provider; Manager::launch_for_agent overwrites per turn.
    env.insert("POLYLOGUE_PROVIDER".into(), "ringo".into());

    if let Some(root) = vendor.as_ref() {
        let src = root.join("src");
        if src.is_dir() {
            let sep = if cfg!(windows) { ";" } else { ":" };
            let joined = match std::env::var_os("PYTHONPATH") {
                Some(prev) if !prev.is_empty() => {
                    format!("{}{sep}{}", src.display(), prev.to_string_lossy())
                }
                _ => src.display().to_string(),
            };
            env.insert("PYTHONPATH".into(), joined);
        }

        // Prefer an installed venv console script.
        for script in [
            root.join(".venv/bin/deepiri-polylogue-mcp"),
            root.join(".venv/Scripts/deepiri-polylogue-mcp.exe"),
            root.join("venv/bin/deepiri-polylogue-mcp"),
        ] {
            if script.is_file() {
                return Some(ServerConfig {
                    name: POLYLOGUE_SERVER.into(),
                    command: script.to_string_lossy().into_owned(),
                    args: Vec::new(),
                    env,
                    source: Some(format!("built-in ({})", root.display())),
                });
            }
        }
        // Prefer venv python -m
        for py in [
            root.join(".venv/bin/python"),
            root.join(".venv/Scripts/python.exe"),
            root.join("venv/bin/python"),
        ] {
            if py.is_file() {
                return Some(ServerConfig {
                    name: POLYLOGUE_SERVER.into(),
                    command: py.to_string_lossy().into_owned(),
                    args: vec!["-m".into(), "deepiri_polylogue.mcp".into()],
                    env,
                    source: Some(format!("built-in ({})", root.display())),
                });
            }
        }
        // System python with vendor src on PYTHONPATH.
        return Some(ServerConfig {
            name: POLYLOGUE_SERVER.into(),
            command: if cfg!(windows) {
                "python".into()
            } else {
                "python3".into()
            },
            args: vec!["-m".into(), "deepiri_polylogue.mcp".into()],
            env,
            source: Some(format!("built-in ({})", root.display())),
        });
    }

    if which("deepiri-polylogue-mcp").is_some() {
        return Some(ServerConfig {
            name: POLYLOGUE_SERVER.into(),
            command: "deepiri-polylogue-mcp".into(),
            args: Vec::new(),
            env,
            source: Some("built-in (PATH)".into()),
        });
    }
    None
}

fn which(bin: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{bin}.exe"));
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    None
}
