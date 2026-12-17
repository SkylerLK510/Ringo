//! Host-side deterministic gateway orchestrator for staged `/task` turns.
//!
//! Automatically runs read-only `select_read` (with `include_validator` / `if_none_match`
//! validator reuse) and relevance-ranked batched `evidence_read` pre-delivery via
//! `Gateway::dispatch` before launching provider CLIs. Guarantees that read-only Claude,
//! Codex, and Antigravity (`agy`) sessions benefit from authorized gateway operations
//! without weakening sandbox permissions or spending any extra model calls.

use crate::gateway::telemetry::{DeliveredEvidence, OptimizationTelemetry};
use crate::gateway::{GATEWAY_PROTOCOL, Gateway};
use crate::task::{RepositoryBinding, Task};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;

/// Maximum evidence items pre-delivered per turn by the host orchestrator.
const MAX_PRE_DELIVERED_ITEMS: usize = 3;
/// Per-item byte cap for pre-delivered evidence slices.
const MAX_ITEM_BYTES: usize = 2_048;
/// Aggregate byte cap for all pre-delivered evidence on a single turn.
const MAX_TOTAL_BYTES: usize = 6_144;

/// Output of host-side deterministic orchestration for one turn.
#[derive(Clone, Debug, Default)]
pub struct OrchestrationOutcome {
    pub telemetry: OptimizationTelemetry,
    pub updated_validator: Option<String>,
    pub evidence_block: Option<String>,
}

/// Whether host-side gateway orchestration is enabled (`RINGO_GATEWAY_ORCHESTRATOR=0` disables it).
pub fn enabled() -> bool {
    std::env::var("RINGO_GATEWAY_ORCHESTRATOR").ok().as_deref() != Some("0")
}

/// Extract normalized lowercase identifier/path tokens of length >= 3, excluding common stopwords.
fn tokenize(text: &str) -> BTreeSet<String> {
    const STOP: &[&str] = &[
        "the", "and", "for", "with", "that", "this", "from", "into", "check", "inspect", "read", "file", "files",
        "task", "code", "please", "what", "where", "when", "how", "why", "are", "was", "were", "have", "has",
    ];
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| s.len() >= 3 && !STOP.contains(&s.as_str()))
        .collect()
}

/// Score one ready evidence candidate against the current user prompt (3x weight) and task objective (1x weight).
fn relevance_score(item: &Value, prompt_tokens: &BTreeSet<String>, objective_tokens: &BTreeSet<String>) -> u32 {
    let mut haystack = String::new();
    for key in ["evidence_id", "path", "name", "title", "summary", "kind"] {
        if let Some(s) = item.get(key).and_then(Value::as_str) {
            haystack.push_str(s);
            haystack.push(' ');
        }
    }
    if let Some(origin) = item.get("origin") {
        for key in ["path", "label", "kind"] {
            if let Some(s) = origin.get(key).and_then(Value::as_str) {
                haystack.push_str(s);
                haystack.push(' ');
            }
        }
    }
    let hay_tokens = tokenize(&haystack);
    let hay_lower = haystack.to_ascii_lowercase();
    let mut score = 0u32;
    for tok in prompt_tokens {
        if hay_tokens.contains(tok) {
            score = score.saturating_add(3);
        } else if tok.len() >= 4 && hay_lower.contains(tok.as_str()) {
            score = score.saturating_add(2);
        }
    }
    for tok in objective_tokens {
        if hay_tokens.contains(tok) {
            score = score.saturating_add(1);
        }
    }
    score
}

/// Run deterministic read-only gateway orchestration for a staged task turn.
///
/// - Never mutates workspace or task state.
/// - Reuses `prior_validator` via `select_read` (`if_none_match` + `include_validator`).
/// - Ranks ready task evidence by relevance to `user_prompt` and `task.objective` instead
///   of blindly taking the first available items, then batches bounded `evidence_read` calls.
pub fn orchestrate_task_turn(
    state_root: &Path,
    binding: &RepositoryBinding,
    task: &Task,
    adapter_name: &str,
    mode_name: &str,
    user_prompt: &str,
    prior_validator: Option<&str>,
) -> OrchestrationOutcome {
    let mut telemetry = OptimizationTelemetry::new(adapter_name, mode_name, Some(task.id.clone()));
    telemetry.eligible_operations.push("select_read".into());
    telemetry.eligible_operations.push("validator_reuse".into());

    if !enabled() {
        telemetry.fallbacks.push("disabled_by_env".into());
        return OrchestrationOutcome {
            telemetry,
            updated_validator: prior_validator.map(str::to_string),
            evidence_block: None,
        };
    }

    let gateway = match Gateway::new(state_root, binding) {
        Ok(gw) => gw,
        Err(why) => {
            telemetry.fallbacks.push(format!("gateway_unavailable:{why}"));
            return OrchestrationOutcome {
                telemetry,
                updated_validator: prior_validator.map(str::to_string),
                evidence_block: None,
            };
        }
    };

    // 1. Deterministic select_read + validator reuse on task state.
    let mut select_params = json!({
        "task_id": task.id,
        "include_validator": true
    });
    if let Some(val) = prior_validator {
        select_params["if_none_match"] = json!(val);
    }
    telemetry.selected_operations.push("select_read(task_read)".into());
    let task_resp = gateway.dispatch(&json!({
        "protocol": GATEWAY_PROTOCOL,
        "request_id": format!("orch-task-{}", task.id),
        "op": "select_read",
        "params": select_params
    }));
    let mut updated_validator = prior_validator.map(str::to_string);
    let mut candidates: Vec<(String, u32)> = Vec::new();
    let prompt_tokens = tokenize(user_prompt);
    let objective_tokens = tokenize(&task.objective.text);

    if task_resp.get("ok").and_then(Value::as_bool) == Some(true) {
        telemetry.executed_operations.push("select_read(task_read)".into());
        if let Some(res) = task_resp.get("result") {
            if res.get("unchanged").and_then(Value::as_bool) == Some(true) {
                telemetry.validator_reused = true;
            }
            if let Some(v) = res.get("validator").and_then(Value::as_str) {
                updated_validator = Some(v.to_string());
                telemetry.validator_digest = Some(v.to_string());
            }
            // Collect ALL ready registered evidence items, then rank by relevance to the turn prompt + objective.
            for key in ["artifacts", "evidence"] {
                if let Some(items) = res.get(key).and_then(Value::as_array) {
                    for item in items {
                        let ready = item.get("status").and_then(Value::as_str) == Some("ready");
                        if ready
                            && let Some(ev_id) = item.get("evidence_id").and_then(Value::as_str)
                            && !candidates.iter().any(|(existing, _)| existing == ev_id)
                        {
                            let score = relevance_score(item, &prompt_tokens, &objective_tokens);
                            candidates.push((ev_id.to_string(), score));
                        }
                    }
                }
            }
        }
    } else {
        let code = task_resp["error"]["code"].as_str().unwrap_or("unknown");
        telemetry.fallbacks.push(format!("select_read_failed:{code}"));
    }

    // Sort descending by relevance_score, breaking ties deterministically by evidence_id.
    candidates.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    candidates.truncate(MAX_PRE_DELIVERED_ITEMS);

    if !candidates.is_empty() {
        telemetry.eligible_operations.push("batch_read".into());
        telemetry.eligible_operations.push("evidence_pre_delivery".into());
    }

    // 2. Deterministic batch_read for top relevance-ranked task evidence (read-only, digest-verified).
    let mut evidence_block = None;
    if !candidates.is_empty() {
        let steps: Vec<Value> = candidates
            .iter()
            .map(|(id, _)| {
                json!({
                    "tool": "evidence_read",
                    "params": {
                        "task_id": task.id,
                        "evidence_id": id,
                        "max_bytes": MAX_ITEM_BYTES
                    }
                })
            })
            .collect();
        let batch_label = format!("batch_read({})", steps.len());
        telemetry.selected_operations.push(batch_label.clone());
        let batch_resp = gateway.dispatch(&json!({
            "protocol": GATEWAY_PROTOCOL,
            "request_id": format!("orch-ev-{}", task.id),
            "op": "batch_read",
            "params": {"steps": steps}
        }));
        if batch_resp.get("ok").and_then(Value::as_bool) == Some(true) {
            telemetry.executed_operations.push(batch_label);
            let mut rendered = String::new();
            let mut total_bytes = 0usize;
            if let Some(results) = batch_resp["result"]["results"].as_array() {
                for (idx, step) in results.iter().enumerate() {
                    let (ev_id, score) = candidates
                        .get(idx)
                        .map(|(id, s)| (id.as_str(), *s))
                        .unwrap_or(("unknown", 0));
                    if step.get("status").and_then(Value::as_str) != Some("ok") {
                        let code = step["error"]["code"].as_str().unwrap_or("skipped");
                        telemetry.fallbacks.push(format!("evidence_read:{ev_id}:{code}"));
                        continue;
                    }
                    let res = &step["result"];
                    let content = res.get("content").and_then(Value::as_str).unwrap_or("");
                    if content.is_empty() || total_bytes + content.len() > MAX_TOTAL_BYTES {
                        if !content.is_empty() {
                            telemetry.fallbacks.push(format!("evidence_budget_cap:{ev_id}"));
                        }
                        continue;
                    }
                    let path = res
                        .get("origin")
                        .and_then(|o| o.get("path"))
                        .and_then(Value::as_str)
                        .unwrap_or(ev_id);
                    let digest = res.get("digest").and_then(Value::as_str).unwrap_or("");
                    let truncated = res.get("truncated").and_then(Value::as_bool).unwrap_or(false);
                    total_bytes += content.len();
                    telemetry.delivered_evidence.push(DeliveredEvidence {
                        evidence_id: ev_id.to_string(),
                        path: path.to_string(),
                        digest: digest.to_string(),
                        bytes: content.len(),
                        truncated,
                        relevance_score: score,
                    });
                    rendered.push_str(&format!("--- evidence {ev_id} ({path}, digest {digest}) ---\n"));
                    rendered.push_str(content);
                    if !content.ends_with('\n') {
                        rendered.push('\n');
                    }
                }
            }
            if !rendered.is_empty() {
                telemetry.delivered_bytes = total_bytes;
                evidence_block = Some(format!(
                    "### Ringo gateway pre-delivered evidence (read-only, digest-verified)\n{rendered}"
                ));
            }
        } else {
            let code = batch_resp["error"]["code"].as_str().unwrap_or("unknown");
            telemetry.fallbacks.push(format!("batch_read_failed:{code}"));
        }
    }

    OrchestrationOutcome {
        telemetry,
        updated_validator,
        evidence_block,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::TaskStore;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TestDir(PathBuf);
    impl TestDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("ringo-orch-test-{}-{}-{n}", tag, std::process::id()));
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

    #[test]
    fn orchestrator_selects_and_reuses_validator_across_turns() {
        let dir = TestDir::new("val");
        let repo = dir.0.join("repo");
        let state = dir.0.join("state");
        std::fs::create_dir_all(&repo).unwrap();
        let binding = RepositoryBinding {
            path: std::fs::canonicalize(&repo).unwrap(),
            git: false,
        };
        let store = TaskStore::new(&state, binding.path.clone(), binding.git).unwrap();
        let task = store.create("req-orch-1", "Reuse validator across turns").unwrap();

        // Turn 1: no prior validator -> executes select_read, returns validator.
        let out1 = orchestrate_task_turn(&state, &binding, &task, "agy", "read", "inspect billing", None);
        assert!(out1.telemetry.eligible_operations.contains(&"select_read".to_string()));
        assert!(
            out1.telemetry
                .executed_operations
                .contains(&"select_read(task_read)".to_string())
        );
        assert!(!out1.telemetry.validator_reused);
        let v1 = out1.updated_validator.expect("validator from turn 1");

        // Turn 2: passes prior validator -> validator_reused = true.
        let out2 = orchestrate_task_turn(&state, &binding, &task, "agy", "read", "inspect billing", Some(&v1));
        assert!(out2.telemetry.validator_reused);
        assert_eq!(out2.updated_validator.as_deref(), Some(v1.as_str()));
        assert!(out2.telemetry.fallbacks.is_empty());
    }

    #[test]
    fn relevance_scoring_ranks_prompt_matching_evidence_ahead_of_first_available() {
        let prompt_tokens = tokenize("debug invoice tax_rate calculation in pricing.py");
        let objective_tokens = tokenize("fix billing defects");
        let items = [
            json!({"evidence_id": "ev-01", "path": "docs/readme.md", "status": "ready"}),
            json!({"evidence_id": "ev-02", "path": "src/auth.rs", "status": "ready"}),
            json!({"evidence_id": "ev-03", "path": "src/ui.rs", "status": "ready"}),
            json!({"evidence_id": "ev-04", "path": "src/pricing.py", "summary": "invoice tax_rate", "status": "ready"}),
            json!({"evidence_id": "ev-05", "path": "tests/test_billing.py", "summary": "billing", "status": "ready"}),
        ];
        let mut ranked: Vec<(String, u32)> = items
            .iter()
            .map(|it| {
                (
                    it["evidence_id"].as_str().unwrap().to_string(),
                    relevance_score(it, &prompt_tokens, &objective_tokens),
                )
            })
            .collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        assert_eq!(ranked[0].0, "ev-04");
        assert!(ranked[0].1 > ranked[1].1);
        assert_eq!(ranked[1].0, "ev-05");
        assert!(ranked[1].1 > 0);
    }
}
