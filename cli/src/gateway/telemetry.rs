//! Activation telemetry for Ringo's frontier optimization and gateway orchestration layer.
//!
//! Records eligible operations, actual deterministic selections, gateway executions,
//! validator reuse, MCP mount status, delivered evidence, fallbacks, recovery calls,
//! and measured token consumption per turn.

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
}

/// Measured provider token consumption attached when a turn ends.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenConsumption {
    pub input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
    pub total: u64,
}

impl From<Tokens> for TokenConsumption {
    fn from(t: Tokens) -> Self {
        Self {
            input: t.input,
            cache_read: t.cache_read,
            cache_write: t.cache_write,
            output: t.output,
            total: t.total(),
        }
    }
}

/// Per-turn optimization and gateway activation telemetry.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct OptimizationTelemetry {
    pub adapter: String,
    pub mode: String,
    pub task_id: Option<String>,
    pub mcp_mounted: bool,
    pub mcp_mount_reason: String,
    pub eligible_operations: Vec<String>,
    pub selected_operations: Vec<String>,
    pub executed_operations: Vec<String>,
    pub validator_reused: bool,
    pub validator_digest: Option<String>,
    pub delivered_evidence: Vec<DeliveredEvidence>,
    pub delivered_bytes: usize,
    pub fallbacks: Vec<String>,
    pub recovery_calls: u32,
    pub tokens: Option<TokenConsumption>,
}

impl OptimizationTelemetry {
    pub fn new(adapter: &str, mode: &str, task_id: Option<String>) -> Self {
        Self {
            adapter: adapter.to_string(),
            mode: mode.to_string(),
            task_id,
            ..Self::default()
        }
    }

    pub fn set_mcp_status(&mut self, mounted: bool, reason: impl Into<String>) {
        self.mcp_mounted = mounted;
        self.mcp_mount_reason = reason.into();
    }

    pub fn record_tokens(&mut self, tokens: Tokens) {
        self.tokens = Some(TokenConsumption::from(tokens));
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
        t.set_mcp_status(true, "staged_task_turn");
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
        });
        t.delivered_bytes = 128;
        t.recovery_calls = 1;
        t.record_tokens(Tokens {
            input: 100,
            cache_read: 500,
            cache_write: 50,
            output: 40,
        });
        let val = serde_json::to_value(&t).unwrap();
        assert_eq!(val["mcp_mounted"], true);
        assert_eq!(val["validator_reused"], true);
        assert_eq!(val["delivered_evidence"][0]["evidence_id"], "ev-1");
        assert_eq!(val["recovery_calls"], 1);
        assert_eq!(val["tokens"]["total"], 690);
    }
}
