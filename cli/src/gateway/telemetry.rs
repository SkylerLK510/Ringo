//! Activation telemetry for Ringo's frontier optimization and gateway orchestration layer.
//!
//! Records eligible operations, actual deterministic selections, gateway executions,
//! validator reuse, MCP mount status, actual MCP tool usage, confirmed context delivery,
//! delivered evidence with relevance scores, fallbacks, recovery calls, and complete token accounting.

use crate::context_policy::Price;
use crate::parse::Tokens;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// One digest-verified evidence slice delivered to a turn by the gateway orchestrator.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeliveredEvidence {
    pub evidence_id: String,
    pub path: String,
    pub digest: String,
    pub bytes: usize,
    pub truncated: bool,
    pub relevance_score: u32,
}

/// One actual MCP `tools/call` invocation observed by `ringo tools --mcp`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpToolUsage {
    pub op: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

/// Measured provider token consumption attached when a turn ends: the raw counts, and the input priced with the
/// session's per-adapter `Price` (`Session::price_of`), so a cache read is not counted as if it were fresh input.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenConsumption {
    pub input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
    /// Raw sum of the four counts above (a cache read counts as much as a fresh input token here).
    pub total: u64,
    /// Input in thousandths of one fresh input token: `input * 1000 + cache_read * read_permille +
    /// cache_write * write_permille`. Output is left out (`output` above): `Price` weighs only the input kinds.
    #[serde(default)]
    pub priced_input_permille: u64,
    /// The price that weighted `priced_input_permille` (thousandths of a fresh input token per token).
    #[serde(default)]
    pub read_permille: u64,
    #[serde(default)]
    pub write_permille: u64,
}

impl TokenConsumption {
    pub fn priced(t: Tokens, price: Price) -> Self {
        Self {
            input: t.input,
            cache_read: t.cache_read,
            cache_write: t.cache_write,
            output: t.output,
            total: t.total(),
            priced_input_permille: t
                .input
                .saturating_mul(1_000)
                .saturating_add(t.cache_read.saturating_mul(price.read_permille))
                .saturating_add(t.cache_write.saturating_mul(price.write_permille)),
            read_permille: price.read_permille,
            write_permille: price.write_permille,
        }
    }
}

/// Per-turn optimization and gateway activation telemetry.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct OptimizationTelemetry {
    pub adapter: String,
    pub mode: String,
    pub task_id: Option<String>,
    pub assignment_id: Option<String>,
    pub mcp_mounted: bool,
    pub mcp_mount_reason: String,
    pub mcp_tool_calls: Vec<McpToolUsage>,
    pub mcp_tool_call_count: usize,
    pub mcp_tool_success_count: usize,
    #[serde(default)]
    pub provider_activity_observed: bool,
    pub context_delivery_confirmed: bool,
    pub context_delivery_reason: String,
    pub eligible_operations: Vec<String>,
    pub selected_operations: Vec<String>,
    pub executed_operations: Vec<String>,
    pub validator_reused: bool,
    pub validator_digest: Option<String>,
    pub delivered_evidence: Vec<DeliveredEvidence>,
    pub delivered_bytes: usize,
    pub fallbacks: Vec<String>,
    pub recovery_calls: u32,
    pub tokens_complete: bool,
    pub tokens: Option<TokenConsumption>,
}

impl OptimizationTelemetry {
    pub fn new(adapter: &str, mode: &str, task_id: Option<String>) -> Self {
        Self {
            adapter: adapter.to_string(),
            mode: mode.to_string(),
            task_id,
            context_delivery_reason: "pending".into(),
            ..Self::default()
        }
    }

    pub fn set_mcp_status(&mut self, mounted: bool, reason: impl Into<String>) {
        self.mcp_mounted = mounted;
        self.mcp_mount_reason = reason.into();
    }

    pub fn observe_provider_activity(&mut self, reason: impl Into<String>) {
        self.provider_activity_observed = true;
        if !self.context_delivery_confirmed {
            self.context_delivery_reason = reason.into();
        }
    }

    pub fn confirm_context_delivery(&mut self, reason: impl Into<String>) {
        self.provider_activity_observed = true;
        self.context_delivery_confirmed = true;
        self.context_delivery_reason = reason.into();
    }

    pub fn mark_context_unconfirmed(&mut self, reason: impl Into<String>) {
        if !self.context_delivery_confirmed {
            self.context_delivery_reason = reason.into();
        }
    }

    pub fn record_tokens(&mut self, tokens: Tokens, complete: bool, price: Price) {
        self.tokens_complete = complete;
        self.tokens = Some(TokenConsumption::priced(tokens, price));
    }

    /// Fold actual MCP tool calls recorded by `ringo tools --mcp` into `<job_dir>/mcp-usage.jsonl`.
    pub fn fold_mcp_usage(&mut self, job_dir: &Path) {
        let path = job_dir.join("mcp-usage.jsonl");
        let Ok(raw) = std::fs::read_to_string(path) else {
            return;
        };
        let mut calls = Vec::new();
        for line in raw.lines() {
            if let Ok(entry) = serde_json::from_str::<McpToolUsage>(line.trim()) {
                calls.push(entry);
            }
        }
        self.mcp_tool_call_count = calls.len();
        self.mcp_tool_success_count = calls.iter().filter(|c| c.ok).count();
        self.mcp_tool_calls = calls;
    }

    /// Persist `optimization-telemetry.json` into the job's private directory.
    pub fn write_to_job_dir(&self, dir: &Path) -> std::io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self).unwrap_or_default();
        std::fs::write(dir.join("optimization-telemetry.json"), bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telemetry_serializes_all_required_activation_fields() {
        let mut t = OptimizationTelemetry::new("claude", "read", Some("task-1".into()));
        t.assignment_id = Some("asgn-1".into());
        t.set_mcp_status(true, "staged_task_turn");
        t.confirm_context_delivery("assignment_acknowledged");
        t.eligible_operations = vec!["select_read".into(), "batch_read".into(), "validator_reuse".into()];
        t.selected_operations = vec!["select_read(task_read)".into()];
        t.executed_operations = vec!["select_read(task_read)".into()];
        t.validator_reused = true;
        t.validator_digest = Some("sha256:abc".into());
        t.delivered_evidence.push(DeliveredEvidence {
            evidence_id: "ev-1".into(),
            path: "src/lib.rs".into(),
            digest: "sha256:def".into(),
            bytes: 128,
            truncated: false,
            relevance_score: 9,
        });
        t.delivered_bytes = 128;
        t.recovery_calls = 1;
        t.record_tokens(
            Tokens {
                input: 100,
                cache_read: 500,
                cache_write: 50,
                output: 40,
            },
            true,
            Price::CLAUDE,
        );
        let val = serde_json::to_value(&t).unwrap();
        assert_eq!(val["mcp_mounted"], true);
        assert_eq!(val["context_delivery_confirmed"], true);
        assert_eq!(val["context_delivery_reason"], "assignment_acknowledged");
        assert_eq!(val["validator_reused"], true);
        assert_eq!(val["delivered_evidence"][0]["evidence_id"], "ev-1");
        assert_eq!(val["delivered_evidence"][0]["relevance_score"], 9);
        assert_eq!(val["tokens_complete"], true);
        assert_eq!(val["tokens"]["total"], 690);
        // 100 fresh + 500 reads at 0.05 + 50 one-hour writes at 2.0 = 225 fresh-input equivalents.
        assert_eq!(val["tokens"]["priced_input_permille"], 225_000);
        assert_eq!(val["tokens"]["read_permille"], 50);
        assert_eq!(val["tokens"]["write_permille"], 2_000);
    }

    #[test]
    fn priced_input_does_not_count_a_cache_read_as_fresh_input() {
        let cached = Tokens {
            input: 0,
            cache_read: 10_000,
            cache_write: 0,
            output: 0,
        };
        let fresh = Tokens {
            input: 2_000,
            cache_read: 0,
            cache_write: 0,
            output: 0,
        };
        // More raw tokens, yet cheaper: the raw total alone would rank these the wrong way round.
        let (a, b) = (
            TokenConsumption::priced(cached, Price::CODEX),
            TokenConsumption::priced(fresh, Price::CODEX),
        );
        assert!(a.total > b.total);
        assert!(a.priced_input_permille < b.priced_input_permille);
        assert_eq!((a.priced_input_permille, b.priced_input_permille), (500_000, 2_000_000));
    }
}
