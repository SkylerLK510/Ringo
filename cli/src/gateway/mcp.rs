//! Stdio JSON-RPC 2.0 MCP server for Ringo's read-only gateway (`ringo tools --mcp`).
//!
//! Exposes `select_read` and `batch_read` directly to provider CLIs (Claude Code and Codex) on
//! staged `/task` turns so models invoke Ringo's deterministic routing, validator reuse, and
//! batched evidence reads natively without mutating the workspace or weakening read-only sandboxes.

use crate::gateway::{GATEWAY_PROTOCOL, Gateway, selection};
use serde_json::{Value, json};
use std::io::{BufRead, Write};

/// Serves MCP JSON-RPC 2.0 requests line-by-line over `input` and `output` backed by `gateway`.
/// Read-only by construction: every `tools/call` routes through `Gateway::dispatch`.
pub fn serve_mcp(gateway: &Gateway, input: impl BufRead, mut output: impl Write) -> std::io::Result<()> {
    let mut seq: u64 = 0;
    for line in input.lines() {
        let Ok(msg) = serde_json::from_str::<Value>(&line?) else {
            continue;
        };
        let Some(id) = msg.get("id").cloned() else {
            continue; // notification: no response
        };
        let result = match msg["method"].as_str().unwrap_or("") {
            "initialize" => Ok(json!({
                "protocolVersion": msg["params"]["protocolVersion"].as_str().unwrap_or("2024-11-05"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "ringo_tools", "version": env!("CARGO_PKG_VERSION")}
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(tools_list()),
            "tools/call" => {
                seq += 1;
                Ok(handle_tool_call(gateway, &msg["params"], seq))
            }
            other => Err(json!({"code": -32601, "message": format!("no method {other}")})),
        };
        let reply = match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
        };
        writeln!(output, "{reply}")?;
        output.flush()?;
    }
    Ok(())
}

/// Compact MCP tool catalog for `ringo_tools` (minimal schema footprint to preserve cached prefixes).
pub fn tools_list() -> Value {
    json!({
        "tools": [
            {
                "name": selection::OP,
                "description": "Read-only deterministic router for Ringo task state, bounded evidence slices, and evidence search with validator reuse.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "task_id": {"type": "string"},
                        "if_none_match": {"type": "string"},
                        "include_validator": {"type": "boolean"},
                        "evidence_id": {"type": "string"},
                        "query": {"type": "string"},
                        "max_bytes": {"type": "integer", "minimum": 1},
                        "max_matches": {"type": "integer", "minimum": 1},
                        "compact_excerpts": {"type": "boolean"}
                    }
                }
            },
            {
                "name": "batch_read",
                "description": "Execute multiple read-only task_read, evidence_read, evidence_search, or select_read steps in one round-trip with deduplicated excerpts.",
                "inputSchema": {
                    "type": "object",
                    "required": ["steps"],
                    "properties": {
                        "steps": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "required": ["tool"],
                                "properties": {
                                    "tool": {"type": "string", "enum": ["task_read", "evidence_read", "evidence_search", "select_read"]},
                                    "params": {"type": "object"}
                                }
                            }
                        }
                    }
                }
            }
        ]
    })
}

fn handle_tool_call(gateway: &Gateway, params: &Value, seq: u64) -> Value {
    let name = params["name"].as_str().unwrap_or("");
    let arguments = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
    if !matches!(name, "select_read" | "batch_read") {
        return json!({
            "content": [{"type": "text", "text": format!("unsupported ringo_tools operation: {name}")}],
            "isError": true
        });
    }
    let request = json!({
        "protocol": GATEWAY_PROTOCOL,
        "request_id": format!("mcp-{seq}"),
        "op": name,
        "params": arguments
    });
    let response = gateway.dispatch(&request);
    let ok = response.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let text = serde_json::to_string(&response).unwrap_or_else(|e| format!("{{\"ok\":false,\"error\":\"{e}\"}}"));
    json!({
        "content": [{"type": "text", "text": text}],
        "isError": !ok
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::{RepositoryBinding, TaskStore};
    use std::io::Cursor;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TestDir(PathBuf);
    impl TestDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("ringo-mcp-test-{}-{}-{n}", tag, std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_gateway() -> (TestDir, Gateway, String) {
        let dir = TestDir::new("gw");
        let repo = dir.0.join("repo");
        let state = dir.0.join("state");
        std::fs::create_dir_all(&repo).unwrap();
        let binding = RepositoryBinding {
            path: std::fs::canonicalize(&repo).unwrap(),
            git: false,
        };
        let store = TaskStore::new(&state, binding.path.clone(), binding.git).unwrap();
        let task = store
            .create("req-mcp-1", "Expose read-only select_read and batch_read over MCP")
            .unwrap();
        let gateway = Gateway::new(&state, &binding).unwrap();
        (dir, gateway, task.id)
    }

    #[test]
    fn mcp_initialize_list_and_select_read_with_validator_reuse() {
        let (_dir, gateway, task_id) = temp_gateway();
        let reqs = [
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05"}}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
                "name": "select_read",
                "arguments": {"task_id": task_id, "include_validator": true}
            }}),
        ];
        let input = reqs.iter().map(|r| format!("{r}\n")).collect::<String>();
        let mut out = Vec::new();
        serve_mcp(&gateway, Cursor::new(input), &mut out).unwrap();
        let replies: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(replies.len(), 3);
        assert_eq!(replies[0]["result"]["serverInfo"]["name"], "ringo_tools");
        let tools = replies[1]["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["name"], "select_read");
        assert_eq!(tools[1]["name"], "batch_read");
        assert_eq!(replies[2]["result"]["isError"], false);
        let payload: Value =
            serde_json::from_str(replies[2]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload["ok"], true);
        let validator = payload["result"]["validator"].as_str().expect("validator returned");

        // Second call via batch_read + select_read with if_none_match hits unchanged validator reuse.
        let req2 = json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {
            "name": "batch_read",
            "arguments": {"steps": [{"tool": "select_read", "params": {"task_id": task_id, "if_none_match": validator}}]}
        }});
        let mut out2 = Vec::new();
        serve_mcp(&gateway, Cursor::new(format!("{req2}\n")), &mut out2).unwrap();
        let reply2: Value = serde_json::from_str(String::from_utf8(out2).unwrap().trim()).unwrap();
        assert_eq!(reply2["result"]["isError"], false);
        let batch_payload: Value =
            serde_json::from_str(reply2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(batch_payload["ok"], true);
        assert_eq!(batch_payload["result"]["results"][0]["status"], "ok");
        assert_eq!(batch_payload["result"]["results"][0]["result"]["unchanged"], true);
    }
}
