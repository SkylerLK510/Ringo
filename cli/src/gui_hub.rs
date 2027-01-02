//! Unified GUI Control-Plane Facade (`ControlPlaneSnapshot`).
//!
//! Aggregates all backend surfaces Ringo's GPUI desktop app needs in one typed,
//! deterministic-revision snapshot:
//! - Git worktree & branch hub (`git worktree list --porcelain` + dirty/ahead-behind)
//! - Schedules hub (active/paused schedules, next due, OS timer backend)
//! - MCP server registry & approval status (`mcp_list::snapshot`)
//! - Billing & API cap status (`billing::snapshot`)
//! - Multi-provider quota & burn-rate forecast (`quota_monitor::snapshot`)
//! - Session attention inbox summary (`session_index::list_sessions`)
//! - 24h & 7d analytics headlines (`analytics::build_report`)
//! - Workspace targets (`workspace::json_snapshot`)
//!
//! Includes a deterministic SHA-256 `revision` hash (excluding `generated_at`) so the
//! GUI can skip redundant re-renders when state has not changed.

use crate::analytics::{self, AnalyticsQuery, Granularity, UsageTotals};
use crate::billing::{self, BillingSnapshot};
use crate::limits;
use crate::mcp_list::{self, McpSnapshot};
use crate::quota_monitor::{self, QuotaSnapshot};
use crate::schedules::{self, ScheduleStatus, TimerBackend};
use crate::session_index::{self, SessionIndexSnapshot, SessionQuery};
use crate::trace;
use crate::workspace;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use std::process::Command;

/// One git worktree discovered from `git worktree list --porcelain`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct GitWorktreeEntry {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub detached: bool,
    pub bare: bool,
    pub locked: bool,
    pub prunable: bool,
    pub is_main: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirty_files: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ahead: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behind: Option<u64>,
}

/// Summary of git worktrees and repository state for the GUI Worktrees & Diffs tab.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct GitWorktreeHub {
    pub repo: String,
    pub is_git_repo: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_branch: Option<String>,
    pub worktrees: Vec<GitWorktreeEntry>,
}

/// Summary of one scheduled job for the GUI Schedules tab.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ScheduleSummary {
    pub id: u64,
    pub agent: String,
    pub repo: String,
    pub status: String,
    pub cadence: String,
    pub run_count: u32,
    pub consecutive_failures: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_due_unix: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_unix: Option<i64>,
}

/// Schedules control-plane snapshot.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SchedulesHubSnapshot {
    pub timer_backend: String,
    pub total_count: usize,
    pub active_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earliest_global_due_unix: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_repo_due_in_secs: Option<i64>,
    pub schedules: Vec<ScheduleSummary>,
}

/// Lightweight 24h / 7d analytics headline embedded in the control-plane snapshot.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AnalyticsHeadline {
    pub last_24h: UsageTotals,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_24h_cache_hit_ratio: Option<f64>,
    pub last_7d: UsageTotals,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_7d_cache_hit_ratio: Option<f64>,
}

/// Unified snapshot of every backend domain for Ringo's GUI.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ControlPlaneSnapshot {
    /// Deterministic SHA-256 hex digest of the snapshot state (excluding `generated_at`).
    pub revision: String,
    pub generated_at: u64,
    pub repo: String,
    pub state_root: String,
    pub git_hub: GitWorktreeHub,
    pub schedules: SchedulesHubSnapshot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<McpSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing: Option<BillingSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing_error: Option<String>,
    pub quota: QuotaSnapshot,
    pub sessions: SessionIndexSnapshot,
    pub analytics: AnalyticsHeadline,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspaces: Option<Value>,
}

/// Collects a full `ControlPlaneSnapshot` for `repo` and `root`.
pub fn snapshot(root: &Path, repo: &Path, paused_mcp: &[String], external_mcp: &[String]) -> ControlPlaneSnapshot {
    let now = limits::unix_now();
    let git_hub = collect_git_worktree_hub(repo);
    let schedules = collect_schedules_hub(root, repo);
    let (mcp, mcp_error) = match mcp_list::snapshot(root, repo, paused_mcp, external_mcp) {
        Ok(s) => (Some(s), None),
        Err(e) => (None, Some(e)),
    };
    let (billing, billing_error) = match billing::snapshot(root) {
        Ok(s) => (Some(s), None),
        Err(e) => (None, Some(e)),
    };
    let quota = quota_monitor::snapshot(root);
    let sessions = session_index::list_sessions(
        root,
        &SessionQuery {
            limit: Some(50),
            ..Default::default()
        },
    );

    let rep_24h = analytics::build_report(
        root,
        &AnalyticsQuery {
            since_unix: Some(now.saturating_sub(86_400)),
            granularity: Granularity::Hourly,
            ..Default::default()
        },
    );
    let rep_7d = analytics::build_report(
        root,
        &AnalyticsQuery {
            since_unix: Some(now.saturating_sub(7 * 86_400)),
            granularity: Granularity::Daily,
            ..Default::default()
        },
    );
    let analytics_headline = AnalyticsHeadline {
        last_24h_cache_hit_ratio: rep_24h.totals.cache_hit_ratio(),
        last_24h: rep_24h.totals,
        last_7d_cache_hit_ratio: rep_7d.totals.cache_hit_ratio(),
        last_7d: rep_7d.totals,
    };

    let workspaces = workspace::json_snapshot(None, repo, root).ok();

    let mut snap = ControlPlaneSnapshot {
        revision: String::new(),
        generated_at: 0,
        repo: repo.display().to_string(),
        state_root: root.display().to_string(),
        git_hub,
        schedules,
        mcp,
        mcp_error,
        billing,
        billing_error,
        quota,
        sessions,
        analytics: analytics_headline,
        workspaces,
    };

    snap.revision = revision(&snap);
    snap.generated_at = now;
    snap
}

/// The hash of what a snapshot says, without the clock readings in it: two snapshots of one state share it.
fn revision(snap: &ControlPlaneSnapshot) -> String {
    let mut value = serde_json::to_value(snap).unwrap_or_default();
    drop_clock_readings(&mut value);
    trace::sha256_hex(value.to_string().as_bytes())
}

fn drop_clock_readings(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for key in [
                "revision",
                "generated_at",
                "resets_in_secs",
                "next_repo_due_in_secs",
                "projected_exhaustion_secs",
                "projected_exhaustion_unix",
            ] {
                map.remove(key);
            }
            map.values_mut().for_each(drop_clock_readings);
        }
        Value::Array(items) => items.iter_mut().for_each(drop_clock_readings),
        _ => {}
    }
}

/// Inspects git worktrees and branch/dirty status for `repo` (read-only, fast).
pub fn collect_git_worktree_hub(repo: &Path) -> GitWorktreeHub {
    let output = Command::new("git")
        .args(["-C", &repo.display().to_string(), "worktree", "list", "--porcelain"])
        .output();

    let Ok(out) = output else {
        return GitWorktreeHub {
            repo: repo.display().to_string(),
            is_git_repo: false,
            current_branch: None,
            worktrees: Vec::new(),
        };
    };
    if !out.status.success() {
        return GitWorktreeHub {
            repo: repo.display().to_string(),
            is_git_repo: false,
            current_branch: None,
            worktrees: Vec::new(),
        };
    }

    let raw = String::from_utf8_lossy(&out.stdout);
    let mut worktrees = parse_worktree_porcelain(&raw);

    // Enrich each non-bare worktree with lightweight dirty file count and ahead/behind counts.
    for wt in &mut worktrees {
        if wt.bare || !Path::new(&wt.path).is_dir() {
            continue;
        }
        if let Ok(st) = Command::new("git")
            .args(["-C", &wt.path, "status", "--porcelain=v1", "-uall"])
            .output()
            && st.status.success()
        {
            let count = String::from_utf8_lossy(&st.stdout)
                .lines()
                .filter(|l| !l.trim().is_empty())
                .count();
            wt.dirty_files = Some(count);
        }
        if let Ok(ab) = Command::new("git")
            .args(["-C", &wt.path, "rev-list", "--left-right", "--count", "@{u}...HEAD"])
            .output()
            && ab.status.success()
        {
            let text = String::from_utf8_lossy(&ab.stdout);
            let mut parts = text.split_whitespace();
            if let (Some(behind), Some(ahead)) = (
                parts.next().and_then(|s| s.parse::<u64>().ok()),
                parts.next().and_then(|s| s.parse::<u64>().ok()),
            ) {
                wt.behind = Some(behind);
                wt.ahead = Some(ahead);
            }
        }
    }

    let current_branch = Command::new("git")
        .args(["-C", &repo.display().to_string(), "rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());

    GitWorktreeHub {
        repo: repo.display().to_string(),
        is_git_repo: true,
        current_branch,
        worktrees,
    }
}

/// Parses `git worktree list --porcelain` output into structured entries.
pub fn parse_worktree_porcelain(raw: &str) -> Vec<GitWorktreeEntry> {
    let mut entries = Vec::new();
    let mut cur: Option<GitWorktreeEntry> = None;

    for line in raw.lines() {
        if line.trim().is_empty() {
            if let Some(e) = cur.take() {
                entries.push(e);
            }
            continue;
        }
        if let Some(path) = line.strip_prefix("worktree ") {
            if let Some(e) = cur.take() {
                entries.push(e);
            }
            let is_main = entries.is_empty();
            cur = Some(GitWorktreeEntry {
                path: path.to_string(),
                head_sha: None,
                branch: None,
                detached: false,
                bare: false,
                locked: false,
                prunable: false,
                is_main,
                dirty_files: None,
                ahead: None,
                behind: None,
            });
        } else if let Some(entry) = cur.as_mut() {
            if let Some(sha) = line.strip_prefix("HEAD ") {
                entry.head_sha = Some(sha.to_string());
            } else if let Some(branch) = line.strip_prefix("branch ") {
                entry.branch = Some(branch.strip_prefix("refs/heads/").unwrap_or(branch).to_string());
            } else if line == "detached" {
                entry.detached = true;
            } else if line == "bare" {
                entry.bare = true;
            } else if line == "locked" || line.starts_with("locked ") {
                entry.locked = true;
            } else if line == "prunable" || line.starts_with("prunable ") {
                entry.prunable = true;
            }
        }
    }
    if let Some(e) = cur.take() {
        entries.push(e);
    }
    entries
}

fn collect_schedules_hub(root: &Path, repo: &Path) -> SchedulesHubSnapshot {
    let timer_backend = format!("{:?}", TimerBackend::current()).to_lowercase();
    let Ok(store) = schedules::load_store(root) else {
        return SchedulesHubSnapshot {
            timer_backend,
            total_count: 0,
            active_count: 0,
            earliest_global_due_unix: None,
            next_repo_due_in_secs: None,
            schedules: Vec::new(),
        };
    };

    let earliest_global_due_unix = schedules::earliest_global_due(&store);
    let next_repo_due_in_secs = schedules::next_due_in(&store, repo);
    let mut active_count = 0usize;

    let schedules_list: Vec<ScheduleSummary> = store
        .schedules
        .iter()
        .map(|s| {
            if matches!(s.status, ScheduleStatus::Active) {
                active_count += 1;
            }
            ScheduleSummary {
                id: s.id,
                agent: s.agent.clone(),
                repo: s.repo.display().to_string(),
                status: s.status.label().to_string(),
                cadence: s.cadence.describe(),
                run_count: s.runs_finished,
                consecutive_failures: s.consecutive_failures,
                next_due_unix: Some(s.due_at),
                last_run_unix: s.last_fired_at,
            }
        })
        .collect();

    SchedulesHubSnapshot {
        timer_backend,
        total_count: schedules_list.len(),
        active_count,
        earliest_global_due_unix,
        next_repo_due_in_secs,
        schedules: schedules_list,
    }
}

/// Compact human-readable summary for `ringo hub`.
pub fn format_summary(snap: &ControlPlaneSnapshot) -> String {
    let mut lines = vec![format!(
        "Ringo Control-Plane Hub (rev {})",
        &snap.revision[..12.min(snap.revision.len())]
    )];
    lines.push(format!(
        "  Git:       {} ({} worktrees, branch {})",
        snap.git_hub.repo,
        snap.git_hub.worktrees.len(),
        snap.git_hub.current_branch.as_deref().unwrap_or("n/a")
    ));
    lines.push(format!(
        "  Sessions:  {} total · {} pinned · {} archived",
        snap.sessions.total_sessions, snap.sessions.pinned_count, snap.sessions.archived_count
    ));
    lines.push(format!(
        "  Quota:     recommended={} · any_exhausted={}",
        snap.quota.recommended_provider.as_deref().unwrap_or("none"),
        snap.quota.any_exhausted
    ));
    lines.push(format!(
        "  24h Usage: {} turns · {} tokens · est. ${:.4}",
        snap.analytics.last_24h.turns,
        snap.analytics.last_24h.total_tokens,
        snap.analytics.last_24h.estimated_api_cost_usd
    ));
    if let Some(mcp) = &snap.mcp {
        lines.push(format!(
            "  MCP:       {} active · {} pending approval · {} refused",
            mcp.active_count, mcp.pending_approval_count, mcp.refused_count
        ));
    }
    lines.push(format!(
        "  Schedules: {} active / {} total (backend: {})",
        snap.schedules.active_count, snap.schedules.total_count, snap.schedules.timer_backend
    ));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_git_worktree_porcelain_output() {
        let sample = "\
worktree /Users/dev/Ringo/repo
HEAD 0761ba6000000000000000000000000000000000
branch refs/heads/main

worktree /Users/dev/Ringo/worktrees/gui-backend-tools
HEAD 1111111000000000000000000000000000000000
branch refs/heads/feat/gui-backend-tools
locked reason here

worktree /tmp/detached
HEAD 2222222000000000000000000000000000000000
detached
prunable gitdir file points to non-existent location
";
        let list = parse_worktree_porcelain(sample);
        assert_eq!(list.len(), 3);
        assert!(list[0].is_main);
        assert_eq!(list[0].branch.as_deref(), Some("main"));
        assert!(!list[1].is_main);
        assert!(list[1].locked);
        assert_eq!(list[1].branch.as_deref(), Some("feat/gui-backend-tools"));
        assert!(list[2].detached);
        assert!(list[2].prunable);
    }

    #[test]
    fn snapshot_produces_deterministic_revision_hash() {
        let dir = std::env::temp_dir().join(format!("ringo-hub-{}", crate::task::request_id()));
        let state = dir.join("state");
        let repo = dir.join("repo");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&repo).unwrap();

        let s1 = snapshot(&state, &repo, &[], &[]);
        let mut s2 = snapshot(&state, &repo, &[], &[]);
        s2.quota.generated_at += 60;
        s2.sessions.generated_at += 60;
        s2.revision = revision(&s2);
        assert_eq!(s1.revision.len(), 64);
        assert_eq!(s1.revision, s2.revision);
        assert!(!s1.git_hub.is_git_repo);
        assert!(s1.billing.is_some());
        assert!(s1.mcp.is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
