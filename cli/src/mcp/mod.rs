//! Ringo as an MCP client: load Cursor/Claude-style server configs, talk JSON-RPC over stdio,
//! list and call tools, and (when deepiri-polylogue is available) keep peer agents mutually aware.

mod client;
mod config;

pub use client::{Client, ToolInfo};
pub use config::{POLYLOGUE_SERVER, ServerConfig, load_servers, parse_mcp_servers, resolve_polylogue};

use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

/// How long one MCP request may wait for its reply before we give up.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Loaded server configs plus any live stdio clients (opened lazily, kept for the session).
pub struct Manager {
    pub servers: Vec<ServerConfig>,
    clients: Mutex<HashMap<String, Client>>,
    /// Servers the owner approved to start this session (`/mcp connect NAME`).
    approved: Mutex<HashSet<String>>,
    /// Project folder used as POLYLOGUE_MCP_CWD and as the default tool `cwd`.
    pub repo: PathBuf,
}

impl Manager {
    /// Merge project `.mcp.json`, `~/.cursor/mcp.json`, Ringo state `mcp.json`, and the built-in
    /// polylogue default when the vendor tree or PATH binary is present.
    pub fn load(repo: &Path, home: &Path, ringo_state: &Path, ringo_checkout: &Path) -> Self {
        let servers = load_servers(repo, home, ringo_state, ringo_checkout);
        Manager {
            servers,
            clients: Mutex::new(HashMap::new()),
            approved: Mutex::new(HashSet::new()),
            repo: repo.to_path_buf(),
        }
    }

    /// Empty manager (tests that do not exercise MCP).
    pub fn empty(repo: &Path) -> Self {
        Manager {
            servers: Vec::new(),
            clients: Mutex::new(HashMap::new()),
            approved: Mutex::new(HashSet::new()),
            repo: repo.to_path_buf(),
        }
    }

    pub fn has_polylogue(&self) -> bool {
        self.servers.iter().any(|s| s.name == POLYLOGUE_SERVER)
    }

    pub fn get(&self, name: &str) -> Option<&ServerConfig> {
        self.servers.iter().find(|s| s.name == name)
    }

    /// Launch config for `name` with per-agent polylogue provider env filled in when relevant.
    pub fn launch_for_agent(&self, name: &str, agent: &str) -> Option<ServerConfig> {
        let mut cfg = self.get(name)?.clone();
        if name == POLYLOGUE_SERVER {
            cfg.env.insert("POLYLOGUE_PROVIDER".into(), format!("ringo-{agent}"));
            cfg.env
                .entry("POLYLOGUE_MCP_CWD".into())
                .or_insert_with(|| self.repo.to_string_lossy().into_owned());
        }
        Some(cfg)
    }

    /// Mark a configured server as approved to start. Does not spawn it yet.
    pub fn approve(&self, name: &str) -> Result<(), String> {
        if self.get(name).is_none() {
            return Err(format!("no MCP server named {name}"));
        }
        self.approved
            .lock()
            .map_err(|_| "MCP approval lock poisoned".to_string())?
            .insert(name.to_string());
        Ok(())
    }

    pub fn is_approved(&self, name: &str) -> bool {
        self.approved
            .lock()
            .ok()
            .map(|s| s.contains(name))
            .unwrap_or(false)
    }

    pub fn is_connected(&self, name: &str) -> bool {
        self.clients
            .lock()
            .ok()
            .map(|m| m.contains_key(name))
            .unwrap_or(false)
    }

    /// Connect (or reuse) a named server after explicit owner approval (`/mcp connect NAME`).
    pub fn connect(&self, name: &str) -> Result<(), String> {
        let cfg = self
            .get(name)
            .cloned()
            .ok_or_else(|| format!("no MCP server named {name}"))?;
        if !self.is_approved(name) {
            return Err(format!(
                "MCP server '{name}' is not approved yet; run `/mcp connect {name}` first"
            ));
        }
        let mut map = self.lock()?;
        if map.contains_key(name) {
            return Ok(());
        }
        let mut client = Client::spawn(&cfg)?;
        client.initialize(REQUEST_TIMEOUT)?;
        client.list_tools(REQUEST_TIMEOUT)?;
        map.insert(name.to_string(), client);
        Ok(())
    }

    /// Approve and connect in one step (`/mcp connect NAME`).
    pub fn approve_and_connect(&self, name: &str) -> Result<String, String> {
        self.approve(name)?;
        self.connect(name)?;
        let n = self.cached_tools(name).len();
        Ok(format!(
            "  connected {name} ({n} tool{})",
            if n == 1 { "" } else { "s" }
        ))
    }

    /// Tools known for `name` after a successful connect (empty if never connected).
    pub fn cached_tools(&self, name: &str) -> Vec<ToolInfo> {
        self.clients
            .lock()
            .ok()
            .and_then(|m| m.get(name).map(|c| c.tools.clone()))
            .unwrap_or_default()
    }

    /// Ensure connected and return tools.
    pub fn tools(&self, name: &str) -> Result<Vec<ToolInfo>, String> {
        self.connect(name)?;
        Ok(self.cached_tools(name))
    }

    pub fn call(&self, server: &str, tool: &str, arguments: Value) -> Result<Value, String> {
        self.connect(server)?;
        let mut map = self.lock()?;
        let client = map
            .get_mut(server)
            .ok_or_else(|| format!("MCP server {server} is not connected"))?;
        client.call_tool(tool, arguments, REQUEST_TIMEOUT)
    }

    /// Human-readable `/mcp` listing. Never starts a server — use `/mcp connect NAME` first.
    pub fn status_text(&self) -> String {
        if self.servers.is_empty() {
            return "  no MCP servers configured (add project .mcp.json, ~/.cursor/mcp.json, or \
                     ~/.local/share/ringo/mcp.json; deepiri-polylogue is auto-registered when vendor/ \
                     or PATH provides it)\n  start one with `/mcp connect NAME`"
                .into();
        }
        let mut lines = vec![format!(
            "  MCP servers ({}):  `/mcp connect NAME` starts a server (approval + timeout {}s)",
            self.servers.len(),
            REQUEST_TIMEOUT.as_secs()
        )];
        for cfg in &self.servers {
            let state = if self.is_connected(&cfg.name) {
                "connected"
            } else if self.is_approved(&cfg.name) {
                "approved, not connected"
            } else {
                "idle — needs `/mcp connect`"
            };
            let src = cfg.source.as_deref().unwrap_or("built-in");
            lines.push(format!(
                "  {}  [{}, {state}]\n    {} {}",
                cfg.name,
                src,
                cfg.command,
                cfg.args.join(" ")
            ));
            if self.is_connected(&cfg.name) {
                let tools = self.cached_tools(&cfg.name);
                if tools.is_empty() {
                    lines.push("    (no tools)".into());
                } else {
                    for t in tools {
                        let desc = t.description.trim();
                        if desc.is_empty() {
                            lines.push(format!("    - {}", t.name));
                        } else {
                            lines.push(format!("    - {}: {}", t.name, crate::parse::short(desc, 80)));
                        }
                    }
                }
            }
        }
        lines.join("\n")
    }

    /// Start-of-turn awareness pack for an agent: call polylogue_turn_aware when the server is
    /// configured. Failures are soft — the turn still runs without the pack.
    pub fn turn_sync_pack(&self, agent: &str) -> Option<String> {
        if !self.has_polylogue() {
            return None;
        }
        let args = json!({
            "cwd": self.repo,
            "participant_id": format!("ringo-{agent}"),
            "session": "ringo",
        });
        match self.call(POLYLOGUE_SERVER, "polylogue_turn_aware", args) {
            Ok(value) => Some(format_turn_pack(&value)),
            Err(_) => {
                // Fall back to sync_pack alone if turn_aware is missing or failed.
                let args = json!({ "cwd": self.repo, "lines": 40 });
                self.call(POLYLOGUE_SERVER, "polylogue_sync_pack", args)
                    .ok()
                    .map(|v| format_tool_text(&v))
            }
        }
    }

    /// Send a live bridge message to a peer via polylogue_bridge_send (`/message @agent TEXT`).
    pub fn bridge_send(&self, from_agent: &str, to: &str, text: &str) -> Result<String, String> {
        if !self.has_polylogue() {
            return Err(
                "deepiri-polylogue MCP is not configured (vendor/deepiri-polylogue missing \
                        and deepiri-polylogue-mcp not on PATH)"
                    .into(),
            );
        }
        let args = json!({
            "text": text,
            "cwd": self.repo,
            "participant_id": format!("ringo-{from_agent}"),
            "to": to.trim_start_matches('@'),
        });
        let value = self.call(POLYLOGUE_SERVER, "polylogue_bridge_send", args)?;
        Ok(format_tool_text(&value))
    }

    fn lock(&self) -> Result<MutexGuard<'_, HashMap<String, Client>>, String> {
        self.clients.lock().map_err(|_| "MCP client lock poisoned".into())
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        if let Ok(mut map) = self.clients.lock() {
            map.clear(); // Client::drop kills children
        }
    }
}

fn format_turn_pack(value: &Value) -> String {
    let text = format_tool_text(value);
    format!(
        "Shared peer awareness (polylogue turn pack — other agents in this project may be live; \
         use polylogue_bridge_send / polylogue_peers when you need them):\n\n{text}"
    )
}

/// Prefer MCP tool result content[].text; otherwise compact JSON.
fn format_tool_text(value: &Value) -> String {
    if let Some(arr) = value.get("content").and_then(Value::as_array) {
        let parts: Vec<&str> = arr
            .iter()
            .filter_map(|c| c.get("text").and_then(Value::as_str))
            .collect();
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    if let Some(s) = value.as_str() {
        return s.to_string();
    }
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse_cursor_style_mcp_servers() {
        let raw = r#"{
            "mcpServers": {
                "demo": {
                    "command": "python3",
                    "args": ["-m", "demo"],
                    "env": {"A": "1"}
                }
            }
        }"#;
        let servers = parse_mcp_servers(raw, "test").unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "demo");
        assert_eq!(servers[0].command, "python3");
        assert_eq!(servers[0].args, vec!["-m", "demo"]);
        assert_eq!(servers[0].env.get("A").map(String::as_str), Some("1"));
    }

    #[test]
    fn load_order_project_wins_over_cursor() {
        let dir = tempfile_dir("mcp-load");
        let project = dir.join("proj");
        let home = dir.join("home");
        let state = dir.join("state");
        let checkout = dir.join("checkout");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(home.join(".cursor")).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::write(
            home.join(".cursor/mcp.json"),
            r#"{"mcpServers":{"shared":{"command":"from-cursor"},"only-cursor":{"command":"c"}}}"#,
        )
        .unwrap();
        std::fs::write(
            project.join(".mcp.json"),
            r#"{"mcpServers":{"shared":{"command":"from-project"}}}"#,
        )
        .unwrap();
        let servers = load_servers(&project, &home, &state, &checkout);
        let shared = servers.iter().find(|s| s.name == "shared").unwrap();
        assert_eq!(shared.command, "from-project");
        assert!(servers.iter().any(|s| s.name == "only-cursor"));
    }

    #[test]
    fn fake_stdio_server_tools_list_roundtrip() {
        let script = r#"
import sys, json
def recv():
    line = sys.stdin.readline()
    if not line:
        return None
    return json.loads(line)
def send(obj):
    sys.stdout.write(json.dumps(obj, separators=(',', ':')) + '\n')
    sys.stdout.flush()
while True:
    msg = recv()
    if msg is None:
        break
    mid = msg.get('id')
    method = msg.get('method')
    if method == 'initialize':
        send({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"0"}}})
    elif method == 'notifications/initialized':
        pass
    elif method == 'tools/list':
        send({"jsonrpc":"2.0","id":mid,"result":{"tools":[{"name":"echo","description":"echo text","inputSchema":{"type":"object","properties":{"text":{"type":"string"}}}}]}})
    elif method == 'tools/call':
        text = (msg.get('params') or {}).get('arguments', {}).get('text', '')
        send({"jsonrpc":"2.0","id":mid,"result":{"content":[{"type":"text","text": text}]}})
    elif method == 'notifications/cancelled':
        pass
    else:
        if mid is not None:
            send({"jsonrpc":"2.0","id":mid,"error":{"code":-32601,"message":"unknown"}})
"#;
        let cfg = ServerConfig {
            name: "fake".into(),
            command: "python3".into(),
            args: vec!["-c".into(), script.into()],
            env: Default::default(),
            source: Some("test".into()),
        };
        let mut client = Client::spawn(&cfg).expect("spawn fake server");
        client.initialize(Duration::from_secs(5)).expect("initialize");
        let tools = client.list_tools(Duration::from_secs(5)).expect("tools/list");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "echo");
        let result = client
            .call_tool("echo", json!({"text": "ping"}), Duration::from_secs(5))
            .expect("tools/call");
        assert_eq!(format_tool_text(&result), "ping");
    }

    fn tempfile_dir(label: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "ringo-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn resolve_polylogue_tolerates_missing_vendor() {
        let dir = tempfile_dir("poly-miss");
        // Clear PATH so a machine-installed deepiri-polylogue-mcp cannot shadow "missing".
        let prev = std::env::var_os("PATH");
        // SAFETY: test-only PATH mutation; restored below.
        unsafe { std::env::set_var("PATH", "") };
        let resolved = resolve_polylogue(&dir, &dir);
        match prev {
            Some(p) => unsafe { std::env::set_var("PATH", p) },
            None => unsafe { std::env::remove_var("PATH") },
        }
        assert!(resolved.is_none(), "{resolved:?}");
    }

    /// Live vendor smoke: needs `vendor/deepiri-polylogue` with a `.venv` (see scripts/setup-polylogue.sh).
    #[test]
    fn real_vendor_polylogue_lists_tools_and_turn_aware() {
        let checkout = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("cli parent is checkout")
            .to_path_buf();
        let vendor = checkout.join("vendor/deepiri-polylogue");
        let venv_mcp = vendor.join(".venv/bin/deepiri-polylogue-mcp");
        if !venv_mcp.is_file() {
            eprintln!("skip: run scripts/setup-polylogue.sh first ({})", venv_mcp.display());
            return;
        }
        let Some(cfg) = resolve_polylogue(&checkout, &checkout) else {
            panic!("resolve_polylogue should find vendor at {}", vendor.display());
        };
        assert_eq!(cfg.name, POLYLOGUE_SERVER);
        assert!(
            cfg.command.contains("deepiri-polylogue-mcp") || cfg.args.iter().any(|a| a.contains("deepiri_polylogue")),
            "unexpected launch: {} {:?}",
            cfg.command,
            cfg.args
        );
        let mgr = Manager {
            servers: vec![cfg],
            clients: Mutex::new(HashMap::new()),
            approved: Mutex::new(HashSet::new()),
            repo: checkout.clone(),
        };
        mgr.approve(POLYLOGUE_SERVER).expect("approve polylogue");
        let tools = mgr.tools(POLYLOGUE_SERVER).expect("connect + tools/list");
        assert!(
            tools.iter().any(|t| t.name == "polylogue_turn_aware"),
            "missing polylogue_turn_aware: {:?}",
            tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>()
        );
        let pack = mgr.turn_sync_pack("smoke").expect("turn_aware should return a pack");
        assert!(
            pack.to_ascii_lowercase().contains("polylogue") || pack.contains("sync"),
            "{pack}"
        );
    }

    /// Smoke: Content-Length framed *replies* are accepted (older SDK style). The client still
    /// writes newline JSON, which this fake server reads; only its responses use Content-Length.
    #[test]
    fn content_length_framing_roundtrip() {
        let script = r#"
import sys, json
def read_msg():
    line = sys.stdin.readline()
    if not line:
        raise EOFError
    return json.loads(line)
def write_msg(obj):
    raw = json.dumps(obj).encode()
    sys.stdout.buffer.write(f'Content-Length: {len(raw)}\r\n\r\n'.encode())
    sys.stdout.buffer.write(raw)
    sys.stdout.buffer.flush()
while True:
    try:
        msg = read_msg()
    except Exception:
        break
    mid = msg.get('id')
    method = msg.get('method')
    if method == 'initialize':
        write_msg({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"cl","version":"0"}}})
    elif method == 'notifications/initialized':
        pass
    elif method == 'tools/list':
        write_msg({"jsonrpc":"2.0","id":mid,"result":{"tools":[{"name":"noop","description":"n","inputSchema":{"type":"object"}}]}})
"#;
        let cfg = ServerConfig {
            name: "cl".into(),
            command: "python3".into(),
            args: vec!["-c".into(), script.into()],
            env: Default::default(),
            source: Some("test".into()),
        };
        let mut client = Client::spawn(&cfg).expect("spawn");
        client.initialize(Duration::from_secs(5)).expect("init");
        let tools = client.list_tools(Duration::from_secs(5)).expect("list");
        assert_eq!(tools[0].name, "noop");
    }
}
