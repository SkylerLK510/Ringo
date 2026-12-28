//! Agy stream-json event parser and per-adapter state.

use super::{FAILED, NULL, Note, Parser, ReasoningScope, STARTED, Tokens, base_name, s, short, u};
use crate::limits;
use serde_json::Value;

#[derive(Default)]
pub(super) struct AgyState {
    /// agy's model calls' counts so far (`step_update` usage): the running turn's own total, told live.
    pub(super) total: Tokens,
}

/// agy's usage, a model call's or a turn's. `input_tokens` is the uncached input alone, and `cache_read_tokens` comes
/// on top of it: in real agy logs (24 turns, 2026-11-14) one call read 5,518 cached tokens against 5,488 input, and
/// `total_tokens` is always input + output, cache reads left out. Thinking is part of `output_tokens`.
fn agy_tokens(usage: &Value) -> Tokens {
    Tokens {
        input: u(usage, "input_tokens"),
        cache_read: u(usage, "cache_read_tokens"),
        cache_write: 0,
        output: u(usage, "output_tokens"),
    }
}

impl Parser {
    /// agy 1.4.11 stream-json: `init`, `step_update` per model step or tool (ACTIVE, then DONE or ERROR; text arrives
    /// as `text_delta`, a model call's own count as `usage`), and one `result` with the reply and the whole turn's
    /// usage.
    pub(super) fn agy(&mut self, e: &Value) -> Vec<Note> {
        let mut notes = Vec::new();
        match s(e, "event") {
            "init" => notes.push(Note::Session(s(e, "conversation_id").to_string())),
            "step_update" => {
                let step = e.get("step_update").unwrap_or(&NULL);
                let (state, tool) = (s(step, "state"), s(step, "tool_name"));
                let params = step.pointer("/tool_info/parameters").unwrap_or(&NULL);
                let target = ["Path", "TargetFile", "AbsolutePath", "CommandLine", "Query", "Url"]
                    .iter()
                    .map(|k| s(params, k))
                    .find(|v| !v.is_empty())
                    .unwrap_or("");
                match (s(step, "step_type"), state) {
                    ("tool", "ACTIVE") => {
                        let shown = if params.get("CommandLine").is_some() {
                            target
                        } else {
                            base_name(target)
                        };
                        let text = format!("{tool} {}", short(shown, 70));
                        notes.push(Note::Activity {
                            node: None,
                            text: text.clone(),
                        });
                        notes.push(Note::Step(format!("{STARTED}{text}")));
                        // only a path is a file: never a search, a URL or a command
                        let path = ["Path", "TargetFile", "AbsolutePath"]
                            .iter()
                            .map(|k| s(params, k))
                            .find(|v| !v.is_empty());
                        if let Some(path) = path {
                            match classify_tool(tool) {
                                ToolKind::Write => notes.push(Note::Touched(path.to_string())),
                                ToolKind::Read => notes.push(Note::Read(path.to_string())),
                                ToolKind::Other => {}
                            }
                        }
                    }
                    ("tool", "ERROR") => {
                        let why = step
                            .pointer("/tool_info/error/message")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        notes.push(Note::Step(format!("{FAILED}{tool} refused: {}", short(why, 160))));
                    }
                    ("agent_response", "ACTIVE") => {
                        notes.push(Note::Activity {
                            node: None,
                            text: "writing".into(),
                        });
                        if let Some(delta) = step.get("text_delta").and_then(Value::as_str).filter(|d| !d.is_empty()) {
                            notes.push(Note::Partial(delta.to_string()));
                        }
                    }
                    ("agent_response", "DONE") => {
                        if let Some(usage) = step.get("usage") {
                            let call = agy_tokens(usage);
                            self.agy.total.add(call);
                            notes.push(Note::Call);
                            notes.push(Note::Live(self.agy.total));
                            // How full the conversation is, as this call read and wrote it: what it read uncached and
                            // cached, and what it wrote. Without it agy's fill stayed 0, so no compaction setting ever
                            // started an agy conversation fresh (the 2026-12-08 pilot: its calls passed 150k).
                            if call.total() > 0 {
                                notes.push(Note::Context(call.total()));
                            }
                            if let Some(n) = usage.get("thinking_tokens").and_then(Value::as_u64) {
                                notes.push(Note::ReasoningReported {
                                    tokens: n,
                                    scope: ReasoningScope::Call,
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
            "result" => {
                self.completed += 1;
                let r = e.get("result").unwrap_or(&NULL);
                let usage = r.get("usage").unwrap_or(&NULL);
                if ["input_tokens", "output_tokens"]
                    .iter()
                    .all(|k| usage.get(k).and_then(Value::as_u64).is_some())
                {
                    notes.push(Note::Tokens(agy_tokens(usage)));
                } else {
                    notes.push(Note::Uncounted);
                }
                if let Some(n) = usage.get("thinking_tokens").and_then(Value::as_u64) {
                    notes.push(Note::ReasoningReported {
                        tokens: n,
                        scope: ReasoningScope::ResultTotal,
                    });
                }
                self.reply = s(r, "response").to_string();
                let denied: Vec<&str> = r
                    .get("denied_actions")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|d| s(d, "action"))
                    .collect();
                if s(r, "status") != "SUCCESS" {
                    let said = [s(r, "error"), self.reply.as_str()]
                        .into_iter()
                        .find(|t| !t.trim().is_empty())
                        .unwrap_or("");
                    let text = format!("{} {} {}", s(r, "status"), s(r, "error"), self.reply);
                    match limits::agy_limit(&text, self.clock.unix) {
                        Some(limit) => notes.extend(self.limit_hit(limit)),
                        None => {
                            let why = format!("agy ended with {}: {}", s(r, "status"), short(said, 200));
                            notes.extend(self.fail(why));
                        }
                    }
                } else if self.reply.trim().is_empty() && !denied.is_empty() {
                    notes.extend(self.fail(format!("agy stopped: it needed permission for {}", denied.join(", "))));
                } else {
                    notes.push(Note::Reply(self.reply.clone()));
                }
            }
            "error" => {
                return match limits::agy_limit(&e.to_string(), self.clock.unix) {
                    Some(limit) => self.limit_hit(limit),
                    None => self.fail(format!("agy: {}", short(&e.to_string(), 200))),
                };
            }
            other => {
                notes.push(Note::UnknownEvent(super::sanitize_event_type(other)));
            }
        }
        notes
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToolKind {
    Read,
    Write,
    Other,
}

fn classify_tool(tool: &str) -> ToolKind {
    match tool {
        "write_to_file"
        | "write_file"
        | "replace_file_content"
        | "multi_replace_file_content"
        | "edit_file"
        | "create_file"
        | "delete_file"
        | "rename_file"
        | "move_file" => ToolKind::Write,
        _ if tool.starts_with("view") || tool.starts_with("read") => ToolKind::Read,
        // listing or searching a folder reads no file whole
        _ => ToolKind::Other,
    }
}

#[cfg(test)]
mod agy_tool_kind_tests {
    use super::*;

    #[test]
    fn classify_tool_never_treats_read_or_unknown_file_tools_as_writes() {
        for read_tool in ["view_file", "read_file", "view_file_outline", "view_code_item"] {
            assert_eq!(classify_tool(read_tool), ToolKind::Read, "{read_tool}");
        }
        for write_tool in ["write_to_file", "replace_file_content", "edit_file", "delete_file"] {
            assert_eq!(classify_tool(write_tool), ToolKind::Write, "{write_tool}");
        }
        for other in [
            "custom_file_audit",
            "search_files",
            "list_files",
            "grep_search",
            "list_dir",
        ] {
            assert_eq!(classify_tool(other), ToolKind::Other, "{other}");
        }
    }
}
