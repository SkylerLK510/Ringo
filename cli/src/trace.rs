//! Structured thread lineage, subagent tracing, and per-agent conversation coverage.
//!
//! Every finished turn is recorded with a cross-restart `uid` (`e{epoch}-#{shell_id}`), its provider
//! `thread_id`, any `parent_thread_id` it split from (on compaction, `/handoff`, or lost-session retry),
//! its lane (`shared` vs `separate:<agent>`), subagent spans, and touched/read files.
//!
//! This gives Ringo:
//! 1. Durable, inspectable thread traceability (`/trace` and `/context`).
//! 2. Exact per-agent conversation coverage (live thread vs. carried history vs. unheard peer turns).
//! 3. Structured metadata for compaction handoffs (`<thread_lineage>` and `<coverage_index>`) so
//!    omitted middle turns stay navigable without fragile prose parsing.

use crate::parse::short;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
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
    pub carried_turns: usize,
    pub unheard_peer_turns: usize,
    pub coverage_pct: u8,
}

impl CoverageSummary {
    pub fn short_label(&self) -> String {
        let thread = self
            .active_thread
            .as_deref()
            .map(short_thread_id)
            .unwrap_or("fresh");
        let gens = if self.thread_generations > 1 {
            format!(" gen {}", self.thread_generations)
        } else {
            String::new()
        };
        if self.total_lane_turns == 0 {
            return format!("thread {thread}{gens} · 0 turns");
        }
        let unheard = if self.unheard_peer_turns > 0 {
            format!(" · {} unheard", self.unheard_peer_turns)
        } else {
            String::new()
        };
        format!(
            "thread {thread}{gens} · {}% coverage ({}/{} turns{unheard})",
            self.coverage_pct,
            self.total_lane_turns.saturating_sub(self.unheard_peer_turns),
            self.total_lane_turns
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

    /// Upserts a turn trace in memory and appends it to `dir/trace.jsonl`.
    pub fn record_turn(&mut self, trace: TurnTrace, dir: &Path) {
        if let Some(slot) = self.turns.iter_mut().find(|t| t.uid == trace.uid) {
            *slot = trace.clone();
        } else {
            self.turns.push(trace.clone());
        }
        let path = dir.join(TRACE_FILE);
        if let Ok(line) = serde_json::to_string(&trace)
            && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path)
        {
            let _ = writeln!(f, "{line}");
        }
    }

    pub fn record_split(
        &mut self,
        agent: &str,
        from_thread: Option<String>,
        to_thread: Option<String>,
        at_turn_uid: String,
        reason: impl Into<String>,
    ) {
        let reason = reason.into();
        if self.edges.last().is_some_and(|e| {
            e.agent == agent && e.at_turn_uid == at_turn_uid && e.reason == reason && e.from_thread == from_thread
        }) {
            return;
        }
        self.edges.push(ThreadEdge {
            agent: agent.to_string(),
            from_thread,
            to_thread,
            at_turn_uid,
            reason,
        });
    }

    /// Loads persisted turn traces from `dir/trace.jsonl` if present.
    pub fn load_from_dir(dir: &Path) -> Option<Self> {
        let text = fs::read_to_string(dir.join(TRACE_FILE)).ok()?;
        let mut log = Self::new();
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            if let Ok(turn) = serde_json::from_str::<TurnTrace>(line) {
                log.epoch = log.epoch.max(turn.epoch);
                if let Some(slot) = log.turns.iter_mut().find(|t| t.uid == turn.uid) {
                    *slot = turn;
                } else {
                    log.turns.push(turn);
                }
            }
        }
        (!log.turns.is_empty()).then_some(log)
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
            if t.agent == agent {
                if let Some(tid) = t.thread_id.as_deref() {
                    threads.insert(tid);
                    if active_thread == Some(tid) {
                        live_thread_turns += 1;
                    }
                }
            }
        }
        if let Some(tid) = active_thread {
            threads.insert(tid);
        }
        let splits = self.edges.iter().filter(|e| e.agent == agent).count();
        let thread_generations = threads.len().max(if active_thread.is_some() { 1 } else { 0 }).max(splits);
        let carried_turns = total_lane_turns.saturating_sub(live_thread_turns + unheard_peer_turns);
        let covered = total_lane_turns.saturating_sub(unheard_peer_turns);
        let coverage_pct = if total_lane_turns == 0 {
            100
        } else {
            ((covered * 100) / total_lane_turns).min(100) as u8
        };
        CoverageSummary {
            agent: agent.to_string(),
            active_thread: active_thread.map(str::to_string),
            thread_generations,
            total_lane_turns,
            live_thread_turns,
            carried_turns,
            unheard_peer_turns,
            coverage_pct,
        }
    }

    /// Compact, model-readable `<thread_lineage>` block prepended to fresh handoff records.
    pub fn render_lineage_header(
        &self,
        agent: &str,
        active_thread: Option<&str>,
        separate: bool,
        inline_turn_count: usize,
        omitted_turn_count: usize,
    ) -> String {
        let cov = self.coverage_for(agent, active_thread, separate, 0);
        let mode = if separate { "separate" } else { "shared" };
        let mut lines = vec![format!(
            "<thread_lineage epoch=\"{}\" lane=\"{mode}\" agent=\"{agent}\" generations=\"{}\" turns_total=\"{}\" inline=\"{inline_turn_count}\" omitted=\"{omitted_turn_count}\">",
            self.epoch.max(1),
            cov.thread_generations.max(1),
            cov.total_lane_turns.max(inline_turn_count + omitted_turn_count),
        )];
        let recent_edges: Vec<&ThreadEdge> = self
            .edges
            .iter()
            .filter(|e| e.agent == agent || !separate)
            .rev()
            .take(4)
            .collect();
        for edge in recent_edges.into_iter().rev() {
            let from = edge.from_thread.as_deref().map(short_thread_id).unwrap_or("none");
            let to = edge.to_thread.as_deref().map(short_thread_id).unwrap_or("fresh");
            lines.push(format!(
                "  split at {}: {} {} -> {} ({})",
                edge.at_turn_uid, edge.agent, from, to, edge.reason
            ));
        }
        lines.push("</thread_lineage>".into());
        lines.join("\n")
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
            let Some(t) = self
                .turns
                .iter()
                .rev()
                .find(|t| t.epoch == self.epoch && t.shell_id == id)
            else {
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
                    format!(" · {} file{}", t.files_changed.len(), if t.files_changed.len() == 1 { "" } else { "s" })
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

pub fn short_thread_id(id: &str) -> &str {
    if id.len() <= 10 {
        id
    } else {
        &id[..10]
    }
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
    fn coverage_tracks_live_carried_and_unheard_turns_across_splits() {
        let dir = std::env::temp_dir().join(format!("ringo-trace-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let mut log = TraceLog::new();
        log.record_turn(sample_turn(1, 1, "claude", "thr-1111111111", "add tracing"), &dir);
        log.record_turn(sample_turn(1, 2, "codex", "thr-codex-1", "review tracing"), &dir);
        log.record_split(
            "claude",
            Some("thr-1111111111".into()),
            Some("thr-2222222222".into()),
            "e1-#3".into(),
            "adaptive_compaction",
        );
        let mut t3 = sample_turn(1, 3, "claude", "thr-2222222222", "polish compaction");
        t3.parent_thread_id = Some("thr-1111111111".into());
        t3.started_fresh = true;
        log.record_turn(t3, &dir);

        let cov = log.coverage_for("claude", Some("thr-2222222222"), false, 1);
        assert_eq!(cov.total_lane_turns, 3);
        assert_eq!(cov.live_thread_turns, 1);
        assert_eq!(cov.unheard_peer_turns, 1);
        assert_eq!(cov.thread_generations, 2);
        assert_eq!(cov.coverage_pct, 66);

        let index = log.render_coverage_index(&[1, 2], 1000);
        assert!(index.contains("<coverage_index"));
        assert!(index.contains("e1-#1 (claude, done)"));
        assert!(index.contains("e1-#2 (codex, done)"));

        let loaded = TraceLog::load_from_dir(&dir).expect("trace.jsonl should reload");
        assert_eq!(loaded.turns.len(), 3);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trace_view_formats_lineage_splits_and_coverage() {
        let dir = std::env::temp_dir().join(format!("ringo-trace-view-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let mut log = TraceLog::new();
        log.record_turn(sample_turn(1, 1, "claude", "abcdef1234567890", "fix parser"), &dir);
        log.record_split(
            "claude",
            Some("abcdef1234567890".into()),
            None,
            "e1-#2".into(),
            "manual_compact",
        );
        let mut active = HashMap::new();
        active.insert("claude", "abcdef1234567890");
        let unheard = HashMap::new();
        let view = log.format_trace_view(&["claude"], &active, &unheard, false);
        assert!(view.contains("Thread trace & conversation coverage"));
        assert!(view.contains("100% coverage"));
        assert!(view.contains("manual_compact"));
        let _ = fs::remove_dir_all(&dir);
    }
}
