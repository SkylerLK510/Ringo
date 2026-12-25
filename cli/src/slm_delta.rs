//! Out-of-band, proof-carrying semantic delta extractor backed by a user-configured local SLM.
//!
//! Runs asynchronously after a turn completes over *only that single turn* (owner prompt +
//! assistant reply), sending a strict JSON-Schema structured-output request (`temperature: 0.0`)
//! to any OpenAI-compatible local inference server (Ollama MLX, llama.cpp, vLLM, etc.).
//!
//! Design invariants (zero hardcoding, zero silent hallucination):
//! - **Opt-in by configuration**: Inactive unless `RINGO_SLM_DELTA_MODEL` is set to a non-empty
//!   model name. Endpoint defaults to `LocalEndpoint::default_ollama()` and can be overridden via
//!   `RINGO_SLM_DELTA_ENDPOINT` (loopback-only unless `RINGO_ALLOW_REMOTE_LOCAL_MODEL=1`).
//! - **Proof-carrying verification**: Every extracted delta MUST carry a `verbatim_quote` (at
//!   least 8 non-whitespace characters) that is deterministically verified in Rust as a normalized
//!   substring of the source turn before anything is written to `StateLedger`.
//! - **Guardrail G1 (Trust Boundary)**: `add_constraint` and `supersede` deltas are accepted ONLY
//!   when their `verbatim_quote` is verified inside the authenticated `owner_prompt`, never from
//!   assistant or tool output.
//! - **100% prefix-cache-safe**: Never mutates the active conversation prompt; verified deltas are
//!   appended atomically to `StateLedger` (`state_ledger.jsonl`) and surface only at compaction or
//!   handoff boundaries.

use crate::local_agent::{LocalEndpoint, http_post_json};
use crate::state_ledger::{ConstraintKind, LedgerEvent, StateLedger};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const DEFAULT_MAX_INPUT_BYTES: usize = 12_000;
const MIN_QUOTE_NON_WS_CHARS: usize = 8;

#[derive(Debug, Clone)]
pub struct SlmDeltaConfig {
    pub model: String,
    pub endpoint: LocalEndpoint,
    pub max_input_bytes: usize,
}

impl SlmDeltaConfig {
    /// Read configuration from environment variables. Returns `None` when `RINGO_SLM_DELTA_MODEL`
    /// is unset or empty so the extractor is strictly opt-in.
    pub fn from_env() -> Option<Self> {
        let model = std::env::var("RINGO_SLM_DELTA_MODEL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())?;
        let allow_remote = std::env::var("RINGO_ALLOW_REMOTE_LOCAL_MODEL")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "yes"));
        let endpoint = match std::env::var("RINGO_SLM_DELTA_ENDPOINT") {
            Ok(raw) if !raw.trim().is_empty() => {
                LocalEndpoint::parse_with_policy(raw.trim(), allow_remote).ok()?
            }
            _ => LocalEndpoint::default_ollama(),
        };
        let max_input_bytes = crate::compaction_hooks::env_positive_usize("RINGO_SLM_DELTA_MAX_INPUT_BYTES")
            .unwrap_or(DEFAULT_MAX_INPUT_BYTES);
        Some(Self {
            model,
            endpoint,
            max_input_bytes,
        })
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeltaKind {
    AddDecision,
    RejectHypothesis,
    AddConstraint,
    Supersede,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExtractedDelta {
    pub kind: DeltaKind,
    #[serde(default)]
    pub constraint_kind: Option<String>,
    pub summary: String,
    pub verbatim_quote: String,
    #[serde(default)]
    pub supersedes_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct DeltaBatch {
    #[serde(default)]
    pub deltas: Vec<ExtractedDelta>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApplyOutcome {
    pub applied: usize,
    pub rejected_ungrounded: usize,
    pub rejected_trust_boundary: usize,
    pub skipped_duplicate: usize,
}

/// Build the strict JSON-Schema OpenAI-compatible request payload for single-turn delta extraction.
pub fn build_extraction_request(
    config: &SlmDeltaConfig,
    turn_id: u32,
    owner_prompt: &str,
    assistant_reply: &str,
    active_constraint_ids: &[(String, String)],
) -> Value {
    let half = config.max_input_bytes / 2;
    let owner_slice = clip_utf8(owner_prompt, half);
    let reply_slice = clip_utf8(assistant_reply, config.max_input_bytes.saturating_sub(owner_slice.len()));

    let mut existing = String::new();
    if !active_constraint_ids.is_empty() {
        existing.push_str("Active constraints (id: text):\n");
        for (id, text) in active_constraint_ids {
            existing.push_str(&format!("- {id}: {text}\n"));
        }
        existing.push('\n');
    }

    let user_msg = format!(
        "{existing}Turn #{turn_id}\n\n[OWNER_PROMPT]\n{owner_slice}\n\n[ASSISTANT_REPLY]\n{reply_slice}"
    );

    let schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["deltas"],
        "properties": {
            "deltas": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["kind", "summary", "verbatim_quote"],
                    "properties": {
                        "kind": {
                            "type": "string",
                            "enum": ["add_decision", "reject_hypothesis", "add_constraint", "supersede"]
                        },
                        "constraint_kind": {
                            "type": ["string", "null"],
                            "enum": ["require", "forbid", "process", null]
                        },
                        "summary": { "type": "string" },
                        "verbatim_quote": { "type": "string" },
                        "supersedes_id": { "type": ["string", "null"] }
                    }
                }
            }
        }
    });

    json!({
        "model": config.model,
        "temperature": 0.0,
        "stream": false,
        "response_format": {
            "type": "json_schema",
            "json_schema": {
                "name": "ringo_turn_deltas",
                "strict": true,
                "schema": schema
            }
        },
        "messages": [
            {
                "role": "system",
                "content": "Extract only durable semantic deltas from this single turn: decisions made (add_decision), failed/rejected hypotheses (reject_hypothesis), explicit owner rules (add_constraint), or owner retractions of an active constraint id (supersede). Every delta MUST include an exact verbatim_quote copied directly from the turn. For add_constraint and supersede, verbatim_quote MUST come from [OWNER_PROMPT] only. Return {\"deltas\": []} if none apply."
            },
            {
                "role": "user",
                "content": user_msg
            }
        ]
    })
}

/// Call the configured local OpenAI-compatible server and parse the structured `DeltaBatch`.
pub fn extract_turn_deltas(
    config: &SlmDeltaConfig,
    turn_id: u32,
    owner_prompt: &str,
    assistant_reply: &str,
    active_constraint_ids: &[(String, String)],
) -> Result<DeltaBatch, String> {
    let req = build_extraction_request(config, turn_id, owner_prompt, assistant_reply, active_constraint_ids);
    let resp = http_post_json(&config.endpoint, &req)?;
    parse_extraction_response(&resp)
}

/// Parse an OpenAI-compatible `/v1/chat/completions` JSON response into `DeltaBatch`.
pub fn parse_extraction_response(resp: &Value) -> Result<DeltaBatch, String> {
    let content = resp
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .ok_or_else(|| "missing choices[0].message.content in local SLM response".to_string())?;
    let trimmed = content.trim();
    let json_slice = strip_code_fence(trimmed);
    serde_json::from_str::<DeltaBatch>(json_slice)
        .map_err(|e| format!("invalid DeltaBatch JSON from local SLM: {e}"))
}

/// Deterministically verify every extracted delta's verbatim quote and trust boundary, then
/// append only verified deltas to `StateLedger` under its blackboard lock.
pub fn verify_and_apply_deltas(
    session_dir: &Path,
    turn_id: u32,
    owner_prompt: &str,
    assistant_reply: &str,
    batch: &DeltaBatch,
) -> Result<ApplyOutcome, String> {
    let mut outcome = ApplyOutcome::default();
    if batch.deltas.is_empty() {
        return Ok(outcome);
    }

    let norm_owner = normalize_ws(owner_prompt);
    let norm_reply = normalize_ws(assistant_reply);
    let mut ledger = StateLedger::load(session_dir);
    let witness = format!("turn:{turn_id}");

    for delta in &batch.deltas {
        let summary = delta.summary.trim();
        let quote = delta.verbatim_quote.trim();
        if summary.is_empty() || quote.chars().filter(|c| !c.is_whitespace()).count() < MIN_QUOTE_NON_WS_CHARS {
            outcome.rejected_ungrounded += 1;
            continue;
        }
        let norm_quote = normalize_ws(quote);
        let in_owner = norm_owner.contains(&norm_quote);
        let in_reply = norm_reply.contains(&norm_quote);

        match delta.kind {
            DeltaKind::AddConstraint => {
                if !in_owner {
                    if in_reply {
                        outcome.rejected_trust_boundary += 1;
                    } else {
                        outcome.rejected_ungrounded += 1;
                    }
                    continue;
                }
                if ledger
                    .active_constraints()
                    .iter()
                    .any(|c| c.text.eq_ignore_ascii_case(summary))
                {
                    outcome.skipped_duplicate += 1;
                    continue;
                }
                let kind = parse_constraint_kind(delta.constraint_kind.as_deref());
                let id = format!(
                    "C{}",
                    ledger.active_constraints().len() + ledger.superseded_constraints().len() + 1
                );
                ledger
                    .append_event_locked(
                        session_dir,
                        LedgerEvent::AddConstraint {
                            id,
                            kind,
                            text: summary.to_string(),
                            turn: turn_id,
                        },
                    )
                    .map_err(|e| e.to_string())?;
                outcome.applied += 1;
            }
            DeltaKind::Supersede => {
                if !in_owner {
                    if in_reply {
                        outcome.rejected_trust_boundary += 1;
                    } else {
                        outcome.rejected_ungrounded += 1;
                    }
                    continue;
                }
                let Some(target_id) = delta.supersedes_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                    outcome.rejected_ungrounded += 1;
                    continue;
                };
                if !ledger.active_constraints().iter().any(|c| c.id == target_id) {
                    outcome.skipped_duplicate += 1;
                    continue;
                }
                ledger
                    .append_event_locked(
                        session_dir,
                        LedgerEvent::SupersedeConstraint {
                            id: target_id.to_string(),
                            by_turn: turn_id,
                            reason: summary.to_string(),
                        },
                    )
                    .map_err(|e| e.to_string())?;
                outcome.applied += 1;
            }
            DeltaKind::RejectHypothesis => {
                if !in_owner && !in_reply {
                    outcome.rejected_ungrounded += 1;
                    continue;
                }
                if ledger
                    .refuted_hypotheses()
                    .iter()
                    .any(|r| r.claim.eq_ignore_ascii_case(summary))
                {
                    outcome.skipped_duplicate += 1;
                    continue;
                }
                let id = format!("R{}", ledger.refuted_hypotheses().len() + 1);
                ledger
                    .append_event_locked(
                        session_dir,
                        LedgerEvent::AddRefuted {
                            id,
                            claim: summary.to_string(),
                            witness_ref: witness.clone(),
                            turn: turn_id,
                        },
                    )
                    .map_err(|e| e.to_string())?;
                outcome.applied += 1;
            }
            DeltaKind::AddDecision => {
                if !in_owner && !in_reply {
                    outcome.rejected_ungrounded += 1;
                    continue;
                }
                if ledger
                    .rollout_distillates()
                    .iter()
                    .any(|(t, _, _)| t.eq_ignore_ascii_case(summary))
                {
                    outcome.skipped_duplicate += 1;
                    continue;
                }
                ledger
                    .append_event_locked(
                        session_dir,
                        LedgerEvent::AddRolloutDistillate {
                            text: summary.to_string(),
                            witness_ref: witness.clone(),
                            turn: turn_id,
                        },
                    )
                    .map_err(|e| e.to_string())?;
                outcome.applied += 1;
            }
        }
    }

    Ok(outcome)
}

/// Spawn non-blocking out-of-band delta extraction on a background thread when configured.
/// Fails closed silently if the local model server is unavailable or returns invalid output.
pub fn spawn_turn_delta_extraction(
    session_dir: PathBuf,
    turn_id: u32,
    owner_prompt: String,
    assistant_reply: String,
) {
    let Some(config) = SlmDeltaConfig::from_env() else {
        return;
    };
    if owner_prompt.trim().is_empty() && assistant_reply.trim().is_empty() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name(format!("ringo-slm-delta-{turn_id}"))
        .spawn(move || {
            let active: Vec<(String, String)> = StateLedger::load(&session_dir)
                .active_constraints()
                .into_iter()
                .map(|c| (c.id.clone(), c.text.clone()))
                .collect();
            if let Ok(batch) = extract_turn_deltas(&config, turn_id, &owner_prompt, &assistant_reply, &active) {
                let _ = verify_and_apply_deltas(&session_dir, turn_id, &owner_prompt, &assistant_reply, &batch);
            }
        });
}

fn parse_constraint_kind(raw: Option<&str>) -> ConstraintKind {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("forbid") => ConstraintKind::Forbid,
        Some("process") => ConstraintKind::Process,
        _ => ConstraintKind::Require,
    }
}

fn normalize_ws(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn strip_code_fence(s: &str) -> &str {
    let stripped = s
        .strip_prefix("```json")
        .or_else(|| s.strip_prefix("```"))
        .unwrap_or(s);
    stripped.strip_suffix("```").unwrap_or(stripped).trim()
}

fn clip_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ringo-slm-delta-{tag}-{}",
            crate::task::request_id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn verifier_enforces_verbatim_grounding_and_g1_trust_boundary() {
        let dir = temp_dir("verify");
        let mut ledger = StateLedger::load(&dir);
        ledger
            .record_user_turn(1, "Always use SQLite for local dev cache.")
            .unwrap();

        let owner_prompt = "Actually switch local dev cache from SQLite to bounded LRU; keep HTTP timeouts <= 5s.";
        let assistant_reply = "Implemented bounded LRU cache. Tried gevent lock with redis-py pipeline and it deadlocked under load. Never touch Cargo.lock.";

        let batch = DeltaBatch {
            deltas: vec![
                // Valid G1-grounded supersession from owner prompt
                ExtractedDelta {
                    kind: DeltaKind::Supersede,
                    constraint_kind: None,
                    summary: "Replaced SQLite cache with bounded LRU".into(),
                    verbatim_quote: "switch local dev cache from SQLite to bounded LRU".into(),
                    supersedes_id: Some("C1".into()),
                },
                // Valid G1-grounded new constraint from owner prompt
                ExtractedDelta {
                    kind: DeltaKind::AddConstraint,
                    constraint_kind: Some("require".into()),
                    summary: "Keep HTTP timeouts <= 5s".into(),
                    verbatim_quote: "keep HTTP timeouts <= 5s".into(),
                    supersedes_id: None,
                },
                // INVALID G1 violation: assistant tried to inject a constraint not in owner_prompt
                ExtractedDelta {
                    kind: DeltaKind::AddConstraint,
                    constraint_kind: Some("forbid".into()),
                    summary: "Never touch Cargo.lock".into(),
                    verbatim_quote: "Never touch Cargo.lock".into(),
                    supersedes_id: None,
                },
                // Valid grounded rejected hypothesis from assistant reply
                ExtractedDelta {
                    kind: DeltaKind::RejectHypothesis,
                    constraint_kind: None,
                    summary: "gevent lock with redis-py pipeline deadlocks under load".into(),
                    verbatim_quote: "Tried gevent lock with redis-py pipeline and it deadlocked".into(),
                    supersedes_id: None,
                },
                // Valid grounded decision from assistant reply
                ExtractedDelta {
                    kind: DeltaKind::AddDecision,
                    constraint_kind: None,
                    summary: "Implemented bounded LRU cache".into(),
                    verbatim_quote: "Implemented bounded LRU cache".into(),
                    supersedes_id: None,
                },
                // INVALID ungrounded hallucination (quote does not appear anywhere)
                ExtractedDelta {
                    kind: DeltaKind::AddDecision,
                    constraint_kind: None,
                    summary: "Migrated database to Postgres".into(),
                    verbatim_quote: "Migrated database to Postgres 16".into(),
                    supersedes_id: None,
                },
            ],
        };

        let outcome = verify_and_apply_deltas(&dir, 2, owner_prompt, assistant_reply, &batch).unwrap();
        assert_eq!(outcome.applied, 4);
        assert_eq!(outcome.rejected_trust_boundary, 1);
        assert_eq!(outcome.rejected_ungrounded, 1);

        let reloaded = StateLedger::load(&dir);
        assert_eq!(reloaded.superseded_constraints().len(), 1);
        assert_eq!(reloaded.active_constraints().len(), 1);
        assert_eq!(reloaded.active_constraints()[0].text, "Keep HTTP timeouts <= 5s");
        assert_eq!(reloaded.refuted_hypotheses().len(), 1);
        assert_eq!(reloaded.refuted_hypotheses()[0].witness_ref, "turn:2");
        assert_eq!(reloaded.rollout_distillates().len(), 1);
        assert!(reloaded.rollout_distillates()[0].0.contains("bounded LRU"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn request_builder_and_response_parser_enforce_strict_json_schema_without_sockets() {
        let config = SlmDeltaConfig {
            model: "local-test-slm".into(),
            endpoint: LocalEndpoint::default_ollama(),
            max_input_bytes: 4096,
        };
        let req = build_extraction_request(
            &config,
            4,
            "Optimize the event queue.",
            "Benchmark showed mutex contention, so we switched to a lock-free ring buffer.",
            &[("C1".into(), "Keep memory bounded".into())],
        );
        assert_eq!(req["model"], "local-test-slm");
        assert_eq!(req["temperature"], 0.0);
        assert_eq!(req["response_format"]["type"], "json_schema");
        assert_eq!(req["response_format"]["json_schema"]["strict"], true);
        let user_content = req["messages"][1]["content"].as_str().unwrap();
        assert!(user_content.contains("C1: Keep memory bounded"));
        assert!(user_content.contains("[OWNER_PROMPT]"));
        assert!(user_content.contains("[ASSISTANT_REPLY]"));

        // Plain JSON response
        let resp = json!({
            "choices": [{
                "message": {
                    "content": serde_json::to_string(&json!({
                        "deltas": [{
                            "kind": "add_decision",
                            "summary": "Chose lock-free ring buffer",
                            "verbatim_quote": "switched to a lock-free ring buffer"
                        }]
                    })).unwrap()
                }
            }]
        });
        let batch = parse_extraction_response(&resp).unwrap();
        assert_eq!(batch.deltas.len(), 1);
        assert_eq!(batch.deltas[0].kind, DeltaKind::AddDecision);
        assert_eq!(batch.deltas[0].summary, "Chose lock-free ring buffer");

        // Code-fenced JSON response (some local servers wrap JSON in ```json ... ```)
        let fenced = json!({
            "choices": [{
                "message": {
                    "content": "```json\n{\"deltas\": []}\n```"
                }
            }]
        });
        assert!(parse_extraction_response(&fenced).unwrap().deltas.is_empty());

        // Malformed response fails cleanly
        assert!(parse_extraction_response(&json!({"choices": []})).is_err());
    }
}
