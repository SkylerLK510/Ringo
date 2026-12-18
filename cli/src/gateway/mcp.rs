//! Stdio JSON-RPC 2.0 MCP server for Ringo's read-only gateway (`ringo tools --mcp`).
//!
//! Exposes `select_read` and `batch_read` directly to provider CLIs (Claude Code and Codex) on
//! staged `/task` turns so models invoke Ringo's deterministic routing, validator reuse, and
//! batched evidence reads natively without mutating the workspace or weakening read-only sandboxes.
//!
//! When launched with `--task` / `--assignment`, every `select_read` and `batch_read` call is
//! strictly bound to the authorized task/assignment scope (preventing cross-task reads), and
//! actual MCP tool invocations are appended to `--usage-log` for per-turn activation telemetry.

use crate::gateway::telemetry::McpToolUsage;
use crate::gateway::{GATEWAY_PROTOCOL, Gateway, selection};
use serde_json::{Value, json};
use std::fs::OpenOptions;
use std::io::{BufRead, Write};
use std::path::PathBuf;

/// Authorization binding and telemetry sink for one `ringo tools --mcp` server process.
#[derive(Clone, Debug, Default)]
pub struct McpBinding {
    pub task_id: Option<String>,
    pub assignment_id: Option<String>,
    pub usage_log: Option<PathBuf>,
}

/// Serves unbound MCP JSON-RPC 2.0 requests line-by-line over `input` and `output`.
pub fn serve_mcp(gateway: &Gateway, input: impl BufRead, output: impl Write) -> std::io::Result<()> {
    serve_mcp_bound(gateway, &McpBinding::default(), input, output)
}

/// Serves task/assignment-bound MCP JSON-RPC 2.0 requests over `input` and `output`.
/// Read-only by construction: every `tools/call` is scope-checked and routed through `Gateway::dispatch`.
pub fn serve_mcp_bound(
    gateway: &Gateway,
    binding: &McpBinding,
    input: impl BufRead,
    mut output: impl Write,
) -> std::io::Result<()> {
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
                Ok(handle_tool_call(gateway, binding, &msg["params"], seq))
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
                        "task_revision": {"type": "integer", "minimum": 0},
                        "assignment_id": {"type": "string"},
                        "if_none_match": {"type": "string"},
                        "include_validator": {"type": "boolean"},
                        "evidence_id": {"type": "string"},
                        "offset": {"type": "integer", "minimum": 0},
                        "cursor": {"type": "string"},
                        "max_bytes": {"type": "integer", "minimum": 1},
                        "pattern": {"type": "string"},
                        "mode": {"type": "string", "enum": ["literal", "regex"]},
                        "ignore_case": {"type": "boolean"},
                        "match": {"type": "string", "enum": ["first", "diagnostic", "all"]}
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

fn bind_params_object(
    op: &str,
    obj: &mut serde_json::Map<String, Value>,
    binding: &McpBinding,
) -> Result<(), (&'static str, String)> {
    if let Some(bound_task) = &binding.task_id {
        match obj.get("task_id") {
            Some(Value::String(requested)) if requested != bound_task => {
                return Err((
                    "unauthorized_task_scope",
                    format!("ringo_tools is bound to task '{bound_task}'; access to '{requested}' is refused"),
                ));
            }
            Some(Value::String(_)) => {}
            Some(_) => {
                return Err((
                    "unauthorized_task_scope",
                    format!("ringo_tools is bound to task '{bound_task}'; task_id must be a string"),
                ));
            }
            None => {
                obj.insert("task_id".into(), Value::String(bound_task.clone()));
            }
        }
    }
    if let Some(bound_asgn) = &binding.assignment_id {
        match obj.get("assignment_id") {
            Some(Value::String(requested)) if requested != bound_asgn => {
                return Err((
                    "unauthorized_assignment_scope",
                    format!("ringo_tools is bound to assignment '{bound_asgn}'; access to '{requested}' is refused"),
                ));
            }
            Some(Value::String(_)) => {}
            Some(_) => {
                return Err((
                    "unauthorized_assignment_scope",
                    format!("ringo_tools is bound to assignment '{bound_asgn}'; assignment_id must be a string"),
                ));
            }
            None => {}
        }
        // Preserve and inject assignment_id for evidence_read / evidence_search (and select_read routed to them)
        // so Gateway::verified_snapshot enforces the assignment's exact allowed_evidence grant.
        let is_evidence_op = matches!(op, "evidence_read" | "evidence_search")
            || (op == selection::OP
                && (obj.contains_key("pattern")
                    || obj.contains_key("offset")
                    || obj.contains_key("cursor")
                    || obj.contains_key("evidence_id")));
        if is_evidence_op {
            obj.insert("assignment_id".into(), Value::String(bound_asgn.clone()));
        } else {
            obj.remove("assignment_id");
        }
    }
    Ok(())
}

fn enforce_binding(op: &str, arguments: &mut Value, binding: &McpBinding) -> Result<(), (&'static str, String)> {
    if binding.task_id.is_none() && binding.assignment_id.is_none() {
        return Ok(());
    }
    match op {
        "select_read" => {
            let obj = arguments
                .as_object_mut()
                .ok_or_else(|| ("invalid_request", "select_read arguments must be an object".into()))?;
            bind_params_object(op, obj, binding)
        }
        "batch_read" => {
            if let Some(steps) = arguments.get_mut("steps").and_then(Value::as_array_mut) {
                for step in steps {
                    if let Some(step_obj) = step.as_object_mut() {
                        let step_op = step_obj.get("tool").and_then(Value::as_str).unwrap_or("").to_string();
                        let params = step_obj.entry("params").or_insert_with(|| json!({}));
                        let params = params
                            .as_object_mut()
                            .ok_or_else(|| ("invalid_request", "batch read step params must be an object".into()))?;
                        bind_params_object(&step_op, params, binding)?;
                    }
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn log_usage(binding: &McpBinding, op: &str, ok: bool, error_code: Option<String>) {
    let Some(path) = &binding.usage_log else {
        return;
    };
    let entry = McpToolUsage {
        op: op.to_string(),
        ok,
        error_code,
    };
    if let Ok(line) = serde_json::to_string(&entry)
        && let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path)
    {
        let _ = writeln!(file, "{line}");
    }
}

fn handle_tool_call(gateway: &Gateway, binding: &McpBinding, params: &Value, seq: u64) -> Value {
    let name = params["name"].as_str().unwrap_or("");
    let mut arguments = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
    if !matches!(name, "select_read" | "batch_read") {
        log_usage(binding, name, false, Some("unsupported_operation".into()));
        return json!({
            "content": [{"type": "text", "text": format!("unsupported ringo_tools operation: {name}")}],
            "isError": true
        });
    }
    if let Err((code, message)) = enforce_binding(name, &mut arguments, binding) {
        log_usage(binding, name, false, Some(code.into()));
        let err_payload = json!({"ok": false, "error": {"code": code, "message": message}});
        return json!({
            "content": [{"type": "text", "text": err_payload.to_string()}],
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
    let err_code = if ok {
        None
    } else {
        response["error"]["code"].as_str().map(str::to_string)
    };
    log_usage(binding, name, ok, err_code);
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

    fn temp_gateway() -> (TestDir, Gateway, String, String) {
        let dir = TestDir::new("gw");
        let repo = dir.0.join("repo");
        let state = dir.0.join("state");
        std::fs::create_dir_all(&repo).unwrap();
        let binding = RepositoryBinding {
            path: std::fs::canonicalize(&repo).unwrap(),
            git: false,
        };
        let store = TaskStore::new(&state, binding.path.clone(), binding.git).unwrap();
        let task1 = store
            .create("req-mcp-1", "Expose read-only select_read and batch_read over MCP")
            .unwrap();
        let task2 = store.create("req-mcp-2", "Separate unauthorized task").unwrap();
        let gateway = Gateway::new(&state, &binding).unwrap();
        (dir, gateway, task1.id, task2.id)
    }

    #[test]
    fn scope_binding_preserves_rejection_of_malformed_arguments() {
        let binding = McpBinding {
            task_id: Some("task".into()),
            ..Default::default()
        };
        assert_eq!(
            enforce_binding("select_read", &mut json!(null), &binding)
                .unwrap_err()
                .0,
            "invalid_request"
        );
        assert_eq!(
            enforce_binding(
                "batch_read",
                &mut json!({"steps": [{"tool": "task_read", "params": null}]}),
                &binding,
            )
            .unwrap_err()
            .0,
            "invalid_request"
        );
    }

    #[test]
    fn mcp_initialize_list_and_select_read_with_validator_reuse() {
        let (_dir, gateway, task_id, _other) = temp_gateway();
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

    #[test]
    fn mcp_bound_enforces_task_and_assignment_scope_and_logs_usage() {
        let (dir, gateway, task1, task2) = temp_gateway();
        let usage_log = dir.0.join("mcp-usage.jsonl");
        let binding = McpBinding {
            task_id: Some(task1.clone()),
            assignment_id: Some("asgn-42".into()),
            usage_log: Some(usage_log.clone()),
        };
        let reqs = [
            // 1. Omitted task_id defaults to bound task1 -> succeeds.
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
                "name": "select_read",
                "arguments": {"include_validator": true}
            }}),
            // 2. Different task_id -> refused with unauthorized_task_scope.
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
                "name": "select_read",
                "arguments": {"task_id": task2}
            }}),
            // 3. Different task_id inside batch_read -> refused.
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
                "name": "batch_read",
                "arguments": {"steps": [{"tool": "task_read", "params": {"task_id": task2}}]}
            }}),
            // 4. Mismatched assignment_id -> refused with unauthorized_assignment_scope.
            json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {
                "name": "select_read",
                "arguments": {"task_id": task1, "assignment_id": "asgn-999"}
            }}),
        ];
        let input = reqs.iter().map(|r| format!("{r}\n")).collect::<String>();
        let mut out = Vec::new();
        serve_mcp_bound(&gateway, &binding, Cursor::new(input), &mut out).unwrap();
        let replies: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(replies[0]["result"]["isError"], false);
        assert_eq!(replies[1]["result"]["isError"], true);
        assert!(
            replies[1]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("unauthorized_task_scope")
        );
        assert_eq!(replies[2]["result"]["isError"], true);
        assert!(
            replies[2]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("unauthorized_task_scope")
        );
        assert_eq!(replies[3]["result"]["isError"], true);
        assert!(
            replies[3]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("unauthorized_assignment_scope")
        );

        let lines: Vec<McpToolUsage> = std::fs::read_to_string(&usage_log)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 4);
        assert!(lines[0].ok);
        assert_eq!(lines[1].error_code.as_deref(), Some("unauthorized_task_scope"));
        assert_eq!(lines[2].error_code.as_deref(), Some("unauthorized_task_scope"));
        assert_eq!(lines[3].error_code.as_deref(), Some("unauthorized_assignment_scope"));
    }
}
