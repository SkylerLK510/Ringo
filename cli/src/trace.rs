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
}
