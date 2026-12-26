//! Ringo pipeline trace.jsonl event parser.

use super::{NULL, Note, Parser, Tokens, s, u};
use serde_json::Value;

impl Parser {
    /// One Ringo trace record: a call starting, or a finished (paid) attempt with its usage.
    pub(super) fn trace(&mut self, e: &Value) -> Vec<Note> {
        let step = s(e, "step");
        match s(e, "status") {
            "started" | "reserved" => vec![Note::Activity {
                node: None,
                text: format!("{step}: calling {}", s(e, "backend")),
            }],
            status @ ("ok" | "malformed" | "error") => {
                let usage = e.get("usage").unwrap_or(&NULL);
                if usage.get("input").is_none() && usage.get("output").is_none() {
                    // the call reported no counts (Ringo's own record leaves them out): unknown, not zero
                    return vec![
                        Note::Call,
                        Note::Uncounted,
                        Note::Log(format!("{step}: {status}, tokens not reported")),
                    ];
                }
                let tokens = Tokens {
                    input: u(usage, "input"),
                    cache_write: u(usage, "cache_write"),
                    cache_read: u(usage, "cache_read"),
                    output: u(usage, "output"),
                };
                let mut notes = vec![
                    Note::Call,
                    Note::Tokens(tokens),
                    Note::Log(format!("{step}: {status}, {} tokens", tokens.total())),
                ];
                // on the plan the price is only what the call would have cost, so it is kept for a call that bills a key
                if s(e, "backend").split('@').next() == Some("claude-api") {
                    notes.push(match usage.get("cost_usd").and_then(Value::as_f64) {
                        Some(cost) => Note::CostUsd(cost),
                        None => Note::Uncounted,
                    });
                }
                notes
            }
            _ => Vec::new(),
        }
    }
}
