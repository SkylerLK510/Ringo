//! Codex: `~/.codex/sessions/YYYY/MM/DD/rollout-TIME-ID.jsonl`.
use crate::{Conversation, Entry, Ran, Usage, number, str_of, values};
use serde_json::Value;
use std::io::BufRead;
use std::path::PathBuf;

/// The id and the folder of a conversation; `None` for a subagent's.
pub(crate) fn about(head: impl BufRead) -> Option<(String, PathBuf)> {
    let first = values(head).next().filter(|v| str_of(v, "type") == "session_meta")?;
    let about = first.get("payload")?;
    let subagent = str_of(about, "thread_source") == "subagent" || about.pointer("/source/subagent").is_some();
    let (id, folder) = (str_of(about, "id"), str_of(about, "cwd"));
    (!subagent && !id.is_empty() && !folder.is_empty()).then(|| (id.into(), folder.into()))
}

pub(crate) fn read(lines: &mut dyn Iterator<Item = Value>) -> Conversation {
    let mut all = Conversation::default();
    for line in lines.filter(|l| str_of(l, "type") == "event_msg") {
        let Some(event) = line.get("payload") else { continue };
        match str_of(event, "type") {
            "item_completed" => all.entries.extend(event.get("item").and_then(entry)),
            // counted since the start of the conversation, so the last one is the sum
            "token_count" => {
                if let Some(total) = event.pointer("/info/total_token_usage") {
                    let (read, write) = (
                        number(total, "cached_input_tokens"),
                        number(total, "cache_write_input_tokens"),
                    );
                    all.usage = Usage {
                        input: number(total, "input_tokens").saturating_sub(read.saturating_add(write)),
                        cache_write: write,
                        cache_read: read,
                        output: number(total, "output_tokens"),
                    };
                }
            }
            _ => {}
        }
    }
    all
}

fn entry(item: &Value) -> Option<Entry> {
    let said = || {
        let parts = item.get("content").and_then(Value::as_array).into_iter().flatten();
        let texts: Vec<&str> = parts.filter_map(|p| p.get("text").and_then(Value::as_str)).collect();
        Some(texts.join("\n")).filter(|t| !t.trim().is_empty())
    };
    match str_of(item, "type") {
        "UserMessage" => said().map(Entry::Owner),
        "AgentMessage" => said().map(Entry::Agent),
        "CommandExecution" => {
            let words: Vec<&str> = match item.get("command") {
                Some(Value::Array(words)) => words.iter().filter_map(Value::as_str).collect(),
                Some(Value::String(one)) => vec![one],
                _ => Vec::new(),
            };
            // `zsh -lc SCRIPT`: the script is what was run
            let command = match words.as_slice() {
                [_, option, script] if option.starts_with('-') && option.ends_with('c') => script.to_string(),
                words => words.join(" "),
            };
            let how = match (item.get("exit_code").and_then(Value::as_i64), str_of(item, "status")) {
                (Some(0), _) | (None, "" | "completed") => String::new(),
                (Some(code), _) => format!(" · exit {code}"),
                (None, known @ ("failed" | "declined")) => format!(" · {known}"),
                // not what the file says: this is shown as it is
                (None, _) => " · not finished".into(),
            };
            Some(Entry::Command(Ran {
                command,
                how,
                output: str_of(item, "aggregated_output").into(),
            }))
        }
        _ => None,
    }
}
