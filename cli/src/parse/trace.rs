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
                text: match step {
                    // research's two calls
                    "gather" => "Searching the web for sources".into(),
                    "write" => "Writing the report from the quotes it found".into(),
                    _ => format!("{step}: calling {}", s(e, "backend")),
                },
            }],
            // between them research opens the pages itself
            "checking" => vec![Note::Activity {
                node: None,
                text: match u(e, "sources") {
                    1 => "Opening 1 source to check its quotes".into(),
                    n => format!("Opening {n} sources to check their quotes"),
                },
            }],
            status @ ("ok" | "malformed" | "error") => {
                let usage = e.get("usage").unwrap_or(&NULL);
                // on the plan the price is only what the call would have cost, so it is kept for a call that bills a key
                let billed = s(e, "backend").split('@').next() == Some("claude-api");
                let price = billed.then(|| match usage.get("cost_usd").and_then(Value::as_f64) {
                    Some(cost) => Note::CostUsd(cost),
                    None => Note::Uncounted,
                });
                let mut notes = vec![Note::Call];
                if usage.get("input").is_none() && usage.get("output").is_none() {
                    // the call reported no counts (Ringo's own record leaves them out): unknown, not zero
                    notes.push(Note::Uncounted);
                    notes.push(Note::Log(format!("{step}: {status}, tokens not reported")));
                } else {
                    let tokens = Tokens {
                        input: u(usage, "input"),
                        cache_write: u(usage, "cache_write"),
                        cache_read: u(usage, "cache_read"),
                        output: u(usage, "output"),
                    };
                    notes.push(Note::Tokens(tokens));
                    notes.push(Note::Log(format!("{step}: {status}, {} tokens", tokens.total())));
                }
                if !matches!(price, Some(Note::Uncounted)) || !notes.contains(&Note::Uncounted) {
                    notes.extend(price);
                }
                notes
            }
            _ => Vec::new(),
        }
    }
}
