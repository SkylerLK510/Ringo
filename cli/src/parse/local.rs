//! Parser for Ringo's native `Adapter::Local` (`ringo local-worker`) JSONL stream.

use super::{Note, Parser, Tokens, s, u};
use serde_json::Value;

impl Parser {
    pub(super) fn local(&mut self, event: &Value) -> Vec<Note> {
        let kind = s(event, "type");
        let mut notes = Vec::new();
        match kind {
            "session" => {
                let id = s(event, "id");
                if !id.is_empty() {
                    notes.push(Note::Session(id.to_string()));
                }
            }
            "model" => {
                let model = s(event, "model");
                if !model.is_empty() {
                    notes.push(Note::Model(model.to_string()));
                }
                let window = u(event, "window");
                if window > 0 {
                    notes.push(Note::Window(window));
                }
            }
            // before an edit or a command it asks as Claude Code does
            "control_request" => return self.claude(event),
            "activity" => {
                let text = s(event, "text");
                if !text.is_empty() {
                    notes.push(Note::Activity {
                        node: None,
                        text: text.to_string(),
                    });
                }
            }
            "call" => {
                notes.push(Note::Call);
                if event["usage_known"].as_bool() == Some(false) {
                    notes.push(Note::Uncounted);
                }
                let input = u(event, "input_tokens");
                let cached = u(event, "cached_tokens");
                let total_in = input.saturating_add(cached);
                if total_in > 0 {
                    notes.push(Note::CallInput(total_in));
                    notes.push(Note::Context(total_in));
                }
            }
            "step" => {
                let text = s(event, "text");
                if !text.is_empty() {
                    notes.push(Note::Step(text.to_string()));
                }
            }
            "read" => {
                let path = s(event, "path");
                if !path.is_empty() {
                    notes.push(Note::Read(path.to_string()));
                }
            }
            "touched" => {
                let path = s(event, "path");
                if !path.is_empty() {
                    notes.push(Note::Touched(path.to_string()));
                }
            }
            "ran" => {
                notes.push(Note::Ran);
            }
            "partial" => {
                let text = s(event, "text");
                if !text.is_empty() {
                    notes.push(Note::Partial(text.to_string()));
                }
            }
            "reply" => {
                let text = s(event, "text");
                self.reply = text.to_string();
                notes.push(Note::Reply(self.reply.clone()));
            }
            "done" => {
                self.completed += 1;
                let tokens = Tokens {
                    input: u(event, "input_tokens"),
                    cache_write: u(event, "cache_write"),
                    cache_read: u(event, "cache_read"),
                    output: u(event, "output_tokens"),
                };
                if tokens.total() > 0 || event["usage_known"].as_bool() == Some(true) {
                    notes.push(Note::Tokens(tokens));
                }
                let ctx = u(event, "context");
                if ctx > 0 {
                    notes.push(Note::Context(ctx));
                }
            }
            "error" => {
                let msg = s(event, "message");
                return self.fail(if msg.is_empty() {
                    "local model worker failed".into()
                } else {
                    msg.to_string()
                });
            }
            "route" => {
                let route = s(event, "route");
                let reason = s(event, "reason");
                if !route.is_empty() {
                    let msg = if reason.is_empty() {
                        format!("local route: {route}")
                    } else {
                        format!("local route: {route} ({reason})")
                    };
                    notes.push(Note::Log(msg));
                }
            }
            "inference" => {
                let route = s(event, "route");
                let calls = u(event, "calls");
                let leaked = event["protocol_leakage"].as_bool().unwrap_or(false);
                if !route.is_empty() || calls > 0 {
                    let leak = if leaked { ", protocol_leakage=true" } else { "" };
                    notes.push(Note::Log(format!(
                        "local inference: route={route}, calls={calls}{leak}"
                    )));
                }
            }
            _ => {}
        }
        notes
    }
}
