//! Structured thread lineage, subagent tracing, and per-agent conversation coverage.
//!
//! Every finished turn is recorded with a cross-restart `uid` (`e{epoch}-#{shell_id}`), its provider
//! `thread_id`, any `parent_thread_id` it split from (on compaction, `/handoff`, or lost-session retry),
//! its lane (`shared` vs `separate:<agent>`), subagent spans, touched/read files, and the reasoning
//! stretches the subscription CLI showed (duration, headlines, and a reasoning-token count when reported).
//!
//! This gives Ringo:
//! 1. Durable, inspectable thread traceability (`/trace` and `/context`).
//! 2. Per-agent counts of recorded turns, native-thread turns and pending peer turns.
//! 3. Structured metadata for compaction handoffs (`<thread_lineage>` and `<coverage_index>`) so
//!    omitted middle turns stay navigable without fragile prose parsing.

use crate::parse::short;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

pub const TRACE_FILE: &str = "trace.jsonl";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentTrace {
    pub id: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnTrace {
    /// Stable cross-restart identifier: `e{epoch}-#{shell_id}`.
    pub uid: String,
    pub epoch: u32,
    pub shell_id: usize,
    pub agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// `"shared"` or `"separate:<agent>"`.
    pub lane: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_thread_id: Option<String>,
    pub started_fresh: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub split_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asked_by: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handoff_from: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagents: Vec<SubagentTrace>,
    pub status: String,
    pub owner_intent: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files_read: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files_changed: Vec<String>,
    pub steps_total: usize,
    pub steps_failed: usize,
    pub tokens: u64,
    #[serde(default)]
    pub compacted_by_provider: bool,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub unknown_events: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_unknown_event: Option<String>,
    /// Reasoning stretches in order, including a short one the transcript skips. At most `MAX_TRACE_THOUGHTS`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thoughts: Vec<ThoughtTrace>,
    /// Stretches past the cap, so a reader can tell the list is not the whole turn.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub thoughts_omitted: u32,
    /// Reasoning tokens for this turn. Already inside `tokens` when the provider counts them in output.
    /// Absent when neither the CLI nor a per-block estimate reported a count. `Some(0)` is a real zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_source: Option<ReasoningSource>,
    /// SHA-256 of the turn's saved `change.patch`, when capture wrote one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_sha256: Option<String>,
}

/// How many reasoning stretches one turn trace keeps. The rest are counted in `thoughts_omitted`.
pub const MAX_TRACE_THOUGHTS: usize = 32;

/// One reasoning stretch, as the subscription CLI showed it. The summary is the headlines (or the last line),
/// the same text the transcript row uses, not the raw chain of thought.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThoughtTrace {
    pub duration_ms: u64,
    /// Tokens the block itself reported. Absent when the CLI showed a stretch but no count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    /// Empty when the CLI showed no reasoning text (Claude Code's print mode often does not).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
}

impl ThoughtTrace {
    pub fn from_thought(thought: &crate::parse::Thought) -> Self {
        Self {
            duration_ms: u64::try_from(thought.duration.as_millis()).unwrap_or(u64::MAX),
            tokens: (thought.tokens > 0).then_some(thought.tokens),
            summary: thought.summary.clone(),
        }
    }
}

/// Where `TurnTrace::reasoning_tokens` came from. An estimate is not a billed total.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningSource {
    /// Codex `reasoningOutputTokens` or agy `thinking_tokens` for this turn.
    Provider,
    /// Sum of per-block estimates (Claude `thinking_tokens` events) when the CLI reported no total.
    Estimate,
}

/// Provider count wins, including a reported zero. Otherwise a positive per-block estimate is labeled as such.
pub fn reasoning_account(provider: Option<u64>, thought_tokens: u64) -> (Option<u64>, Option<ReasoningSource>) {
    if let Some(n) = provider {
        (Some(n), Some(ReasoningSource::Provider))
    } else if thought_tokens > 0 {
        (Some(thought_tokens), Some(ReasoningSource::Estimate))
    } else {
        (None, None)
    }
}

fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadEdge {
    pub agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_thread: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_thread: Option<String>,
    pub at_turn_uid: String,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoverageSummary {
    pub agent: String,
    pub active_thread: Option<String>,
    pub thread_generations: usize,
    pub total_lane_turns: usize,
    pub live_thread_turns: usize,
    pub unheard_peer_turns: usize,
}

impl CoverageSummary {
    pub fn short_label(&self) -> String {
        let thread = self.active_thread.as_deref().map(short_thread_id).unwrap_or("fresh");
        let gens = if self.thread_generations > 1 {
            format!(" · {} recorded threads", self.thread_generations)
        } else {
            String::new()
        };
        let unheard = if self.unheard_peer_turns > 0 {
            format!(" · {} peer turns pending this shell", self.unheard_peer_turns)
        } else {
            String::new()
        };
        format!(
            "thread {thread}{gens} · {}/{} recorded lane turns on this thread{unheard}",
            self.live_thread_turns, self.total_lane_turns
        )
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TraceLog {
    pub epoch: u32,
    #[serde(default)]
    pub turns: Vec<TurnTrace>,
    #[serde(default)]
    pub edges: Vec<ThreadEdge>,
}

impl TraceLog {
    pub fn new() -> Self {
        Self {
            epoch: 1,
            turns: Vec::new(),
            edges: Vec::new(),
        }
    }

    /// Creates a new epoch carrying forward prior turns and thread edges across `/restart` or `--resume`.
    pub fn next_epoch(mut self) -> Self {
        self.epoch = self.epoch.saturating_add(1).max(1);
        self
    }

    pub fn turn_uid(&self, shell_id: usize) -> String {
        format!("e{}-#{shell_id}", self.epoch.max(1))
    }

    /// Upserts a turn trace in memory and appends it to the session journal.
    pub fn record_turn(&mut self, trace: TurnTrace, dir: &Path) -> io::Result<()> {
        let saved = append(dir, &trace);
        self.upsert_turn(trace);
        saved
    }

    fn upsert_turn(&mut self, trace: TurnTrace) {
        self.epoch = self.epoch.max(trace.epoch);
        if let Some(slot) = self.turns.iter_mut().rev().find(|t| t.uid == trace.uid) {
            *slot = trace;
        } else {
            self.turns.push(trace);
        }
    }

    pub fn record_split(&mut self, edge: ThreadEdge, dir: &Path) -> io::Result<()> {
        if self.edges.last() == Some(&edge) {
            return Ok(());
        }
        let saved = append(dir, &edge);
        self.edges.push(edge);
        saved
    }

    /// Replay the session journal over the kept snapshot, including entries written since the last snapshot.
    pub fn replay(&mut self, dir: &Path) {
        let Ok(text) = fs::read_to_string(dir.join(TRACE_FILE)) else {
            return;
        };
        for line in text.lines() {
            if let Ok(turn) = serde_json::from_str::<TurnTrace>(line) {
                self.upsert_turn(turn);
            } else if let Ok(edge) = serde_json::from_str::<ThreadEdge>(line) {
                if let Some(epoch) = edge
                    .at_turn_uid
                    .strip_prefix('e')
                    .and_then(|id| id.split_once('-'))
                    .and_then(|(epoch, _)| epoch.parse::<u32>().ok())
                {
                    self.epoch = self.epoch.max(epoch);
                }
                if !self.edges.contains(&edge) {
                    self.edges.push(edge);
                }
            }
        }
    }

    /// Returns all recorded turns belonging to `agent`'s lane (shared + own when `!separate`, own only when `separate`).
    pub fn lane_turns(&self, agent: &str, separate: bool) -> Vec<&TurnTrace> {
        self.turns
            .iter()
            .filter(|t| t.agent == agent || (!separate && t.lane == "shared"))
            .collect()
    }

    /// Computes structured conversation coverage for `agent`.
    pub fn coverage_for(
        &self,
        agent: &str,
        active_thread: Option<&str>,
        separate: bool,
        unheard_peer_turns: usize,
    ) -> CoverageSummary {
        let lane = self.lane_turns(agent, separate);
        let total_lane_turns = lane.len();
        let mut threads: BTreeSet<&str> = BTreeSet::new();
        let mut live_thread_turns = 0usize;
        for t in &lane {
            if t.agent == agent
                && let Some(tid) = t.thread_id.as_deref()
            {
                threads.insert(tid);
                if active_thread == Some(tid) {
                    live_thread_turns += 1;
                }
            }
        }
        if let Some(tid) = active_thread {
            threads.insert(tid);
        }
        let thread_generations = threads.len();
        CoverageSummary {
            agent: agent.to_string(),
            active_thread: active_thread.map(str::to_string),
            thread_generations,
            total_lane_turns,
            live_thread_turns,
            unheard_peer_turns,
        }
    }

    pub fn current_turn(&self, shell_id: usize) -> Option<&TurnTrace> {
        self.turns
            .iter()
            .rev()
            .take_while(|turn| turn.epoch == self.epoch)
            .find(|turn| turn.shell_id == shell_id)
    }

    /// Describe the source lane without implying all its turns fit in the handoff.
    pub fn render_lineage_header(&self, agent: &str, separate: bool, source_turns: usize) -> String {
        let mode = if separate { "separate" } else { "shared" };
        format!(
            "<thread_lineage epoch=\"{}\" lane=\"{mode}\" agent=\"{agent}\" source_turns=\"{source_turns}\" />",
            self.epoch.max(1)
        )
    }

    /// Formats a bounded 1-line-per-turn `<coverage_index>` for omitted turns so models never hit an opaque gap.
    pub fn render_coverage_index(&self, omitted_shell_ids: &[usize], budget_bytes: usize) -> String {
        if omitted_shell_ids.is_empty() || budget_bytes < 80 {
            return String::new();
        }
        let header = "<coverage_index note=\"omitted earlier turns; full details in record.md\">\n";
        let footer = "</coverage_index>\n";
        let mut out = String::from(header);
        let mut used = header.len() + footer.len();
        let mut shown = 0usize;
        for &id in omitted_shell_ids {
            let Some(t) = self.current_turn(id) else {
                continue;
            };
            let changed = if t.files_changed.is_empty() {
                String::new()
            } else {
                let sample: Vec<&str> = t.files_changed.iter().take(3).map(String::as_str).collect();
                let more = if t.files_changed.len() > 3 {
                    format!(" +{}", t.files_changed.len() - 3)
                } else {
                    String::new()
                };
                format!(" changed=[{}{more}]", sample.join(","))
            };
            let sub = if t.subagents.is_empty() {
                String::new()
            } else {
                format!(" subagents={}", t.subagents.len())
            };
            let line = format!(
                "  - {} ({}, {}): \"{}\"{changed}{sub}\n",
                t.uid,
                t.agent,
                t.status,
                short(&t.owner_intent, 100)
            );
            if used + line.len() > budget_bytes {
                break;
            }
            used += line.len();
            out.push_str(&line);
            shown += 1;
        }
        if shown == 0 {
            return String::new();
        }
        let remaining = omitted_shell_ids.len().saturating_sub(shown);
        if remaining > 0 {
            let more = format!("  ... ({remaining} more earlier turns in record.md)\n");
            if used + more.len() <= budget_bytes {
                out.push_str(&more);
            }
        }
        out.push_str(footer);
        out
    }

    /// Human-readable `/trace` output showing thread lineage, compaction splits, and per-agent coverage.
    /// Summarizes unrecognized vendor stream events observed across turns in this session, grouped by agent.
    /// Returns `(agent, total_unknown_events, first_unknown_event)` sorted by agent name.
    pub fn unknown_event_summary(&self) -> Vec<(String, u32, Option<String>)> {
        let mut by_agent: BTreeMap<String, (u32, Option<String>)> = BTreeMap::new();
        for turn in &self.turns {
            if turn.unknown_events == 0 {
                continue;
            }
            let entry = by_agent.entry(turn.agent.clone()).or_insert((0, None));
            entry.0 = entry.0.saturating_add(turn.unknown_events);
            if entry.1.is_none() {
                entry.1 = turn
                    .first_unknown_event
                    .as_deref()
                    .map(crate::parse::sanitize_event_type);
            }
        }
        by_agent
            .into_iter()
            .map(|(agent, (count, first))| (agent, count, first))
            .collect()
    }

    pub fn format_trace_view(
        &self,
        agents: &[&str],
        active_threads: &HashMap<&str, &str>,
        unheard_counts: &HashMap<&str, usize>,
        separate: bool,
    ) -> String {
        let mut lines = vec![format!(
            "  Thread trace & conversation coverage · epoch {} · lane {}",
            self.epoch.max(1),
            if separate { "separate" } else { "shared" }
        )];
        for &agent in agents {
            let active = active_threads.get(agent).copied();
            let unheard = unheard_counts.get(agent).copied().unwrap_or(0);
            let cov = self.coverage_for(agent, active, separate, unheard);
            lines.push(format!("    {:<8} {}", agent, cov.short_label()));
        }
        if !self.edges.is_empty() {
            lines.push("  Thread splits / handoffs:".into());
            for edge in self.edges.iter().rev().take(8).rev() {
                let from = edge.from_thread.as_deref().map(short_thread_id).unwrap_or("none");
                let to = edge.to_thread.as_deref().map(short_thread_id).unwrap_or("fresh");
                lines.push(format!(
                    "    {} · {} {} → {} ({})",
                    edge.at_turn_uid, edge.agent, from, to, edge.reason
                ));
            }
        }
        if self.turns.is_empty() {
            lines.push("  No completed turns recorded yet.".into());
        } else {
            lines.push(format!("  Recent turns ({} total across epochs):", self.turns.len()));
            for t in self.turns.iter().rev().take(12).rev() {
                let tid = t.thread_id.as_deref().map(short_thread_id).unwrap_or("—");
                let fresh = if t.started_fresh { " [fresh]" } else { "" };
                let subs = if t.subagents.is_empty() {
                    String::new()
                } else {
                    format!(" · {} sub", t.subagents.len())
                };
                let changed = if t.files_changed.is_empty() {
                    String::new()
                } else {
                    format!(
                        " · {} file{}",
                        t.files_changed.len(),
                        if t.files_changed.len() == 1 { "" } else { "s" }
                    )
                };
                lines.push(format!(
                    "    {} · {} ({tid}){fresh} · {}{subs}{changed}{} · \"{}\"",
                    t.uid,
                    t.agent,
                    t.status,
                    thought_note(t),
                    short(&t.owner_intent, 64)
                ));
            }
        }
        lines.join("\n")
    }
}

fn thought_note(t: &TurnTrace) -> String {
    let n = (t.thoughts.len() as u32).saturating_add(t.thoughts_omitted);
    let mut parts = Vec::new();
    if n > 0 {
        parts.push(format!("{n} thought{}", if n == 1 { "" } else { "s" }));
    }
    if let Some(tokens) = t.reasoning_tokens {
        let label = match t.reasoning_source {
            Some(ReasoningSource::Estimate) => format!("~{} est. reasoning", crate::parse::fmt_tokens(tokens)),
            _ => format!("{} reasoning", crate::parse::fmt_tokens(tokens)),
        };
        parts.push(label);
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" · {}", parts.join(" · "))
    }
}

pub const SPANS_FILE: &str = "spans.jsonl";

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpanKind {
    SessionManifest,
    DriftCheck,
    TurnStart,
    ModelCall,
    /// One reasoning stretch on a subscription turn. Its token fields, when present, are that stretch's
    /// estimate and are not added to the model-call totals.
    Thought,
    ToolCall,
    IngressFold,
    EvidenceHydrate,
    ConstraintMutate,
    ConstraintViolation,
    CompactionDecision,
    /// A `<ringo_epoch_brief>` sent with its SHA-256 fingerprint. Written as `epoch_brief_signed` so chains from
    /// before the rename still verify; it was never a signature.
    #[serde(rename = "epoch_brief_signed")]
    EpochBriefFingerprinted,
    Adjudication,
    TurnEnd,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdjudicationVerdict {
    Passed,
    Failed,
    Quarantined,
    Unverified,
}

/// Cryptographic runtime provenance pinned at session/turn start and checked for mid-session drift.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeProvenance {
    pub model_tag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter_sha256: Option<String>,
    pub system_prompt_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub num_ctx: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub active_flags: BTreeMap<String, String>,
}

/// Byte- and line-exact coordinates + content digest for an evidence read or Tier-0 fold.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceCoords {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_start: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_len: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_start: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_end: Option<usize>,
    pub slice_sha256: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub clamped: bool,
}

/// Optional rich telemetry attached to a causal trace span.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpanExtras {
    pub provenance: Option<RuntimeProvenance>,
    pub evidence_coords: Option<EvidenceCoords>,
    pub features_activated: Vec<String>,
    pub verdict: Option<AdjudicationVerdict>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpanTokens {
    pub input: u64,
    pub cache_read: u64,
    pub output: u64,
    pub context: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u64>,
    /// True on TurnEnd rollup spans so audit sums atomic ModelCall spans once and reconciles rollups.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_rollup: bool,
    /// Explicitly distinguishes missing/unreported provider usage (`Some(false)`) from a verified zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_known: Option<bool>,
}

/// One execution span in `<session_dir>/spans.jsonl`. Each span hashes its payload plus `prev_hash` into
/// `span_hash` (SHA-256), so an edited, dropped or reordered line shows up in `TraceChain::audit`. It is an integrity
/// check, not tamper-proofing: the hash has no key, so whoever can write the file can rebuild the chain, and lines
/// cut from the end leave a shorter chain that still verifies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceSpan {
    pub span_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<String>,
    pub turn_uid: String,
    pub timestamp_ms: u64,
    pub duration_ms: u64,
    pub kind: SpanKind,
    pub agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub label: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_refs: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folded_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<SpanTokens>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<RuntimeProvenance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_coords: Option<EvidenceCoords>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features_activated: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<AdjudicationVerdict>,
    pub prev_hash: String,
    pub span_hash: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MerkleStep {
    pub position: String,
    pub hash: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MerkleProof {
    pub span_id: String,
    pub span_hash: String,
    pub merkle_root: String,
    pub steps: Vec<MerkleStep>,
    pub verified: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditSummary {
    pub total_spans: usize,
    pub chain_intact: bool,
    pub broken_at: Option<usize>,
    pub merkle_root: String,
    pub causal_dag_valid: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dangling_parents: Vec<String>,
    pub provenance_manifests: usize,
    pub provenance_drift_detected: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drift_reasons: Vec<String>,
    pub model_calls: usize,
    pub tool_calls: usize,
    #[serde(default)]
    pub thoughts: usize,
    pub ingress_folds: usize,
    pub hydrations: usize,
    pub constraint_mutations: usize,
    pub constraint_violations: usize,
    pub fingerprinted_briefs: usize,
    pub raw_bytes_folded: usize,
    pub stub_bytes_sent: usize,
    pub total_input_tokens: u64,
    pub total_cache_read_tokens: u64,
    pub total_output_tokens: u64,
    pub total_reasoning_tokens: u64,
    pub estimated_reasoning_tokens: u64,
    pub total_reported_tokens_including_cache: u64,
    pub total_net_tokens_excluding_cache: u64,
    pub unknown_usage_calls: usize,
    pub rollup_reconciled: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub feature_activations: BTreeMap<String, usize>,
    pub adjudication_passed: usize,
    pub adjudication_failed: usize,
    pub quarantined: bool,
    /// True only when chain + DAG + provenance are intact, zero violations/failures/quarantine,
    /// and at least one mechanical adjudication passed.
    pub training_eligible: bool,
}

impl AuditSummary {
    pub fn bytes_saved(&self) -> usize {
        self.raw_bytes_folded.saturating_sub(self.stub_bytes_sent)
    }

    pub fn compression_ratio(&self) -> f64 {
        if self.raw_bytes_folded == 0 {
            1.0
        } else {
            self.raw_bytes_folded as f64 / self.stub_bytes_sent.max(1) as f64
        }
    }

    pub fn cache_hit_pct(&self) -> f64 {
        let total = self.total_input_tokens.saturating_add(self.total_cache_read_tokens);
        if total == 0 {
            0.0
        } else {
            (self.total_cache_read_tokens as f64 / total as f64) * 100.0
        }
    }
}

/// The end of the chain as this writer last left it, so an append need not read the whole file again.
#[derive(Clone, Debug)]
struct TraceTailCache {
    len: u64,
    line_count: usize,
    prev_hash: String,
    /// Trailing bytes of the last written span (contains `span_hash` + `\n`), verified on disk in O(1).
    tail_bytes: Vec<u8>,
}

const TAIL_VERIFY_BYTES: usize = 128;

/// Append-only SHA-256 hash-chained span logger rooted at `<session_dir>/spans.jsonl`. The shell and the local
/// worker both append to it, so each `record` takes the chain's head from the file under an exclusive lock rather
/// than from memory: two writers never fork the chain or reuse a span id.
#[derive(Clone, Debug)]
pub struct TraceChain {
    path: std::path::PathBuf,
    tail: Option<TraceTailCache>,
}

impl TraceChain {
    pub const GENESIS: &'static str = "0000000000000000000000000000000000000000000000000000000000000000";

    pub fn open(session_dir: &Path) -> Self {
        Self {
            path: session_dir.join(SPANS_FILE),
            tail: None,
        }
    }

    pub fn read_spans(path: &Path) -> Vec<TraceSpan> {
        use std::io::{BufRead, BufReader};
        let Ok(file) = fs::File::open(path) else {
            return Vec::new();
        };
        let mut reader = BufReader::new(file);
        let mut buf = Vec::new();
        let mut out = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf);
                    let trimmed = line.strip_suffix('\n').unwrap_or(&line);
                    let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
                    if let Ok(span) = serde_json::from_str::<TraceSpan>(trimmed) {
                        out.push(span);
                    }
                }
            }
        }
        out
    }

    pub fn compute_hash(span: &TraceSpan) -> String {
        let mut clone = span.clone();
        clone.span_hash.clear();
        let canonical = serde_json::to_string(&clone).unwrap_or_default();
        sha256_hex(canonical.as_bytes())
    }

    fn hash_pair(left: &str, right: &str) -> String {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(left.as_bytes());
        hasher.update(b":");
        hasher.update(right.as_bytes());
        let digest = hasher.finalize();
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(64);
        for b in digest {
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
        out
    }

    /// Computes the binary SHA-256 Merkle root over all span hashes in the session.
    pub fn merkle_root(spans: &[TraceSpan]) -> String {
        if spans.is_empty() {
            return Self::GENESIS.to_string();
        }
        if spans.len() == 1 {
            return spans[0].span_hash.clone();
        }
        let mut level: Vec<String> = Vec::with_capacity(spans.len().div_ceil(2));
        for pair in spans.chunks(2) {
            let left = pair[0].span_hash.as_str();
            let right = pair.get(1).map_or(left, |s| s.span_hash.as_str());
            level.push(Self::hash_pair(left, right));
        }
        while level.len() > 1 {
            let mut next = Vec::with_capacity(level.len().div_ceil(2));
            for pair in level.chunks(2) {
                let left = &pair[0];
                let right = pair.get(1).unwrap_or(left);
                next.push(Self::hash_pair(left, right));
            }
            level = next;
        }
        level.pop().unwrap_or_else(|| Self::GENESIS.to_string())
    }

    /// Builds an O(log N) SHA-256 Merkle inclusion proof for `span_id`.
    pub fn merkle_proof(spans: &[TraceSpan], span_id: &str) -> Option<MerkleProof> {
        let mut idx = spans.iter().position(|s| s.span_id == span_id)?;
        let span_hash = spans[idx].span_hash.clone();
        let mut level: Vec<String> = spans.iter().map(|s| s.span_hash.clone()).collect();
        let mut steps = Vec::new();
        while level.len() > 1 {
            let sibling = if idx.is_multiple_of(2) {
                let right = level.get(idx + 1).unwrap_or(&level[idx]).clone();
                MerkleStep {
                    position: "right".to_string(),
                    hash: right,
                }
            } else {
                MerkleStep {
                    position: "left".to_string(),
                    hash: level[idx - 1].clone(),
                }
            };
            steps.push(sibling);
            let mut next = Vec::with_capacity(level.len().div_ceil(2));
            for pair in level.chunks(2) {
                let left = &pair[0];
                let right = pair.get(1).unwrap_or(left);
                next.push(Self::hash_pair(left, right));
            }
            level = next;
            idx /= 2;
        }
        let merkle_root = level.pop().unwrap_or_else(|| Self::GENESIS.to_string());
        let mut proof = MerkleProof {
            span_id: span_id.to_string(),
            span_hash,
            merkle_root,
            steps,
            verified: false,
        };
        proof.verified = Self::verify_merkle_proof(&proof);
        Some(proof)
    }

    /// Independently verifies a Merkle inclusion proof without needing the full span log.
    pub fn verify_merkle_proof(proof: &MerkleProof) -> bool {
        let mut acc = proof.span_hash.clone();
        for step in &proof.steps {
            acc = match step.position.as_str() {
                "left" => Self::hash_pair(&step.hash, &acc),
                "right" => Self::hash_pair(&acc, &step.hash),
                _ => return false,
            };
        }
        acc == proof.merkle_root
    }

    /// Computes the minimal causal ancestry subgraph that produced `target_span_id`,
    /// traversing parent pointers, shared evidence handles, and session provenance manifests.
    pub fn causal_ancestry(spans: &[TraceSpan], target_span_id: &str) -> Vec<TraceSpan> {
        let Some(target_idx) = spans.iter().position(|s| s.span_id == target_span_id) else {
            return Vec::new();
        };
        let index_by_id: HashMap<&str, usize> =
            spans.iter().enumerate().map(|(i, s)| (s.span_id.as_str(), i)).collect();
        let mut included: BTreeSet<usize> = BTreeSet::new();
        let mut queue: Vec<usize> = vec![target_idx];
        let mut evidence_seen: HashSet<String> = HashSet::new();

        while let Some(idx) = queue.pop() {
            if !included.insert(idx) {
                continue;
            }
            let sp = &spans[idx];
            if let Some(pid) = sp.parent_span_id.as_deref()
                && let Some(&pidx) = index_by_id.get(pid)
                && pidx < idx
            {
                queue.push(pidx);
            }
            for ev in &sp.evidence_refs {
                if evidence_seen.insert(ev.clone()) {
                    for (j, prev) in spans[..idx].iter().enumerate() {
                        if prev.evidence_refs.iter().any(|r| r == ev) {
                            queue.push(j);
                        }
                    }
                }
            }
            for (j, prev) in spans[..idx].iter().enumerate() {
                if matches!(prev.kind, SpanKind::SessionManifest | SpanKind::ConstraintMutate)
                    && (prev.turn_uid == sp.turn_uid || prev.kind == SpanKind::SessionManifest)
                {
                    queue.push(j);
                }
            }
        }
        included.into_iter().map(|i| spans[i].clone()).collect()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &mut self,
        parent_span_id: Option<String>,
        turn_uid: &str,
        duration_ms: u64,
        kind: SpanKind,
        agent: &str,
        model: Option<&str>,
        label: &str,
        evidence_refs: Vec<String>,
        receipt_sha256: Option<String>,
        raw_bytes: Option<usize>,
        folded_bytes: Option<usize>,
        tokens: Option<SpanTokens>,
    ) -> io::Result<TraceSpan> {
        self.record_with_extras(
            parent_span_id,
            turn_uid,
            duration_ms,
            kind,
            agent,
            model,
            label,
            evidence_refs,
            receipt_sha256,
            raw_bytes,
            folded_bytes,
            tokens,
            SpanExtras::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_with_extras(
        &mut self,
        parent_span_id: Option<String>,
        turn_uid: &str,
        duration_ms: u64,
        kind: SpanKind,
        agent: &str,
        model: Option<&str>,
        label: &str,
        evidence_refs: Vec<String>,
        receipt_sha256: Option<String>,
        raw_bytes: Option<usize>,
        folded_bytes: Option<usize>,
        tokens: Option<SpanTokens>,
        extras: SpanExtras,
    ) -> io::Result<TraceSpan> {
        use std::io::{Read, Seek, SeekFrom};
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        // Read and append together: on Windows LockFileEx needs read or write access.
        let mut f = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&self.path)?;
        f.lock()?;
        let current_len = f.metadata()?.len();
        let cached = match &self.tail {
            Some(c) if !c.tail_bytes.is_empty() && current_len >= c.len && c.len >= c.tail_bytes.len() as u64 => {
                let verify_start = c.len - c.tail_bytes.len() as u64;
                f.seek(SeekFrom::Start(verify_start))?;
                if current_len == c.len {
                    let mut check = vec![0u8; c.tail_bytes.len()];
                    if f.read_exact(&mut check).is_ok() && check == c.tail_bytes {
                        Some((c.line_count, c.prev_hash.clone()))
                    } else {
                        None
                    }
                } else {
                    let mut buf = Vec::new();
                    f.read_to_end(&mut buf)?;
                    if buf.starts_with(&c.tail_bytes)
                        && let delta_bytes = &buf[c.tail_bytes.len()..]
                        && delta_bytes.ends_with(b"\n")
                        && let Ok(delta) = std::str::from_utf8(delta_bytes)
                    {
                        let mut count = c.line_count;
                        let mut last_line = None;
                        for l in delta.lines().filter(|l| !l.trim().is_empty()) {
                            count += 1;
                            last_line = Some(l);
                        }
                        match last_line {
                            Some(l) => serde_json::from_str::<TraceSpan>(l).ok().map(|s| (count, s.span_hash)),
                            None => Some((count, c.prev_hash.clone())),
                        }
                    } else {
                        None
                    }
                }
            }
            _ => None,
        };
        // a last line another writer left unfinished is closed first, so this span has a line of its own
        let mut unfinished = false;
        let (line_count, prev_hash) = match cached {
            Some(pair) => pair,
            None => {
                let mut raw_bytes = Vec::new();
                f.seek(SeekFrom::Start(0))?;
                f.read_to_end(&mut raw_bytes)?;
                unfinished = raw_bytes.last().is_some_and(|b| *b != b'\n');
                let raw = String::from_utf8_lossy(&raw_bytes);
                let mut count = 0usize;
                let mut last_line = None;
                for l in raw.lines().filter(|l| !l.trim().is_empty()) {
                    count += 1;
                    last_line = Some(l);
                }
                let hash = last_line
                    .and_then(|l| serde_json::from_str::<TraceSpan>(l).ok())
                    .map(|s| s.span_hash)
                    .unwrap_or_else(|| Self::GENESIS.to_string());
                (count, hash)
            }
        };
        let timestamp_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let mut span = TraceSpan {
            span_id: format!("sp:{:04}", line_count + 1),
            parent_span_id,
            turn_uid: turn_uid.to_string(),
            timestamp_ms,
            duration_ms,
            kind,
            agent: agent.to_string(),
            model: model.map(str::to_string),
            label: label.to_string(),
            evidence_refs,
            receipt_sha256,
            raw_bytes,
            folded_bytes,
            tokens,
            provenance: extras.provenance,
            evidence_coords: extras.evidence_coords,
            features_activated: extras.features_activated,
            verdict: extras.verdict,
            prev_hash,
            span_hash: String::new(),
        };
        span.span_hash = Self::compute_hash(&span);
        let mut bytes = if unfinished { vec![b'\n'] } else { Vec::new() };
        serde_json::to_writer(&mut bytes, &span)?;
        bytes.push(b'\n');
        f.seek(SeekFrom::End(0))?;
        if let Err(err) = f.write_all(&bytes) {
            self.tail = None;
            let _ = f.unlock();
            return Err(err);
        }
        let tail_start = bytes.len().saturating_sub(TAIL_VERIFY_BYTES);
        self.tail = Some(TraceTailCache {
            len: current_len + bytes.len() as u64,
            line_count: line_count + 1,
            prev_hash: span.span_hash.clone(),
            tail_bytes: bytes[tail_start..].to_vec(),
        });
        f.unlock()?;
        Ok(span)
    }

    /// Verifies SHA-256 hash chain, Merkle root, causal DAG, provenance drift, token reconciliation,
    /// feature activations, and training eligibility for `session_dir`.
    pub fn audit(session_dir: &Path) -> (AuditSummary, Vec<TraceSpan>) {
        // read as `record` reads it: bytes that are not UTF-8 break the chain at their line, not hide every span
        let raw = fs::read(session_dir.join(SPANS_FILE)).unwrap_or_default();
        let raw = String::from_utf8_lossy(&raw);
        let mut spans = Vec::new();
        let mut unreadable = None;
        for (idx, line) in raw.lines().filter(|l| !l.trim().is_empty()).enumerate() {
            match serde_json::from_str::<TraceSpan>(line) {
                Ok(span) => spans.push(span),
                // a line that no longer reads is a break in the chain, not a line to skip
                Err(_) => {
                    unreadable.get_or_insert(idx);
                }
            }
        }
        let mut summary = AuditSummary {
            total_spans: spans.len(),
            chain_intact: unreadable.is_none(),
            broken_at: unreadable,
            merkle_root: Self::merkle_root(&spans),
            causal_dag_valid: true,
            rollup_reconciled: true,
            ..Default::default()
        };
        let mut expected_prev = Self::GENESIS.to_string();
        let mut seen_ids: HashSet<&str> = HashSet::new();
        // Pinned per agent and declared model: a model the owner chose (`/model`, which starts the agent's
        // conversation over) is a new runtime, not drift. Drift is the same agent and model tag with other weights,
        // adapter or system prompt underneath.
        let mut baseline_prov: HashMap<(&str, &str), &RuntimeProvenance> = HashMap::new();
        let mut atomic_by_turn: HashMap<&str, (u64, u64, u64)> = HashMap::new();
        let mut rollups_by_turn: Vec<(&str, u64, u64, u64)> = Vec::new();

        for (idx, span) in spans.iter().enumerate() {
            let computed = Self::compute_hash(span);
            if span.prev_hash != expected_prev || span.span_hash != computed {
                summary.chain_intact = false;
                summary.broken_at = Some(summary.broken_at.map_or(idx, |b| b.min(idx)));
            }
            expected_prev = span.span_hash.clone();

            if let Some(pid) = span.parent_span_id.as_deref()
                && !seen_ids.contains(pid)
            {
                summary.causal_dag_valid = false;
                summary.dangling_parents.push(format!("{}->{pid}", span.span_id));
            }
            seen_ids.insert(span.span_id.as_str());

            for feat in &span.features_activated {
                *summary.feature_activations.entry(feat.clone()).or_insert(0) += 1;
            }

            if let Some(prov) = &span.provenance {
                if span.kind == SpanKind::SessionManifest {
                    summary.provenance_manifests += 1;
                }
                let key = (span.agent.as_str(), prov.model_tag.as_str());
                if let Some(base) = baseline_prov.get(&key).copied() {
                    if base.model_digest.is_some()
                        && prov.model_digest.is_some()
                        && base.model_digest != prov.model_digest
                    {
                        summary.provenance_drift_detected = true;
                        summary
                            .drift_reasons
                            .push(format!("{} ({}): model_digest changed", span.span_id, span.agent));
                    }
                    if base.adapter_sha256 != prov.adapter_sha256 {
                        summary.provenance_drift_detected = true;
                        summary
                            .drift_reasons
                            .push(format!("{} ({}): adapter_sha256 changed", span.span_id, span.agent));
                    }
                    if base.system_prompt_sha256 != prov.system_prompt_sha256 {
                        summary.provenance_drift_detected = true;
                        summary.drift_reasons.push(format!(
                            "{} ({}): system_prompt_sha256 changed",
                            span.span_id, span.agent
                        ));
                    }
                } else {
                    baseline_prov.insert(key, prov);
                }
            }

            match span.kind {
                SpanKind::ModelCall => {
                    summary.model_calls += 1;
                    if let Some(t) = &span.tokens {
                        if !t.is_rollup {
                            // Reasoning is reported on its own. A call can name it when input and output are still
                            // unknown, and a thought span is not a model call, so it is not added here.
                            if span.features_activated.iter().any(|f| f == "reasoning_estimate") {
                                summary.estimated_reasoning_tokens += t.reasoning.unwrap_or(0);
                            } else {
                                summary.total_reasoning_tokens += t.reasoning.unwrap_or(0);
                            }
                            if t.usage_known == Some(false) {
                                summary.unknown_usage_calls += 1;
                            } else {
                                summary.total_input_tokens += t.input;
                                summary.total_cache_read_tokens += t.cache_read;
                                summary.total_output_tokens += t.output;
                                let entry = atomic_by_turn.entry(span.turn_uid.as_str()).or_default();
                                entry.0 += t.input;
                                entry.1 += t.cache_read;
                                entry.2 += t.output;
                            }
                        }
                    } else {
                        summary.unknown_usage_calls += 1;
                    }
                }
                SpanKind::TurnEnd => {
                    if let Some(t) = &span.tokens
                        && t.is_rollup
                    {
                        rollups_by_turn.push((span.turn_uid.as_str(), t.input, t.cache_read, t.output));
                    }
                }
                SpanKind::Thought => summary.thoughts += 1,
                SpanKind::ToolCall => summary.tool_calls += 1,
                SpanKind::IngressFold => {
                    summary.ingress_folds += 1;
                    summary.raw_bytes_folded += span.raw_bytes.unwrap_or(0);
                    summary.stub_bytes_sent += span.folded_bytes.unwrap_or(0);
                }
                SpanKind::EvidenceHydrate => summary.hydrations += 1,
                SpanKind::ConstraintMutate => summary.constraint_mutations += 1,
                SpanKind::ConstraintViolation => {
                    summary.constraint_violations += 1;
                    summary.quarantined = true;
                }
                SpanKind::EpochBriefFingerprinted => summary.fingerprinted_briefs += 1,
                SpanKind::Adjudication => match span.verdict {
                    Some(AdjudicationVerdict::Passed) => summary.adjudication_passed += 1,
                    Some(AdjudicationVerdict::Failed) => {
                        summary.adjudication_failed += 1;
                        summary.quarantined = true;
                    }
                    Some(AdjudicationVerdict::Quarantined) => summary.quarantined = true,
                    _ => {}
                },
                _ => {}
            }
        }

        for (turn_uid, r_in, r_cache, r_out) in rollups_by_turn {
            let atomic = atomic_by_turn.get(turn_uid).copied().unwrap_or_default();
            if atomic != (r_in, r_cache, r_out) {
                summary.rollup_reconciled = false;
            }
        }

        summary.total_net_tokens_excluding_cache =
            summary.total_input_tokens.saturating_add(summary.total_output_tokens);
        summary.total_reported_tokens_including_cache = summary
            .total_net_tokens_excluding_cache
            .saturating_add(summary.total_cache_read_tokens);
        summary.training_eligible = summary.chain_intact
            && summary.causal_dag_valid
            && !summary.provenance_drift_detected
            && summary.constraint_violations == 0
            && summary.adjudication_failed == 0
            && !summary.quarantined
            && summary.adjudication_passed > 0;

        (summary, spans)
    }

    /// Renders a human-readable, verifiable causal trace audit report for `ringo trace-audit`.
    pub fn format_audit_report(session_dir: &Path) -> String {
        let (s, spans) = Self::audit(session_dir);
        let chain_badge = if s.chain_intact {
            "INTACT (SHA-256 chain verified; lines cut from the end would not show)"
        } else {
            "BROKEN (a line was edited, removed, reordered or unreadable)"
        };
        let dag_badge = if s.causal_dag_valid {
            "VALID".to_string()
        } else {
            format!("INVALID ({})", s.dangling_parents.join(", "))
        };
        let prov_badge = if s.provenance_drift_detected {
            format!("DRIFT ({})", s.drift_reasons.join("; "))
        } else if s.provenance_manifests > 0 {
            format!("PINNED ({} manifests, 0 drift)", s.provenance_manifests)
        } else {
            "UNPINNED (legacy trace)".to_string()
        };
        let train_badge = if s.training_eligible {
            "ELIGIBLE (verified + adjudicated)"
        } else if s.quarantined {
            "QUARANTINED (violation or failed check)"
        } else {
            "UNVERIFIED (no passed adjudication span)"
        };
        let mut out = String::new();
        out.push_str(&format!("Ringo Causal Trace Audit · {}\n", session_dir.display()));
        out.push_str(&format!("  Hash Chain     : {chain_badge} ({} spans)\n", s.total_spans));
        out.push_str(&format!(
            "  Merkle Root    : {} · Causal DAG: {dag_badge}\n",
            head(&s.merkle_root, 16)
        ));
        out.push_str(&format!("  Provenance     : {prov_badge}\n"));
        let thought_word = if s.thoughts == 1 { "thought" } else { "thoughts" };
        out.push_str(&format!(
            "  Execution      : {} model calls · {} tool calls · {} {thought_word} · {} folds · {} hydrations\n",
            s.model_calls, s.tool_calls, s.thoughts, s.ingress_folds, s.hydrations
        ));
        out.push_str(&format!(
            "  State          : {} owner-rule changes · {} violations · {} fingerprinted <ringo_epoch_brief> handoffs\n",
            s.constraint_mutations, s.constraint_violations, s.fingerprinted_briefs
        ));
        if !s.feature_activations.is_empty() {
            let feats: Vec<String> = s.feature_activations.iter().map(|(k, v)| format!("{k}={v}")).collect();
            out.push_str(&format!("  Features Fired : {}\n", feats.join(", ")));
        }
        if s.raw_bytes_folded > 0 {
            out.push_str(&format!(
                "  Tier-0 Folding : {} B raw → {} B stubs ({} B saved, {:.2}x compression)\n",
                s.raw_bytes_folded,
                s.stub_bytes_sent,
                s.bytes_saved(),
                s.compression_ratio()
            ));
        }
        let mut reasoning_tag = if s.total_reasoning_tokens > 0 {
            format!(" · {} reasoning", s.total_reasoning_tokens)
        } else {
            String::new()
        };
        if s.estimated_reasoning_tokens > 0 {
            reasoning_tag.push_str(&format!(" · ~{} est. reasoning", s.estimated_reasoning_tokens));
        }
        let rollup_tag = if s.rollup_reconciled { "reconciled" } else { "MISMATCH" };
        let unknown_tag = if s.unknown_usage_calls > 0 {
            format!(" · {} unknown-usage calls", s.unknown_usage_calls)
        } else {
            String::new()
        };
        out.push_str(&format!(
            "  Tokens & Cache : {} uncached in · {} cached ({:.1}% hit) · {} out · {} total ({} net) [{}]{}{}\n",
            s.total_input_tokens,
            s.total_cache_read_tokens,
            s.cache_hit_pct(),
            s.total_output_tokens,
            s.total_reported_tokens_including_cache,
            s.total_net_tokens_excluding_cache,
            rollup_tag,
            unknown_tag,
            reasoning_tag
        ));
        out.push_str(&format!("  Training Gate  : {train_badge}\n"));
        if !spans.is_empty() {
            out.push_str("  Causal Span Waterfall:\n");
            for sp in &spans {
                let indent = if sp.parent_span_id.is_some() {
                    "    └─ "
                } else {
                    "  ● "
                };
                let ev = if sp.evidence_refs.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", sp.evidence_refs.join(","))
                };
                let rcpt = sp
                    .receipt_sha256
                    .as_deref()
                    .map(|h| format!(" brief={}", head(h, 12)))
                    .unwrap_or_default();
                let feat = if sp.features_activated.is_empty() {
                    String::new()
                } else {
                    format!(" <{}>", sp.features_activated.join(","))
                };
                let tok = sp
                    .tokens
                    .as_ref()
                    .map(|t| {
                        let roll = if t.is_rollup { " rollup" } else { "" };
                        let reason = t.reasoning.map(|n| format!(" reason={n}")).unwrap_or_default();
                        format!(
                            " (in={} cache={} out={} ctx={}{}{})",
                            t.input, t.cache_read, t.output, t.context, reason, roll
                        )
                    })
                    .unwrap_or_default();
                out.push_str(&format!(
                    "{indent}{} [{:?}] {} · {}ms · {}{}{}{}{} · #{}\n",
                    sp.span_id,
                    sp.kind,
                    sp.turn_uid,
                    sp.duration_ms,
                    short(&sp.label, 72),
                    ev,
                    rcpt,
                    feat,
                    tok,
                    head(&sp.span_hash, 10)
                ));
            }
        }
        out
    }

    /// Formats the minimal causal ancestry subgraph for `ringo trace-audit --why <span_id>`.
    pub fn format_why_report(session_dir: &Path, target_span_id: &str) -> String {
        let spans = Self::read_spans(&session_dir.join(SPANS_FILE));
        let ancestry = Self::causal_ancestry(&spans, target_span_id);
        if ancestry.is_empty() {
            return format!(
                "No span found with id '{target_span_id}' in {}\n",
                session_dir.display()
            );
        }
        let mut out = format!(
            "Causal Ancestry for {target_span_id} ({} of {} spans) · {}\n",
            ancestry.len(),
            spans.len(),
            session_dir.display()
        );
        for sp in &ancestry {
            let parent = sp.parent_span_id.as_deref().unwrap_or("root");
            let ev = if sp.evidence_refs.is_empty() {
                String::new()
            } else {
                format!(" [{}]", sp.evidence_refs.join(","))
            };
            out.push_str(&format!(
                "  {} (parent={parent}) [{:?}] {} · {}{} · #{}\n",
                sp.span_id,
                sp.kind,
                sp.turn_uid,
                short(&sp.label, 76),
                ev,
                head(&sp.span_hash, 10)
            ));
        }
        out
    }
}

/// The first `n` characters of `s`: a hand-edited span may hold a short or non-ASCII hash.
pub(crate) fn head(s: &str, n: usize) -> &str {
    s.char_indices().nth(n).map_or(s, |(i, _)| &s[..i])
}

fn append(dir: &Path, entry: &impl Serialize) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(entry)?;
    bytes.push(b'\n');
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(TRACE_FILE))?;
    file.write_all(&bytes)
}

pub fn short_thread_id(id: &str) -> &str {
    id.char_indices().nth(10).map_or(id, |(end, _)| &id[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_turn(epoch: u32, id: usize, agent: &str, thread: &str, intent: &str) -> TurnTrace {
        TurnTrace {
            uid: format!("e{epoch}-#{id}"),
            epoch,
            shell_id: id,
            agent: agent.into(),
            model: Some("opus".into()),
            lane: "shared".into(),
            thread_id: Some(thread.into()),
            parent_thread_id: None,
            started_fresh: id == 1,
            split_reason: None,
            handoff_from: None,
            asked_by: None,
            subagents: Vec::new(),
            status: "done".into(),
            owner_intent: intent.into(),
            files_read: vec!["cli/src/lib.rs".into()],
            files_changed: vec!["cli/src/trace.rs".into()],
            steps_total: 3,
            steps_failed: 0,
            tokens: 12_000,
            compacted_by_provider: false,
            unknown_events: 0,
            first_unknown_event: None,
            thoughts: Vec::new(),
            thoughts_omitted: 0,
            reasoning_tokens: None,
            reasoning_source: None,
            patch_sha256: None,
        }
    }

    #[test]
    fn trace_counts_native_thread_and_pending_peer_turns() {
        let dir = std::env::temp_dir().join(format!("ringo-trace-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let mut log = TraceLog::new();
        log.record_turn(sample_turn(1, 1, "claude", "thr-1111111111", "add tracing"), &dir)
            .unwrap();
        log.record_turn(sample_turn(1, 2, "codex", "thr-codex-1", "review tracing"), &dir)
            .unwrap();
        log.record_split(
            ThreadEdge {
                agent: "claude".into(),
                from_thread: Some("thr-1111111111".into()),
                to_thread: Some("thr-2222222222".into()),
                at_turn_uid: "e1-#3".into(),
                reason: "adaptive_compaction".into(),
            },
            &dir,
        )
        .unwrap();
        let mut t3 = sample_turn(1, 3, "claude", "thr-2222222222", "polish compaction");
        t3.parent_thread_id = Some("thr-1111111111".into());
        t3.started_fresh = true;
        log.record_turn(t3, &dir).unwrap();

        let cov = log.coverage_for("claude", Some("thr-2222222222"), false, 1);
        assert_eq!(cov.total_lane_turns, 3);
        assert_eq!(cov.live_thread_turns, 1);
        assert_eq!(cov.unheard_peer_turns, 1);
        assert_eq!(cov.thread_generations, 2);
        assert!(cov.short_label().contains("1/3 recorded lane turns on this thread"));

        let index = log.render_coverage_index(&[1, 2], 1000);
        assert!(index.contains("<coverage_index"));
        assert!(index.contains("e1-#1 (claude, done)"));
        assert!(index.contains("e1-#2 (codex, done)"));

        let mut loaded = TraceLog::new();
        loaded.replay(&dir);
        loaded.replay(&dir);
        assert_eq!(loaded.edges, log.edges);
        assert_eq!(loaded.turns.len(), 3);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trace_view_formats_lineage_splits_and_coverage() {
        let dir = std::env::temp_dir().join(format!("ringo-trace-view-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let mut log = TraceLog::new();
        log.record_turn(sample_turn(1, 1, "claude", "abcdef1234567890", "fix parser"), &dir)
            .unwrap();
        log.record_split(
            ThreadEdge {
                agent: "claude".into(),
                from_thread: Some("abcdef1234567890".into()),
                to_thread: None,
                at_turn_uid: "e1-#2".into(),
                reason: "manual_compact".into(),
            },
            &dir,
        )
        .unwrap();
        let mut active = HashMap::new();
        active.insert("claude", "abcdef1234567890");
        let unheard = HashMap::new();
        let view = log.format_trace_view(&["claude"], &active, &unheard, false);
        assert!(view.contains("Thread trace & conversation coverage"));
        assert!(view.contains("1/1 recorded lane turns on this thread"));
        assert!(view.contains("manual_compact"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_writers_extend_one_chain_and_a_bad_line_never_panics_the_report() {
        let dir = std::env::temp_dir().join(format!("ringo-chain-writers-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let span = |c: &mut TraceChain, kind| {
            c.record(
                None,
                "e1-#1",
                0,
                kind,
                "ollama",
                None,
                "x",
                Vec::new(),
                None,
                None,
                None,
                None,
            )
            .unwrap()
        };
        // the local worker holds its chain for the whole turn while the shell appends through its own
        let mut worker = TraceChain::open(&dir);
        let mut shell = TraceChain::open(&dir);
        span(&mut worker, SpanKind::TurnStart);
        span(&mut shell, SpanKind::EpochBriefFingerprinted);
        span(&mut worker, SpanKind::TurnEnd);
        let (summary, spans) = TraceChain::audit(&dir);
        assert!(summary.chain_intact, "{summary:?}");
        let ids: Vec<&str> = spans.iter().map(|s| s.span_id.as_str()).collect();
        assert_eq!(ids, ["sp:0001", "sp:0002", "sp:0003"]);

        // a hand-edited hash and an unreadable line are reported as a broken chain, not a panic or a skipped line
        let path = dir.join(SPANS_FILE);
        let raw = fs::read_to_string(&path).unwrap();
        let edited = raw.replacen(&spans[0].span_hash, "abc", 1) + "not json\n";
        fs::write(&path, edited).unwrap();
        let report = TraceChain::format_audit_report(&dir);
        assert!(report.contains("BROKEN"), "{report}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trace_chain_verifies_sha256_lineage_and_detects_tampering() {
        let dir = std::env::temp_dir().join(format!("ringo-chain-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut chain = TraceChain::open(&dir);
        let s1 = chain
            .record(
                None,
                "e1-#1",
                10,
                SpanKind::TurnStart,
                "local",
                Some("ringo-coder"),
                "read big file",
                Vec::new(),
                None,
                None,
                None,
                None,
            )
            .unwrap();
        let _s2 = chain
            .record(
                Some(s1.span_id.clone()),
                "e1-#1",
                5,
                SpanKind::IngressFold,
                "local",
                Some("ringo-coder"),
                "folded big.rs",
                vec!["ev:a1b2c3d4e5f6".into()],
                None,
                Some(12_000),
                Some(1_200),
                None,
            )
            .unwrap();

        let (summary, spans) = TraceChain::audit(&dir);
        assert!(summary.chain_intact);
        assert_eq!(summary.total_spans, 2);
        assert_eq!(summary.bytes_saved(), 10_800);
        assert_eq!(spans[1].prev_hash, spans[0].span_hash);

        // Tamper with a single character in spans.jsonl and verify detection.
        let path = dir.join(SPANS_FILE);
        let tampered = fs::read_to_string(&path).unwrap().replace("big.rs", "bad.rs");
        fs::write(&path, tampered).unwrap();
        let (bad, _) = TraceChain::audit(&dir);
        assert!(!bad.chain_intact);
        assert_eq!(bad.broken_at, Some(1));

        let _ = fs::remove_dir_all(&dir);
    }

    /// A subscription turn's manifest as `Session::record_turn_trace` writes it.
    fn subscription_manifest(chain: &mut TraceChain, uid: &str, model_tag: &str, system_prompt: &str) {
        chain
            .record_with_extras(
                None,
                uid,
                0,
                SpanKind::SessionManifest,
                "codex",
                Some(model_tag),
                &format!("subscription manifest (codex:{model_tag})"),
                Vec::new(),
                None,
                None,
                None,
                None,
                SpanExtras {
                    provenance: Some(RuntimeProvenance {
                        model_tag: model_tag.into(),
                        system_prompt_sha256: sha256_hex(system_prompt.as_bytes()),
                        endpoint: Some("subscription:codex".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
    }

    #[test]
    fn a_model_the_owner_switches_to_is_a_new_pin_not_drift() {
        let dir = std::env::temp_dir().join(format!("ringo-chain-model-switch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut chain = TraceChain::open(&dir);
        subscription_manifest(&mut chain, "e1-#1", "codex", "subscription:codex:codex");
        subscription_manifest(&mut chain, "e1-#2", "gpt-5.5", "subscription:codex:gpt-5.5");
        subscription_manifest(&mut chain, "e1-#3", "codex", "subscription:codex:codex");
        let (s, _) = TraceChain::audit(&dir);
        assert!(s.chain_intact && !s.provenance_drift_detected, "{:?}", s.drift_reasons);
        assert_eq!(s.provenance_manifests, 3);
        // the same model with another system prompt underneath is still drift
        subscription_manifest(&mut chain, "e1-#4", "gpt-5.5", "something else");
        let (s, _) = TraceChain::audit(&dir);
        assert!(s.provenance_drift_detected);
        assert_eq!(s.drift_reasons.len(), 1, "{:?}", s.drift_reasons);
        assert!(s.drift_reasons[0].contains("system_prompt_sha256 changed"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_audit_report_survives_a_one_span_chain_with_a_non_ascii_hash() {
        let dir = std::env::temp_dir().join(format!("ringo-chain-non-ascii-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let span = TraceChain::open(&dir)
            .record(
                None,
                "e1-#1",
                0,
                SpanKind::TurnStart,
                "claude",
                None,
                "x",
                Vec::new(),
                None,
                None,
                None,
                None,
            )
            .unwrap();
        let path = dir.join(SPANS_FILE);
        let raw = fs::read_to_string(&path).unwrap();
        // with one span the Merkle root is that span's hash verbatim
        fs::write(
            &path,
            raw.replace(&span.span_hash, "a\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}"),
        )
        .unwrap();
        let report = TraceChain::format_audit_report(&dir);
        assert!(report.contains("BROKEN"), "{report}");
        assert!(report.contains("Merkle Root    : a\u{e9}\u{e9}"), "{report}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trace_chain_v2_merkle_provenance_reconciliation_causal_slice_and_training_gate() {
        let dir = std::env::temp_dir().join(format!("ringo-chain-v2-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut chain = TraceChain::open(&dir);
        let manifest = chain
            .record_with_extras(
                None,
                "e1-#1",
                0,
                SpanKind::SessionManifest,
                "local",
                Some("ringo-coder"),
                "manifest",
                Vec::new(),
                None,
                None,
                None,
                None,
                SpanExtras {
                    provenance: Some(RuntimeProvenance {
                        model_tag: "ringo-coder:latest".into(),
                        model_digest: Some("sha256:aaa".into()),
                        adapter_sha256: Some("sha256:bbb".into()),
                        system_prompt_sha256: sha256_hex(b"sys"),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        let fold = chain
            .record_with_extras(
                Some(manifest.span_id.clone()),
                "e1-#1",
                2,
                SpanKind::IngressFold,
                "local",
                Some("ringo-coder"),
                "folded src/lib.rs",
                vec!["ev:deadbeef1234".into()],
                None,
                Some(8000),
                Some(500),
                None,
                SpanExtras {
                    features_activated: vec!["tier0_ingress_fold".into()],
                    ..Default::default()
                },
            )
            .unwrap();
        let call = chain
            .record(
                Some(manifest.span_id.clone()),
                "e1-#1",
                120,
                SpanKind::ModelCall,
                "local",
                Some("ringo-coder"),
                "round 1",
                vec!["ev:deadbeef1234".into()],
                None,
                None,
                None,
                Some(SpanTokens {
                    input: 400,
                    cache_read: 600,
                    output: 50,
                    context: 1000,
                    reasoning: Some(10),
                    is_rollup: false,
                    usage_known: Some(true),
                }),
            )
            .unwrap();
        let _end = chain
            .record(
                Some(manifest.span_id.clone()),
                "e1-#1",
                130,
                SpanKind::TurnEnd,
                "local",
                Some("ringo-coder"),
                "done",
                Vec::new(),
                None,
                None,
                None,
                Some(SpanTokens {
                    input: 400,
                    cache_read: 600,
                    output: 50,
                    context: 1000,
                    reasoning: None,
                    is_rollup: true,
                    usage_known: Some(true),
                }),
            )
            .unwrap();

        // Before adjudication: intact, reconciled, but NOT training_eligible.
        let (s0, spans0) = TraceChain::audit(&dir);
        assert!(s0.chain_intact);
        assert!(s0.causal_dag_valid);
        assert!(!s0.provenance_drift_detected);
        assert!(s0.rollup_reconciled);
        assert_eq!(s0.total_input_tokens, 400);
        assert_eq!(s0.total_cache_read_tokens, 600);
        assert_eq!(s0.total_output_tokens, 50);
        assert_eq!(s0.total_reported_tokens_including_cache, 1050);
        assert_eq!(s0.total_net_tokens_excluding_cache, 450);
        assert_eq!(s0.feature_activations.get("tier0_ingress_fold"), Some(&1));
        assert!(!s0.training_eligible);

        // Merkle inclusion proof verifies for `call`, fails if mutated.
        let mut proof = TraceChain::merkle_proof(&spans0, &call.span_id).unwrap();
        assert!(proof.verified);
        assert_eq!(proof.merkle_root, s0.merkle_root);
        proof.span_hash = "0".repeat(64);
        assert!(!TraceChain::verify_merkle_proof(&proof));

        // Causal reverse-slice (`--why`) for `call` pulls in both `manifest` and `fold` via shared evidence_ref.
        let why = TraceChain::causal_ancestry(&spans0, &call.span_id);
        let why_ids: Vec<&str> = why.iter().map(|s| s.span_id.as_str()).collect();
        assert!(why_ids.contains(&manifest.span_id.as_str()));
        assert!(why_ids.contains(&fold.span_id.as_str()));
        assert!(why_ids.contains(&call.span_id.as_str()));

        // Mechanical adjudication Passed unlocks training_eligible.
        let _adj = chain
            .record_with_extras(
                Some(call.span_id.clone()),
                "e1-#1",
                0,
                SpanKind::Adjudication,
                "harness",
                None,
                "oracle check passed",
                Vec::new(),
                None,
                None,
                None,
                None,
                SpanExtras {
                    verdict: Some(AdjudicationVerdict::Passed),
                    ..Default::default()
                },
            )
            .unwrap();
        let (s1, _) = TraceChain::audit(&dir);
        assert!(s1.training_eligible);

        // Drift in model_digest or ConstraintViolation immediately revokes training_eligible.
        let _drift = chain
            .record_with_extras(
                None,
                "e1-#2",
                0,
                SpanKind::DriftCheck,
                "local",
                Some("ringo-coder"),
                "post-check",
                Vec::new(),
                None,
                None,
                None,
                None,
                SpanExtras {
                    provenance: Some(RuntimeProvenance {
                        model_tag: "ringo-coder:latest".into(),
                        model_digest: Some("sha256:DRIFTED".into()),
                        adapter_sha256: Some("sha256:bbb".into()),
                        system_prompt_sha256: sha256_hex(b"sys"),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        let (s2, _) = TraceChain::audit(&dir);
        assert!(s2.provenance_drift_detected);
        assert!(!s2.training_eligible);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn thought_traces_survive_a_restart_and_an_older_line_still_loads() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("ringo-trace-thoughts-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut log = TraceLog::new();
        let mut turn = sample_turn(1, 1, "claude", "thr-1111111111", "follow the reasoning");
        turn.thoughts = vec![ThoughtTrace {
            duration_ms: 12_000,
            tokens: Some(1_300),
            summary: "Planning the fix".into(),
        }];
        turn.thoughts_omitted = 2;
        turn.reasoning_tokens = Some(1_300);
        turn.reasoning_source = Some(ReasoningSource::Estimate);
        log.record_turn(turn, &dir).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(dir.join(TRACE_FILE))
            .unwrap()
            .write_all(
                br#"{"uid":"e1-#2","epoch":1,"shell_id":2,"agent":"codex","lane":"shared","started_fresh":false,"status":"done","owner_intent":"before thoughts","steps_total":0,"steps_failed":0,"tokens":4}
"#,
            )
            .unwrap();
        let mut loaded = TraceLog::new();
        loaded.replay(&dir);
        assert_eq!(loaded.turns.len(), 2);
        assert_eq!(loaded.turns[0].thoughts[0].summary, "Planning the fix");
        assert_eq!(loaded.turns[0].reasoning_source, Some(ReasoningSource::Estimate));
        assert_eq!(loaded.turns[0].thoughts_omitted, 2);
        assert!(loaded.turns[1].thoughts.is_empty());
        assert_eq!(loaded.turns[1].reasoning_tokens, None);
        let view = loaded.format_trace_view(&["claude"], &HashMap::new(), &HashMap::new(), false);
        assert!(view.contains("3 thoughts · ~1.3k est. reasoning"), "{view}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_thought_span_does_not_add_its_tokens_to_the_model_call_total() {
        let dir = std::env::temp_dir().join(format!("ringo-trace-thought-span-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut chain = TraceChain::open(&dir);
        chain
            .record(
                None,
                "e1-#1",
                4_000,
                SpanKind::Thought,
                "claude",
                Some("opus"),
                "thought",
                Vec::new(),
                None,
                None,
                None,
                Some(SpanTokens {
                    reasoning: Some(999),
                    usage_known: Some(true),
                    ..Default::default()
                }),
            )
            .unwrap();
        chain
            .record(
                None,
                "e1-#1",
                5_000,
                SpanKind::ModelCall,
                "claude",
                Some("opus"),
                "subscription turn",
                Vec::new(),
                None,
                None,
                None,
                Some(SpanTokens {
                    input: 10,
                    output: 4,
                    reasoning: Some(10),
                    usage_known: Some(true),
                    ..Default::default()
                }),
            )
            .unwrap();
        let (summary, _) = TraceChain::audit(&dir);
        assert!(summary.chain_intact, "{summary:?}");
        assert_eq!(summary.thoughts, 1);
        assert_eq!(summary.model_calls, 1);
        assert_eq!(summary.total_reasoning_tokens, 10);
        assert_eq!(summary.total_output_tokens, 4);
        let report = TraceChain::format_audit_report(&dir);
        assert!(report.contains("1 thought"), "{report}");
        assert!(report.contains("10 reasoning"), "{report}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_span_after_an_unfinished_or_garbled_line_gets_a_line_of_its_own() {
        let dir = std::env::temp_dir().join(format!("ringo-trace-tail-{}", crate::task::request_id()));
        let path = dir.join(SPANS_FILE);
        let record = |chain: &mut TraceChain| {
            let kind = SpanKind::ModelCall;
            let none = (None, None, None, None);
            chain
                .record(
                    None,
                    "e1-#1",
                    10,
                    kind,
                    "codex",
                    None,
                    "a",
                    Vec::new(),
                    none.0,
                    none.1,
                    none.2,
                    none.3,
                )
                .unwrap()
        };
        let mut chain = TraceChain::open(&dir);
        let first = record(&mut chain);
        // another writer left out the newline: the span before is whole, and the chain goes on from it
        let bytes = fs::read(&path).unwrap();
        fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
        let second = record(&mut chain);
        assert_eq!(
            (second.span_id.as_str(), &second.prev_hash),
            ("sp:0002", &first.span_hash)
        );
        let third = record(&mut TraceChain::open(&dir));
        assert_eq!(
            (third.span_id.as_str(), &third.prev_hash),
            ("sp:0003", &second.span_hash)
        );
        let (summary, _) = TraceChain::audit(&dir);
        assert!(summary.chain_intact && summary.total_spans == 3, "{summary:?}");
        // bytes that are not UTF-8 are a break that the audit shows, with the spans around it
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        std::io::Write::write_all(&mut file, b"{\"torn\xe2\x82").unwrap();
        drop(file);
        record(&mut chain);
        let (summary, _) = TraceChain::audit(&dir);
        assert_eq!(
            (summary.chain_intact, summary.total_spans, summary.broken_at),
            (false, 4, Some(3))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trace_chain_handles_external_rewrite_and_cloned_writers() {
        let dir = std::env::temp_dir().join(format!(
            "ringo-trace-harden-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut chain = TraceChain::open(&dir);
        let first = chain
            .record(
                None,
                "e1-#1",
                10,
                SpanKind::ModelCall,
                "codex",
                None,
                "alpha",
                Vec::new(),
                None,
                None,
                None,
                None,
            )
            .unwrap();
        // Replace the file externally with a same-length span carrying a different hash.
        let mut alt = first.clone();
        alt.label = "bravo".to_string();
        alt.span_hash = TraceChain::compute_hash(&alt);
        let mut alt_bytes = serde_json::to_vec(&alt).unwrap();
        alt_bytes.push(b'\n');
        let spans_path = dir.join(SPANS_FILE);
        assert_eq!(alt_bytes.len() as u64, fs::metadata(&spans_path).unwrap().len());
        let tmp_path = dir.join("spans.tmp");
        fs::write(&tmp_path, &alt_bytes).unwrap();
        fs::rename(&tmp_path, &spans_path).unwrap();

        let second = chain
            .record(
                None,
                "e1-#2",
                10,
                SpanKind::ModelCall,
                "codex",
                None,
                "charlie",
                Vec::new(),
                None,
                None,
                None,
                None,
            )
            .unwrap();
        assert_eq!(second.prev_hash, alt.span_hash);

        let mut clone = chain.clone();
        let third = clone
            .record(
                None,
                "e1-#3",
                10,
                SpanKind::ModelCall,
                "codex",
                None,
                "delta",
                Vec::new(),
                None,
                None,
                None,
                None,
            )
            .unwrap();
        assert_eq!(third.prev_hash, second.span_hash);
        let fourth = chain
            .record(
                None,
                "e1-#4",
                10,
                SpanKind::ModelCall,
                "codex",
                None,
                "echo",
                Vec::new(),
                None,
                None,
                None,
                None,
            )
            .unwrap();
        assert_eq!(fourth.prev_hash, third.span_hash);
        let (summary, _) = TraceChain::audit(&dir);
        assert!(summary.chain_intact, "{summary:?}");
        assert_eq!(summary.total_spans, 4);
        let _ = fs::remove_dir_all(&dir);
    }
}
