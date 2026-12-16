//! Structured thread lineage, subagent tracing, and per-agent conversation coverage.
//!
//! Every finished turn is recorded with a cross-restart `uid` (`e{epoch}-#{shell_id}`), its provider
//! `thread_id`, any `parent_thread_id` it split from (on compaction, `/handoff`, or lost-session retry),
//! its lane (`shared` vs `separate:<agent>`), subagent spans, and touched/read files.
//!
//! This gives Ringo:
//! 1. Durable, inspectable thread traceability (`/trace` and `/context`).
//! 2. Per-agent counts of recorded turns, native-thread turns and pending peer turns.
//! 3. Structured metadata for compaction handoffs (`<thread_lineage>` and `<coverage_index>`) so
//!    omitted middle turns stay navigable without fragile prose parsing.

use crate::parse::short;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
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
                    "    {} · {} ({tid}){fresh} · {}{subs}{changed} · \"{}\"",
                    t.uid,
                    t.agent,
                    t.status,
                    short(&t.owner_intent, 64)
                ));
            }
        }
        lines.join("\n")
    }
}

pub const SPANS_FILE: &str = "spans.jsonl";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpanKind {
    TurnStart,
    ModelCall,
    ToolCall,
    IngressFold,
    EvidenceHydrate,
    ConstraintMutate,
    CompactionDecision,
    /// A `<ringo_epoch_brief>` sent with its SHA-256 fingerprint. Written as `epoch_brief_signed` so chains from
    /// before the rename still verify; it was never a signature.
    #[serde(rename = "epoch_brief_signed")]
    EpochBriefFingerprinted,
    TurnEnd,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpanTokens {
    pub input: u64,
    pub cache_read: u64,
    pub output: u64,
    pub context: u64,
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
    pub prev_hash: String,
    pub span_hash: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AuditSummary {
    pub total_spans: usize,
    pub chain_intact: bool,
    pub broken_at: Option<usize>,
    pub model_calls: usize,
    pub tool_calls: usize,
    pub ingress_folds: usize,
    pub hydrations: usize,
    pub constraint_mutations: usize,
    pub fingerprinted_briefs: usize,
    pub raw_bytes_folded: usize,
    pub stub_bytes_sent: usize,
    pub total_input_tokens: u64,
    pub total_cache_read_tokens: u64,
    pub total_output_tokens: u64,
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

/// Append-only SHA-256 hash-chained span logger rooted at `<session_dir>/spans.jsonl`. The shell and the local
/// worker both append to it, so each `record` takes the chain's head from the file under an exclusive lock rather
/// than from memory: two writers never fork the chain or reuse a span id.
#[derive(Clone, Debug)]
pub struct TraceChain {
    path: std::path::PathBuf,
}

impl TraceChain {
    pub const GENESIS: &'static str = "0000000000000000000000000000000000000000000000000000000000000000";

    pub fn open(session_dir: &Path) -> Self {
        Self {
            path: session_dir.join(SPANS_FILE),
        }
    }

    pub fn read_spans(path: &Path) -> Vec<TraceSpan> {
        let Ok(raw) = fs::read_to_string(path) else {
            return Vec::new();
        };
        raw.lines()
            .filter_map(|l| serde_json::from_str::<TraceSpan>(l).ok())
            .collect()
    }

    pub fn compute_hash(span: &TraceSpan) -> String {
        use sha2::{Digest, Sha256};
        let mut clone = span.clone();
        clone.span_hash.clear();
        let canonical = serde_json::to_string(&clone).unwrap_or_default();
        let mut hasher = Sha256::new();
        hasher.update(canonical.as_bytes());
        hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()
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
        let mut raw = String::new();
        f.seek(SeekFrom::Start(0))?;
        f.read_to_string(&mut raw)?;
        let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
        let prev_hash = lines
            .last()
            .and_then(|l| serde_json::from_str::<TraceSpan>(l).ok())
            .map(|s| s.span_hash)
            .unwrap_or_else(|| Self::GENESIS.to_string());
        let timestamp_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let mut span = TraceSpan {
            span_id: format!("sp:{:04}", lines.len() + 1),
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
            prev_hash,
            span_hash: String::new(),
        };
        span.span_hash = Self::compute_hash(&span);
        let mut bytes = serde_json::to_vec(&span)?;
        bytes.push(b'\n');
        f.write_all(&bytes)?;
        f.unlock()?;
        Ok(span)
    }

    /// Verifies the entire SHA-256 hash chain and aggregates causal telemetry for `session_dir`.
    pub fn audit(session_dir: &Path) -> (AuditSummary, Vec<TraceSpan>) {
        let raw = fs::read_to_string(session_dir.join(SPANS_FILE)).unwrap_or_default();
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
            ..Default::default()
        };
        let mut expected_prev = Self::GENESIS.to_string();
        for (idx, span) in spans.iter().enumerate() {
            let computed = Self::compute_hash(span);
            if span.prev_hash != expected_prev || span.span_hash != computed {
                summary.chain_intact = false;
                summary.broken_at = Some(summary.broken_at.map_or(idx, |b| b.min(idx)));
            }
            expected_prev = span.span_hash.clone();

            match span.kind {
                SpanKind::ModelCall => {
                    summary.model_calls += 1;
                    if let Some(t) = &span.tokens {
                        summary.total_input_tokens += t.input;
                        summary.total_cache_read_tokens += t.cache_read;
                        summary.total_output_tokens += t.output;
                    }
                }
                SpanKind::ToolCall => summary.tool_calls += 1,
                SpanKind::IngressFold => {
                    summary.ingress_folds += 1;
                    summary.raw_bytes_folded += span.raw_bytes.unwrap_or(0);
                    summary.stub_bytes_sent += span.folded_bytes.unwrap_or(0);
                }
                SpanKind::EvidenceHydrate => summary.hydrations += 1,
                SpanKind::ConstraintMutate => summary.constraint_mutations += 1,
                SpanKind::EpochBriefFingerprinted => summary.fingerprinted_briefs += 1,
                _ => {}
            }
        }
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
        let mut out = String::new();
        out.push_str(&format!("Ringo Causal Trace Audit · {}\n", session_dir.display()));
        out.push_str(&format!("  Hash Chain     : {chain_badge} ({} spans)\n", s.total_spans));
        out.push_str(&format!(
            "  Execution      : {} model calls · {} tool calls · {} folds · {} hydrations\n",
            s.model_calls, s.tool_calls, s.ingress_folds, s.hydrations
        ));
        out.push_str(&format!(
            "  State          : {} owner-rule changes · {} fingerprinted <ringo_epoch_brief> handoffs\n",
            s.constraint_mutations, s.fingerprinted_briefs
        ));
        if s.raw_bytes_folded > 0 {
            out.push_str(&format!(
                "  Tier-0 Folding : {} B raw → {} B stubs ({} B saved, {:.2}x compression)\n",
                s.raw_bytes_folded,
                s.stub_bytes_sent,
                s.bytes_saved(),
                s.compression_ratio()
            ));
        }
        out.push_str(&format!(
            "  Tokens & Cache : {} in · {} cached ({:.1}% hit) · {} out\n",
            s.total_input_tokens,
            s.total_cache_read_tokens,
            s.cache_hit_pct(),
            s.total_output_tokens
        ));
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
                let tok = sp
                    .tokens
                    .as_ref()
                    .map(|t| {
                        format!(
                            " (in={} cache={} out={} ctx={})",
                            t.input, t.cache_read, t.output, t.context
                        )
                    })
                    .unwrap_or_default();
                out.push_str(&format!(
                    "{indent}{} [{:?}] {} · {}ms · {}{}{}{} · #{}\n",
                    sp.span_id,
                    sp.kind,
                    sp.turn_uid,
                    sp.duration_ms,
                    short(&sp.label, 72),
                    ev,
                    rcpt,
                    tok,
                    head(&sp.span_hash, 10)
                ));
            }
        }
        out
    }
}

/// The first `n` characters of `s`: a hand-edited span may hold a short or non-ASCII hash.
fn head(s: &str, n: usize) -> &str {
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
}
