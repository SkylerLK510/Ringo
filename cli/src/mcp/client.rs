//! Minimal JSON-RPC MCP stdio client: initialize, tools/list, tools/call, and ignore notifications.
//!
//! Wire format: newline-delimited JSON (MCP 2024-11-05 stdio). Readers also accept Content-Length
//! framing used by some older SDK builds.

use super::config::ServerConfig;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

const PROTOCOL_VERSION: &str = "2024-11-05";

#[derive(Clone, Debug)]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// One live MCP server subprocess.
pub struct Client {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    pub tools: Vec<ToolInfo>,
    /// Bytes left to read of a Content-Length body after headers were consumed.
    pending_body: Option<usize>,
}

impl Client {
    pub fn spawn(cfg: &ServerConfig) -> Result<Self, String> {
        let mut cmd = Command::new(&cfg.command);
        cmd.args(&cfg.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .envs(cfg.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("could not start MCP server '{}': {} ({e})", cfg.name, cfg.command))?;
        let stdin = child.stdin.take().ok_or("MCP server stdin missing")?;
        let stdout = child.stdout.take().ok_or("MCP server stdout missing")?;
        Ok(Client {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 1,
            tools: Vec::new(),
            pending_body: None,
        })
    }

    pub fn initialize(&mut self, timeout: Duration) -> Result<Value, String> {
        let result = self.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {
                    "name": "ringo",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
            timeout,
        )?;
        self.notify("notifications/initialized", json!({}))?;
        Ok(result)
    }

    pub fn list_tools(&mut self, timeout: Duration) -> Result<Vec<ToolInfo>, String> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut params = json!({});
            if let Some(c) = &cursor {
                params["cursor"] = Value::String(c.clone());
            }
            let result = self.request("tools/list", params, timeout)?;
            if let Some(arr) = result.get("tools").and_then(Value::as_array) {
                for t in arr {
                    let name = t.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                    if name.is_empty() {
                        continue;
                    }
                    tools.push(ToolInfo {
                        name,
                        description: t.get("description").and_then(Value::as_str).unwrap_or("").to_string(),
                        input_schema: t
                            .get("inputSchema")
                            .cloned()
                            .unwrap_or_else(|| json!({"type": "object"})),
                    });
                }
            }
            cursor = result.get("nextCursor").and_then(Value::as_str).map(str::to_string);
            if cursor.as_ref().is_none_or(|c| c.is_empty()) {
                break;
            }
        }
        self.tools = tools.clone();
        Ok(tools)
    }

    pub fn call_tool(&mut self, name: &str, arguments: Value, timeout: Duration) -> Result<Value, String> {
        self.request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
            }),
            timeout,
        )
    }

    fn request(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.write_message(&msg)?;
        let deadline = Instant::now() + timeout;
        loop {
            let msg = self.read_message(deadline)?;
            // Notifications: no id — ignore and keep waiting for our response.
            if msg.get("id").is_none() && msg.get("method").is_some() {
                continue;
            }
            let Some(reply_id) = msg.get("id") else {
                continue;
            };
            if reply_id.as_u64() != Some(id)
                && reply_id.as_i64() != Some(id as i64)
                && reply_id.as_str().and_then(|s| s.parse().ok()) != Some(id)
            {
                // Response for another request (should not happen single-threaded) — skip.
                continue;
            }
            if let Some(err) = msg.get("error") {
                let message = err.get("message").and_then(Value::as_str).unwrap_or("MCP error");
                return Err(message.to_string());
            }
            return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.write_message(&msg)
    }

    fn write_message(&mut self, msg: &Value) -> Result<(), String> {
        // Prefer newline-delimited JSON (current MCP stdio spec).
        let line = serde_json::to_string(msg).map_err(|e| e.to_string())?;
        writeln!(self.stdin, "{line}").map_err(|e| format!("MCP write failed: {e}"))?;
        self.stdin.flush().map_err(|e| format!("MCP flush failed: {e}"))
    }

    fn read_message(&mut self, deadline: Instant) -> Result<Value, String> {
        loop {
            if Instant::now() > deadline {
                return Err("MCP request timed out".into());
            }
            // If a prior Content-Length header left a body size, finish it.
            if let Some(n) = self.pending_body.take() {
                let mut buf = vec![0u8; n];
                self.stdout
                    .read_exact(&mut buf)
                    .map_err(|e| format!("MCP read body: {e}"))?;
                return serde_json::from_slice(&buf).map_err(|e| format!("MCP JSON: {e}"));
            }
            let mut line = String::new();
            let n = self.read_line_deadline(&mut line, deadline)?;
            if n == 0 {
                return Err("MCP server closed stdout".into());
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                continue;
            }
            // Content-Length framing (LSP-style).
            if let Some(rest) = trimmed
                .strip_prefix("Content-Length:")
                .or_else(|| trimmed.strip_prefix("content-length:"))
            {
                let len: usize = rest.trim().parse().map_err(|_| "bad Content-Length")?;
                // Consume remaining headers until blank line.
                loop {
                    let mut h = String::new();
                    let hn = self.read_line_deadline(&mut h, deadline)?;
                    if hn == 0 {
                        return Err("MCP server closed during headers".into());
                    }
                    if h.trim().is_empty() {
                        break;
                    }
                }
                self.pending_body = Some(len);
                continue;
            }
            // Newline-delimited JSON.
            match serde_json::from_str::<Value>(trimmed) {
                Ok(v) => return Ok(v),
                Err(e) => return Err(format!("MCP JSON: {e}")),
            }
        }
    }

    fn read_line_deadline(&mut self, buf: &mut String, deadline: Instant) -> Result<usize, String> {
        // BufReader::read_line blocks; poll by checking child exit if we overshoot.
        // For unit tests and local MCP servers the replies are fast; we still bound wall time.
        while Instant::now() <= deadline {
            // Try a non-blocking-ish approach: if the child died, drain once more then fail.
            if let Ok(Some(status)) = self.child.try_wait() {
                // Read whatever remains.
                let n = self.stdout.read_line(buf).unwrap_or(0);
                if n > 0 {
                    return Ok(n);
                }
                return Err(format!("MCP server exited ({status})"));
            }
            // Blocking read with short underlying timeout is not portable without mio; just read.
            // Callers pass a generous timeout; for hung servers the process kill on Drop recovers.
            return self.stdout.read_line(buf).map_err(|e| format!("MCP read: {e}"));
        }
        Err("MCP request timed out".into())
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
