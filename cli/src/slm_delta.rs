//! Opt-in: a small local model picks, out of an agent's reply, the sentences that record a decision or a failed
//! approach, for the session's `StateLedger`. It is given the reply alone and only its word-for-word quotes are kept,
//! as things the agent said that nobody checked. It can never add, change or remove one of the owner's rules.

use crate::local_agent::{LocalEndpoint, http_post_json_within};
use crate::state_ledger::StateLedger;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, SyncSender, channel, sync_channel};
use std::time::Duration;

/// How much of a reply the model is sent, from its start.
const REPLY_BYTES: usize = 12_000;
const MIN_QUOTE_NON_WS_CHARS: usize = 8;
const MAX_QUOTE_BYTES: usize = 300;
/// How many quotes of one reply are kept.
const QUOTES: usize = 20;
/// Replies that may wait for the one worker; one past them is skipped.
const WAITING: usize = 4;
const DEADLINE: Duration = Duration::from_secs(60);

#[derive(Deserialize)]
struct Quotes {
    quotes: Vec<String>,
}

/// The one worker thread. Nothing waits for it: it ends with the shell.
pub struct Extractor {
    replies: SyncSender<(u32, String)>,
    failures: Receiver<String>,
}

impl Extractor {
    /// `None` unless `RINGO_SLM_DELTA_MODEL` names a model. The endpoint (`RINGO_SLM_DELTA_ENDPOINT`, else the local
    /// Ollama's) follows the local worker's rule: this computer only, unless `RINGO_LOCAL_ALLOW_REMOTE=1`.
    pub fn from_env(session_dir: &Path) -> Result<Option<Self>, String> {
        Self::from_settings(session_dir, |name| std::env::var(name).ok())
    }

    fn from_settings(session_dir: &Path, var: impl Fn(&str) -> Option<String>) -> Result<Option<Self>, String> {
        let set = |name| var(name).filter(|v| !v.trim().is_empty());
        let Some(model) = set("RINGO_SLM_DELTA_MODEL") else {
            return Ok(None);
        };
        let endpoint = match set("RINGO_SLM_DELTA_ENDPOINT") {
            Some(raw) => LocalEndpoint::parse(&raw).map_err(|e| format!("RINGO_SLM_DELTA_ENDPOINT: {e}"))?,
            None => LocalEndpoint::default_ollama(),
        };
        Self::start(session_dir.to_path_buf(), model.trim().to_string(), endpoint, DEADLINE).map(Some)
    }

    /// `deadline` bounds each call to the model.
    pub fn start(
        session_dir: PathBuf,
        model: String,
        endpoint: LocalEndpoint,
        deadline: Duration,
    ) -> Result<Self, String> {
        let (replies, waiting) = sync_channel::<(u32, String)>(WAITING);
        let (failed, failures) = channel();
        std::thread::Builder::new()
            .name("ringo-slm-delta".into())
            .spawn(move || {
                for (turn, reply) in waiting {
                    if let Err(why) = extract(&session_dir, &model, &endpoint, deadline, turn, &reply) {
                        let _ = failed.send(format!("turn #{turn}: {why}"));
                    }
                }
            })
            .map_err(|e| format!("cannot start the local model's worker: {e}"))?;
        Ok(Self { replies, failures })
    }

    /// Queues a reply, as much of it as the model is sent, without waiting.
    pub fn submit(&self, turn: u32, mut reply: String) -> Result<(), String> {
        let mut end = reply.len().min(REPLY_BYTES);
        while !reply.is_char_boundary(end) {
            end -= 1;
        }
        reply.truncate(end);
        self.replies
            .try_send((turn, reply))
            .map_err(|_| format!("turn #{turn}: skipped, the local model is still busy with earlier replies"))
    }

    /// The next failure not yet told.
    pub fn failure(&self) -> Option<String> {
        self.failures.try_recv().ok()
    }
}

fn request(model: &str, reply: &str) -> Value {
    json!({
        "model": model,
        "temperature": 0.0,
        "stream": false,
        "response_format": {
            "type": "json_schema",
            "json_schema": {
                "name": "ringo_agent_quotes",
                "strict": true,
                "schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["quotes"],
                    "properties": {"quotes": {"type": "array", "items": {"type": "string"}}}
                }
            }
        },
        "messages": [
            {
                "role": "system",
                "content": "Copy, word for word, each sentence of this coding agent's reply that records a decision it made or an approach that failed. One line each, no rewording. Return {\"quotes\": []} if there is none."
            },
            {"role": "user", "content": reply}
        ]
    })
}

fn parse_quotes(response: &Value) -> Result<Vec<String>, String> {
    let content = response["choices"][0]["message"]["content"]
        .as_str()
        .ok_or("the local model's response has no choices[0].message.content")?
        .trim();
    // some local servers wrap the JSON in a code fence
    let content = content
        .strip_prefix("```json")
        .or_else(|| content.strip_prefix("```"))
        .map_or(content, |c| c.strip_suffix("```").unwrap_or(c));
    serde_json::from_str::<Quotes>(content.trim())
        .map(|q| q.quotes)
        .map_err(|e| format!("the local model did not answer with the asked JSON: {e}"))
}

fn extract(
    session_dir: &Path,
    model: &str,
    endpoint: &LocalEndpoint,
    deadline: Duration,
    turn: u32,
    reply: &str,
) -> Result<(), String> {
    let response = http_post_json_within(endpoint, &request(model, reply), deadline)?;
    record(session_dir, turn, reply, &parse_quotes(&response)?)
}

/// Keeps each quote that is one line of the reply, exactly; says how many were not.
fn record(session_dir: &Path, turn: u32, reply: &str, quotes: &[String]) -> Result<(), String> {
    let mut kept: Vec<&str> = Vec::new();
    let mut dropped = 0;
    for quote in quotes.iter().map(|q| q.trim()) {
        if quote.chars().filter(|c| !c.is_whitespace()).count() < MIN_QUOTE_NON_WS_CHARS
            || quote.len() > MAX_QUOTE_BYTES
            || quote.contains('\n')
            || !reply.contains(quote)
            || kept.len() == QUOTES
        {
            dropped += 1;
        } else if !kept.contains(&quote) {
            kept.push(quote);
        }
    }
    if !kept.is_empty() {
        StateLedger::load(session_dir)
            .record_agent_statements(turn, &kept)
            .map_err(|e| format!("cannot write the state ledger: {e}"))?;
    }
    match dropped {
        0 => Ok(()),
        n => Err(format!(
            "{n} quote(s) dropped: too short, too long, not in the reply word for word, or past the first {QUOTES}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ringo-slm-delta-{tag}-{}", crate::task::request_id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn only_exact_quotes_of_the_reply_are_kept_and_no_owner_rule_changes() {
        let dir = temp_dir("record");
        let mut ledger = StateLedger::load(&dir);
        ledger
            .record_user_turn(1, "Always use SQLite for local dev cache.")
            .unwrap();
        let reply = "Switched to a bounded LRU cache.\nNever touch Cargo.lock.";
        let quotes = [
            "Switched to a bounded LRU cache.",
            "Never touch Cargo.lock.",
            "switched to a bounded lru cache.",
            "Migrated the database to Postgres.",
            "cache.\nNever touch",
            "LRU",
        ]
        .map(String::from);
        let why = record(&dir, 2, reply, &quotes).unwrap_err();
        assert!(why.starts_with("4 quote(s) dropped"), "{why}");
        let ledger = StateLedger::load(&dir);
        assert_eq!(
            ledger.agent_statements(),
            [
                ("Switched to a bounded LRU cache.".to_string(), 2),
                ("Never touch Cargo.lock.".to_string(), 2)
            ]
        );
        assert_eq!(ledger.active_constraints().len(), 1);
        assert!(ledger.superseded_constraints().is_empty());
        assert!(ledger.refuted_hypotheses().is_empty());
        let brief = ledger.render_epoch_brief(0, 0, None, false).xml;
        assert!(
            brief.contains("<agent_statements note=\"said by the agent, not checked\">"),
            "{brief}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_reply_adds_a_bounded_number_of_quotes() {
        let dir = temp_dir("many");
        let reply: String = (0..50).map(|i| format!("Decision number {i:02}.\n")).collect();
        let quotes: Vec<String> = reply.lines().chain(reply.lines()).map(String::from).collect();
        let why = record(&dir, 1, &reply, &quotes).unwrap_err();
        assert!(why.starts_with("80 quote(s) dropped"), "{why}");
        assert_eq!(StateLedger::load(&dir).agent_statements().len(), QUOTES);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A server that takes connections and never answers.
    fn silent() -> (std::net::TcpListener, LocalEndpoint) {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = LocalEndpoint::parse(&server.local_addr().unwrap().to_string()).unwrap();
        (server, endpoint)
    }

    #[test]
    fn a_call_ends_at_its_deadline_and_says_why() {
        let (_server, endpoint) = silent();
        let dir = temp_dir("late");
        let extractor = Extractor::start(dir.clone(), "m".into(), endpoint, Duration::from_millis(100)).unwrap();
        extractor.submit(3, "I chose a ring buffer.".into()).unwrap();
        let why = extractor.failures.recv_timeout(Duration::from_secs(20)).unwrap();
        assert!(why.starts_with("turn #3: ") && why.contains("time limit"), "{why}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn replies_past_the_queue_are_refused_and_closing_does_not_wait_for_the_model() {
        let (_server, endpoint) = silent();
        let dir = temp_dir("full");
        let extractor = Extractor::start(dir.clone(), "m".into(), endpoint, Duration::from_secs(600)).unwrap();
        let refused = (0..WAITING as u32 + 2)
            .filter(|&turn| extractor.submit(turn, "a reply".into()).is_err())
            .count();
        assert!((1..=2).contains(&refused), "{refused}");
        let closing = std::time::Instant::now();
        drop(extractor);
        assert!(closing.elapsed() < Duration::from_secs(5));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn it_is_off_without_a_model_and_an_endpoint_elsewhere_is_refused() {
        let dir = temp_dir("settings");
        assert!(Extractor::from_settings(&dir, |_| None).unwrap().is_none());
        let with = |endpoint: &'static str| {
            move |name: &str| match name {
                "RINGO_SLM_DELTA_MODEL" => Some("m".to_string()),
                _ => Some(endpoint.to_string()),
            }
        };
        assert!(Extractor::from_settings(&dir, with("127.0.0.1:1")).unwrap().is_some());
        for bad in ["http://models.example.com:80", "https://127.0.0.1"] {
            let why = Extractor::from_settings(&dir, with(bad)).err().unwrap();
            assert!(why.starts_with("RINGO_SLM_DELTA_ENDPOINT: "), "{why}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_request_holds_the_reply_alone_and_a_fenced_answer_parses() {
        let req = request("local-test-slm", "I chose a ring buffer.");
        assert_eq!(req["messages"][1]["content"], "I chose a ring buffer.");
        assert_eq!(req["messages"].as_array().unwrap().len(), 2);
        let answer = |content: &str| json!({"choices": [{"message": {"content": content}}]});
        assert_eq!(
            parse_quotes(&answer("```json\n{\"quotes\": [\"a\"]}\n```")).unwrap(),
            ["a"]
        );
        assert!(parse_quotes(&answer("none")).is_err());
        assert!(parse_quotes(&json!({"choices": []})).is_err());
    }
}
