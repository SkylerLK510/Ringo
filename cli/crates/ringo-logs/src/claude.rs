//! Claude Code: `~/.claude/projects/FOLDER/ID.jsonl`, and the same messages in its `stream-json` output.
use crate::{Conversation, Entry, Ran, number, str_of, values};
use serde_json::Value;
use std::collections::HashMap;
use std::io::BufRead;
use std::path::{Path, PathBuf};

/// What Claude Code itself puts among the owner's messages.
const NOT_THE_OWNERS: &[&str] = &[
    "<artifact-content-authored-by-others",
    "<command-args>",
    "<command-message>",
    "<command-name>",
    "<local-command-caveat>",
    "<local-command-stderr>",
    "<local-command-stdout>",
    "<system-reminder>",
    "<task-notification>",
];

/// The id and the folder of a conversation. The file has the name of the id.
pub(crate) fn about(path: &Path, head: impl BufRead) -> Option<(String, PathBuf)> {
    let id = path.file_stem()?.to_str()?.to_string();
    let folder = values(head).find_map(|v| Some(PathBuf::from(v.get("cwd")?.as_str()?)))?;
    Some((id, folder))
}

/// Shell calls still without their result, by the id that the result names.
#[derive(Default)]
pub struct Calls(HashMap<String, String>);

impl Calls {
    /// The commands whose results a message brings, and the calls it makes kept for later. For a message of the
    /// `stream-json` output as for a saved one; whether it is a subagent's is the caller's to know.
    pub fn take(&mut self, message: &Value) -> Vec<Ran> {
        let kind = str_of(message, "type");
        let blocks = message.pointer("/message/content").and_then(Value::as_array);
        let mut out = Vec::new();
        for block in blocks.into_iter().flatten() {
            match (kind, str_of(block, "type")) {
                ("assistant", "tool_use") if matches!(str_of(block, "name"), "Bash" | "PowerShell") => {
                    let id = str_of(block, "id");
                    if !id.is_empty() {
                        let command = block.pointer("/input/command").and_then(Value::as_str).unwrap_or("");
                        self.0.insert(id.into(), command.into());
                    }
                }
                ("user", "tool_result") => {
                    let id = str_of(block, "tool_use_id");
                    let Some(command) = (!id.is_empty()).then(|| self.0.remove(id)).flatten() else {
                        continue;
                    };
                    let failed = block.get("is_error") == Some(&Value::Bool(true));
                    out.push(Ran {
                        command,
                        how: if failed { " · failed" } else { "" }.into(),
                        output: block.get("content").map(texts).unwrap_or_default(),
                    });
                }
                _ => {}
            }
        }
        out
    }
}

/// A text, or the texts of a list of blocks.
fn texts(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => {
            let texts: Vec<&str> = parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect();
            texts.join("\n")
        }
        _ => String::new(),
    }
}

pub(crate) fn read(lines: &mut dyn Iterator<Item = Value>) -> Conversation {
    let mut all = Conversation::default();
    let mut calls = Calls::default();
    // a message is saved in several lines, one a block, each with the usage of the whole
    let mut used: HashMap<String, Value> = HashMap::new();
    for line in lines {
        let is = |key: &str| line.get(key) == Some(&Value::Bool(true));
        // a summary after a compaction is told as the owner's words and is not theirs
        if is("isSidechain") || is("isMeta") || is("isCompactSummary") {
            continue;
        }
        let Some(message) = line.get("message") else { continue };
        let content = message.get("content").unwrap_or(&Value::Null);
        let blocks: Vec<&str> = match content {
            Value::String(text) => vec![text],
            Value::Array(parts) => parts
                .iter()
                .filter(|p| str_of(p, "type") == "text")
                .map(|p| str_of(p, "text"))
                .collect(),
            _ => Vec::new(),
        };
        match str_of(&line, "type") {
            "user" => {
                all.entries.extend(calls.take(&line).into_iter().map(Entry::Command));
                let own =
                    |t: &&str| !t.trim().is_empty() && !NOT_THE_OWNERS.iter().any(|n| t.trim_start().starts_with(n));
                let text = blocks.into_iter().filter(own).collect::<Vec<_>>().join("\n");
                if !text.is_empty() {
                    all.entries.push(Entry::Owner(text));
                }
            }
            "assistant" => {
                if let (id, Some(usage)) = (str_of(message, "id"), message.get("usage")) {
                    used.insert(id.into(), usage.clone());
                }
                let text = blocks.join("\n");
                if !text.trim().is_empty() {
                    all.entries.push(Entry::Agent(text));
                }
                calls.take(&line);
            }
            _ => {}
        }
    }
    let add = |sum: &mut u64, more: u64| *sum = sum.saturating_add(more);
    for usage in used.values() {
        add(&mut all.usage.input, number(usage, "input_tokens"));
        add(&mut all.usage.cache_write, number(usage, "cache_creation_input_tokens"));
        add(&mut all.usage.cache_read, number(usage, "cache_read_input_tokens"));
        add(&mut all.usage.output, number(usage, "output_tokens"));
    }
    all
}
