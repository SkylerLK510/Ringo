//! Receipt-based routing and statistics: reads `ringo check` receipts from Ringo's state directory,
//! computes verified pass rates and priced mean costs per author and task kind, and powers `/stats`,
//! `@auto`, and keypress-gated limit-hit handoff offers in the TUI.
//!
//! Guardrails:
//! - Backward-compatible with `ringo.check/1` and `ringo.check/2` receipts.
//! - Excludes demo receipts, `blocked`, and `unverified` verdicts.
//! - Never coerces missing or unpriced cost to `$0.00`.
//! - Hides groups with fewer than `MIN_RECEIPTS_FOR_STATS` (5) receipts.
//! - `@auto` requires at least `MIN_RECEIPTS_FOR_AUTO` (20) receipts before departing from the owner's default agent.

use crate::Agent;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::UNIX_EPOCH;

pub const MIN_RECEIPTS_FOR_STATS: usize = 5;
pub const MIN_RECEIPTS_FOR_AUTO: usize = 20;
const MAX_RECEIPT_BYTES: u64 = 262_144;

fn normalize_repo(repo: &str) -> String {
    let trimmed = repo.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(canon) = fs::canonicalize(trimmed) {
        return canon.to_string_lossy().into_owned();
    }
    trimmed.trim_end_matches('/').to_string()
}

fn sanitize_display(s: &str) -> String {
    s.chars().filter(|&c| !c.is_control()).collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReceiptRecord {
    pub repo: String,
    pub author: String,
    pub author_model: Option<String>,
    pub task_kind: String,
    pub passed: bool,
    pub cost_usd: Option<f64>,
    /// Subscription-native cost-weighted usage (`W`). Missing stays `None`; never coerced to `0.0`.
    pub cost_w: Option<f64>,
    pub cost_unit: Option<String>,
    pub created_unix: Option<u64>,
    pub dir_name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GroupStats {
    pub author: String,
    pub task_kind: String,
    pub n: usize,
    pub passed: usize,
    pub pass_rate: f64,
    pub priced_n: usize,
    pub unpriced_n: usize,
    pub mean_cost_usd: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AutoDecision {
    pub agent: Agent,
    pub reason: String,
    pub used_default: bool,
    pub sample_size: usize,
    pub scope: &'static str,
}

/// Loads all valid, non-demo, decided (`done` / `not_done` / `needs_attention`) receipts from `<state_root>/checks`.
pub fn load_receipts(checks_dir: &Path) -> Vec<ReceiptRecord> {
    let Ok(root_meta) = fs::symlink_metadata(checks_dir) else {
        return Vec::new();
    };
    if !root_meta.file_type().is_dir() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(checks_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Ok(dir_meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !dir_meta.file_type().is_dir() {
            continue;
        }
        let path = entry.path().join("receipt.json");
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() || meta.len() > MAX_RECEIPT_BYTES {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if let Some(mut rec) = parse_receipt(&val) {
            rec.dir_name = entry.file_name().to_string_lossy().into_owned();
            if rec.created_unix.is_none() {
                rec.created_unix = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs());
            }
            out.push(rec);
        }
    }
    out.sort_by(|a, b| {
        a.created_unix
            .unwrap_or(0)
            .cmp(&b.created_unix.unwrap_or(0))
            .then_with(|| a.dir_name.cmp(&b.dir_name))
    });
    out
}

pub fn parse_receipt(val: &Value) -> Option<ReceiptRecord> {
    let schema = val.get("schema").and_then(Value::as_str)?;
    if schema != "ringo.check/1" && schema != "ringo.check/2" {
        return None;
    }
    if val.get("demo").is_some() {
        return None;
    }
    let verdict = val.get("verdict").and_then(Value::as_str)?;
    let passed = match verdict {
        "done" | "pass" => true,
        "not_done" | "needs_attention" | "fail" => false,
        _ => return None, // blocked, unverified, unknown excluded
    };
    let author = val.get("author").and_then(Value::as_str)?.trim().to_ascii_lowercase();
    if author.is_empty() || author == "unknown" {
        return None;
    }
    let repo = normalize_repo(val.get("repo").and_then(Value::as_str).unwrap_or(""));
    let author_model = val
        .get("author_model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let task_kind = val
        .get("task_kind")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_ascii_lowercase();
    let cost_usd = extract_author_cost(val);
    let cost_w = extract_author_w(val);
    let created_unix = val
        .get("created_unix")
        .and_then(Value::as_u64)
        .or_else(|| val.get("created").and_then(Value::as_u64));
    Some(ReceiptRecord {
        repo,
        author,
        author_model,
        task_kind,
        passed,
        cost_usd,
        cost_w,
        cost_unit: val.get("author_cost_unit").and_then(Value::as_str).map(str::to_owned),
        created_unix,
        dir_name: String::new(),
    })
}

fn extract_author_cost(val: &Value) -> Option<f64> {
    // Only use explicit author turn cost, never reviewer cost (`cost.cost_usd` is the reviewer's cost).
    let usd = val.get("author_cost_usd").and_then(Value::as_f64)?;
    if usd.is_finite() && usd >= 0.0 { Some(usd) } else { None }
}

fn extract_author_w(val: &Value) -> Option<f64> {
    let w = val.get("author_cost_w").and_then(Value::as_f64)?;
    if w.is_finite() && w >= 0.0 { Some(w) } else { None }
}

/// Discounted UCB over chronologically sorted receipts. `gamma` is the per-receipt decay (default 0.95).
/// Missing cost/`W` is never treated as zero: if any competing receipt is unpriced, ranking uses pass rate only.
pub fn select_auto_ducb(
    receipts: &[ReceiptRecord],
    repo: Option<&str>,
    task_kind: &str,
    default_agent: Agent,
    gamma: f64,
) -> AutoDecision {
    let mut ordered = receipts.to_vec();
    ordered.sort_by(|a, b| {
        a.created_unix
            .unwrap_or(0)
            .cmp(&b.created_unix.unwrap_or(0))
            .then_with(|| a.dir_name.cmp(&b.dir_name))
    });
    let target = repo.map(normalize_repo);
    let pool: Vec<&ReceiptRecord> = ordered
        .iter()
        .filter(|r| target.as_deref().is_none_or(|rp| normalize_repo(&r.repo) == rp))
        .filter(|r| task_kind == "unknown" || r.task_kind == task_kind || r.task_kind == "unknown")
        .collect();
    if pool.len() < MIN_RECEIPTS_FOR_AUTO {
        return AutoDecision {
            agent: default_agent,
            reason: format!(
                "ducb -> {} (default: {} receipts < {MIN_RECEIPTS_FOR_AUTO} minimum)",
                default_agent.name(),
                pool.len()
            ),
            used_default: true,
            sample_size: pool.len(),
            scope: "default",
        };
    }
    let gamma = if gamma.is_finite() && gamma > 0.0 && gamma <= 1.0 {
        gamma
    } else {
        0.95
    };
    let t = pool.len() - 1;
    let mut weight: BTreeMap<String, f64> = BTreeMap::new();
    let mut reward: BTreeMap<String, f64> = BTreeMap::new();
    let mut cost_sum: BTreeMap<String, f64> = BTreeMap::new();
    let mut total = 0.0;
    for (i, rec) in pool.iter().enumerate() {
        let w = gamma.powi((t - i) as i32);
        total += w;
        *weight.entry(rec.author.clone()).or_insert(0.0) += w;
        *reward.entry(rec.author.clone()).or_insert(0.0) += w * if rec.passed { 1.0 } else { 0.0 };
        if let Some(cost) = rec.cost_w {
            *cost_sum.entry(rec.author.clone()).or_insert(0.0) += w * cost;
        }
    }
    let unit = pool[0].cost_unit.as_deref();
    let all_priced = matches!(unit, Some("codex_credits" | "claude_weighted_tokens"))
        && pool.iter().all(|r| {
            r.cost_unit.as_deref() == unit
                && r.cost_w.is_some_and(|v| v.is_finite() && v > 0.0)
                && (unit != Some("claude_weighted_tokens")
                    || (r.author_model.is_some() && r.author_model == pool[0].author_model))
        });
    let mut best: Option<(String, f64, f64)> = None;
    for (author, n_w) in &weight {
        if *n_w <= 0.0 {
            continue;
        }
        let mean = reward.get(author).copied().unwrap_or(0.0) / n_w;
        let bonus = if total > 1.0 {
            (2.0 * total.ln() / n_w).sqrt()
        } else {
            1.0
        };
        let score = if all_priced {
            let mean_w = cost_sum.get(author).copied().unwrap_or(0.0) / n_w;
            // Never treat missing W as 0; this branch runs only when every receipt has W.
            if mean_w > 0.0 {
                mean / mean_w + bonus
            } else {
                mean + bonus
            }
        } else {
            mean + bonus
        };
        let take = match &best {
            None => true,
            Some((best_author, best_score, best_mean)) => {
                score > *best_score
                    || ((score - *best_score).abs() < 1e-12 && mean > *best_mean)
                    || ((score - *best_score).abs() < 1e-12
                        && (mean - *best_mean).abs() < 1e-12
                        && author < best_author)
            }
        };
        if take {
            best = Some((author.clone(), score, mean));
        }
    }
    let Some((author, _, mean)) = best else {
        return AutoDecision {
            agent: default_agent,
            reason: format!("ducb -> {} (default: no scored authors)", default_agent.name()),
            used_default: true,
            sample_size: pool.len(),
            scope: "default",
        };
    };
    let agent = Agent::from_name(&author).unwrap_or(default_agent);
    AutoDecision {
        agent,
        reason: format!(
            "ducb -> {} ({:.0}% discounted pass, n={}, gamma={gamma}; {})",
            agent.name(),
            mean * 100.0,
            pool.len(),
            if all_priced { "W priced" } else { "cost unpriced" }
        ),
        used_default: agent == default_agent,
        sample_size: pool.len(),
        scope: if repo.is_some() { "repo" } else { "global" },
    }
}

/// Computes per-(author, task_kind) stats, hiding any group with fewer than `min_receipts` receipts.
pub fn compute_stats(receipts: &[ReceiptRecord], repo: Option<&str>, min_receipts: usize) -> Vec<GroupStats> {
    let target = repo.map(normalize_repo);
    let mut buckets: BTreeMap<(String, String), Vec<&ReceiptRecord>> = BTreeMap::new();
    for rec in receipts {
        if let Some(ref target_repo) = target
            && normalize_repo(&rec.repo) != *target_repo
        {
            continue;
        }
        buckets
            .entry((rec.author.clone(), rec.task_kind.clone()))
            .or_default()
            .push(rec);
    }
    let mut stats = Vec::new();
    for ((author, task_kind), rows) in buckets {
        let n = rows.len();
        if n < min_receipts {
            continue;
        }
        let passed = rows.iter().filter(|r| r.passed).count();
        let priced: Vec<f64> = rows.iter().filter_map(|r| r.cost_usd).collect();
        let priced_n = priced.len();
        let unpriced_n = n - priced_n;
        let mean_cost_usd = if priced_n > 0 {
            Some(priced.iter().sum::<f64>() / priced_n as f64)
        } else {
            None
        };
        stats.push(GroupStats {
            author,
            task_kind,
            n,
            passed,
            pass_rate: passed as f64 / n as f64,
            priced_n,
            unpriced_n,
            mean_cost_usd,
        });
    }
    stats
}

/// Formats `/stats` output for the terminal.
pub fn format_stats(receipts: &[ReceiptRecord], repo: Option<&str>, min_receipts: usize) -> String {
    let target = repo.map(normalize_repo);
    let repo_total = target.as_deref().map_or(receipts.len(), |r| {
        receipts.iter().filter(|x| normalize_repo(&x.repo) == r).count()
    });
    let rows = compute_stats(receipts, repo, min_receipts);
    let mut lines = Vec::new();
    if let Some(r) = repo {
        let clean_repo = sanitize_display(r);
        lines.push(format!(
            "  receipt stats for {clean_repo} ({repo_total} decided receipt{}, min {min_receipts} per group):",
            if repo_total == 1 { "" } else { "s" }
        ));
    } else {
        lines.push(format!(
            "  receipt stats ({repo_total} decided receipt{}, min {min_receipts} per group):",
            if repo_total == 1 { "" } else { "s" }
        ));
    }
    if rows.is_empty() {
        lines.push(format!(
            "  not enough receipts yet (need at least {min_receipts} per author/task_kind; @auto activates at {MIN_RECEIPTS_FOR_AUTO})."
        ));
        return lines.join("\n");
    }
    for row in rows {
        let pct = row.pass_rate * 100.0;
        let cost_part = match (row.mean_cost_usd, row.unpriced_n) {
            (Some(mean), 0) => format!("author mean ${mean:.4} (priced n={})", row.priced_n),
            (Some(mean), u) => format!("author mean ${mean:.4} (priced n={}, unpriced n={u})", row.priced_n),
            (None, u) => format!("author cost unpriced (n={u})"),
        };
        lines.push(format!(
            "  {:<8} {:<8} {:>5.1}% pass ({}/{}, n={})  {cost_part}",
            sanitize_display(&row.author),
            sanitize_display(&row.task_kind),
            pct,
            row.passed,
            row.n,
            row.n
        ));
    }
    lines.join("\n")
}

/// Infers a coarse `task_kind` from an `@auto` prompt when obvious; otherwise `"unknown"`.
pub fn infer_prompt_task_kind(prompt: &str) -> &'static str {
    let lower = prompt.to_ascii_lowercase();
    let has_docs = lower.contains("readme")
        || lower.contains("docs")
        || lower.contains("documentation")
        || lower.contains("markdown");
    let has_tests = lower.contains("unit test") || lower.contains("test suite") || lower.contains("add tests");
    let has_config = lower.contains("cargo.toml")
        || lower.contains("pyproject.toml")
        || lower.contains("workflow")
        || lower.contains("ci config");
    match (has_docs, has_tests, has_config) {
        (true, false, false) => "docs",
        (false, true, false) => "tests",
        (false, false, true) => "config",
        _ => "unknown",
    }
}

/// Chooses the best available agent for `@auto` using verified receipts.
///
/// Rules (kept in exact parity with `src/routing.py`):
/// - Excludes agents in `exhausted` and filters receipts to eligible `candidates`.
/// - With a repo, only that repo's receipts count (fewer than `MIN_RECEIPTS_FOR_AUTO`: the default); without one, all.
/// - Within the chosen scope, stratifies by `task_kind` when `task_kind != "unknown"` and that slice has
///   `>= MIN_RECEIPTS_FOR_AUTO` receipts (and at least one candidate with `>= MIN_RECEIPTS_FOR_STATS`).
/// - With `< MIN_RECEIPTS_FOR_AUTO` receipts, no candidate with `>= MIN_RECEIPTS_FOR_STATS`, or a best
///   historical pass rate of `0%`, returns `default_agent` (or first non-exhausted available agent).
/// - It moves away from the default only when the default has its own `>= MIN_RECEIPTS_FOR_STATS` receipts to
///   compare against: an agent with any history never beats a default that has none.
/// - When every competing candidate has fully priced `author_cost_usd` receipts with positive mean cost,
///   ranks by verified pass rate per dollar (`pass_rate / mean_cost_usd`); otherwise ranks by verified pass rate.
pub fn choose_auto_agent(
    receipts: &[ReceiptRecord],
    available: &[Agent],
    exhausted: &[Agent],
    default_agent: Agent,
    repo: Option<&str>,
    task_kind: &str,
) -> AutoDecision {
    let plan_can = available.iter().any(|a| !crate::billing::bills_api(a.name()));
    let candidates: Vec<Agent> = available
        .iter()
        .copied()
        .filter(|a| !exhausted.contains(a))
        .filter(|a| !plan_can || !crate::billing::bills_api(a.name()))
        .collect();
    if candidates.is_empty() {
        return AutoDecision {
            agent: default_agent,
            reason: format!(
                "@auto -> {} (all configured agents appear at their limit; keeping default)",
                default_agent.name()
            ),
            used_default: true,
            sample_size: 0,
            scope: "default",
        };
    }
    let fallback = if candidates.contains(&default_agent) {
        default_agent
    } else {
        candidates[0]
    };

    let candidate_names: Vec<&str> = candidates.iter().map(|a| a.name()).collect();
    let global_pool: Vec<&ReceiptRecord> = receipts
        .iter()
        .filter(|r| candidate_names.contains(&r.author.as_str()))
        .collect();
    let target_repo = repo.map(normalize_repo);
    let repo_pool: Vec<&ReceiptRecord> = target_repo
        .as_deref()
        .map(|rp| {
            global_pool
                .iter()
                .copied()
                .filter(|r| normalize_repo(&r.repo) == rp)
                .collect()
        })
        .unwrap_or_default();

    // In a repo only its own receipts count: another project's results say little about this one.
    let (pool, scope) = if target_repo.is_some() && repo_pool.len() >= MIN_RECEIPTS_FOR_AUTO {
        (repo_pool, "repo")
    } else if target_repo.is_none() && global_pool.len() >= MIN_RECEIPTS_FOR_AUTO {
        (global_pool, "global")
    } else {
        let have = if target_repo.is_some() {
            repo_pool.len()
        } else {
            global_pool.len()
        };
        return AutoDecision {
            agent: fallback,
            reason: format!(
                "@auto -> {} (default: {have} receipts < {MIN_RECEIPTS_FOR_AUTO} minimum)",
                fallback.name()
            ),
            used_default: true,
            sample_size: have,
            scope: "default",
        };
    };

    let (stratified, used_kind) = if task_kind != "unknown" {
        let kind_rows: Vec<&ReceiptRecord> = pool.iter().copied().filter(|r| r.task_kind == task_kind).collect();
        let has_eligible = candidates
            .iter()
            .any(|a| kind_rows.iter().filter(|r| r.author == a.name()).count() >= MIN_RECEIPTS_FOR_STATS);
        if kind_rows.len() >= MIN_RECEIPTS_FOR_AUTO && has_eligible {
            (kind_rows, task_kind)
        } else {
            (pool, "all")
        }
    } else {
        (pool, "all")
    };

    struct Scored {
        agent: Agent,
        n: usize,
        pass_rate: f64,
        priced_n: usize,
        mean_cost: Option<f64>,
    }
    let mut scored = Vec::new();
    for &agent in &candidates {
        let rows: Vec<&ReceiptRecord> = stratified
            .iter()
            .copied()
            .filter(|r| r.author == agent.name())
            .collect();
        if rows.len() < MIN_RECEIPTS_FOR_STATS {
            continue;
        }
        let passed = rows.iter().filter(|r| r.passed).count();
        let priced: Vec<f64> = rows.iter().filter_map(|r| r.cost_usd).collect();
        let mean_cost = if priced.len() == rows.len() && !priced.is_empty() {
            let m = priced.iter().sum::<f64>() / priced.len() as f64;
            (m > 0.0).then_some(m)
        } else {
            None
        };
        scored.push(Scored {
            agent,
            n: rows.len(),
            pass_rate: passed as f64 / rows.len() as f64,
            priced_n: priced.len(),
            mean_cost,
        });
    }

    if scored.is_empty() {
        return AutoDecision {
            agent: fallback,
            reason: format!(
                "@auto -> {} (default: no available agent has >= {MIN_RECEIPTS_FOR_STATS} receipts in {scope} pool)",
                fallback.name()
            ),
            used_default: true,
            sample_size: stratified.len(),
            scope,
        };
    }

    let all_priced = scored.iter().all(|s| s.priced_n == s.n && s.mean_cost.is_some());
    scored.sort_by(|a, b| {
        let score = |s: &Scored| {
            if all_priced {
                s.pass_rate / s.mean_cost.unwrap()
            } else {
                s.pass_rate
            }
        };
        score(b)
            .partial_cmp(&score(a))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                b.pass_rate
                    .partial_cmp(&a.pass_rate)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| b.n.cmp(&a.n))
            .then_with(|| a.agent.name().cmp(b.agent.name()))
    });

    let best = &scored[0];
    if best.agent != fallback && !scored.iter().any(|s| s.agent == fallback) {
        return AutoDecision {
            agent: fallback,
            reason: format!(
                "@auto -> {} (default: it has < {MIN_RECEIPTS_FOR_STATS} receipts in {scope}/{used_kind} to compare with {})",
                fallback.name(),
                best.agent.name()
            ),
            used_default: true,
            sample_size: best.n,
            scope,
        };
    }
    if best.pass_rate <= 0.0 {
        return AutoDecision {
            agent: fallback,
            reason: format!(
                "@auto -> {} (default: best historical pass rate is 0% in {scope}/{used_kind}; keeping default)",
                fallback.name()
            ),
            used_default: true,
            sample_size: best.n,
            scope,
        };
    }
    let pct = best.pass_rate * 100.0;
    let reason = if all_priced {
        let mean = best.mean_cost.unwrap();
        format!(
            "@auto -> {} ({pct:.0}% pass at ${mean:.4}/turn, n={}, {scope}/{used_kind})",
            best.agent.name(),
            best.n
        )
    } else {
        format!(
            "@auto -> {} ({pct:.0}% pass, n={}, {scope}/{used_kind}; cost unpriced)",
            best.agent.name(),
            best.n
        )
    };
    AutoDecision {
        agent: best.agent,
        reason,
        used_default: false,
        sample_size: best.n,
        scope,
    }
}

/// Picks the next-best available agent when `limited` hits a plan/rate limit.
/// Returns `None` when no other agent with room is configured.
pub fn next_best_after_limit(
    receipts: &[ReceiptRecord],
    available: &[Agent],
    limited: Agent,
    exhausted: &[Agent],
    repo: Option<&str>,
) -> Option<(Agent, String)> {
    let mut blocked = exhausted.to_vec();
    if !blocked.contains(&limited) {
        blocked.push(limited);
    }
    // Only agents that share the conversation can take a handoff (grok works in its own copy).
    let remaining: Vec<Agent> = available
        .iter()
        .copied()
        .filter(|a| !blocked.contains(a) && a.spec().read)
        .collect();
    let default_next = *remaining.first()?;
    let decision = choose_auto_agent(receipts, &remaining, &[], default_next, repo, "unknown");
    Some((decision.agent, decision.reason))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rec(repo: &str, author: &str, kind: &str, passed: bool, cost: Option<f64>) -> ReceiptRecord {
        ReceiptRecord {
            repo: repo.into(),
            author: author.into(),
            author_model: None,
            task_kind: kind.into(),
            passed,
            cost_usd: cost,
            cost_w: None,
            cost_unit: None,
            created_unix: None,
            dir_name: String::new(),
        }
    }

    #[test]
    fn parses_v1_and_v2_and_excludes_demo_and_blocked() {
        let v1 = json!({
            "schema": "ringo.check/1",
            "repo": "/repo/a",
            "author": "claude",
            "verdict": "done",
            "author_cost_usd": 0.12,
            "cost": {"cost_usd": 0.99, "unpriced_calls": 0}
        });
        let r1 = parse_receipt(&v1).unwrap();
        assert_eq!(r1.task_kind, "unknown");
        assert!(r1.passed);
        // Uses author_cost_usd, never reviewer cost.cost_usd
        assert_eq!(r1.cost_usd, Some(0.12));

        let v2_reviewer_only = json!({
            "schema": "ringo.check/2",
            "repo": "/repo/a",
            "author": "codex",
            "task_kind": "tests",
            "verdict": "needs_attention",
            "cost": {"cost_usd": 0.05, "unpriced_calls": 0}
        });
        let r2 = parse_receipt(&v2_reviewer_only).unwrap();
        assert_eq!(r2.task_kind, "tests");
        assert!(!r2.passed);
        assert_eq!(r2.cost_usd, None); // reviewer cost must not be treated as author cost

        let demo = json!({
            "schema": "ringo.check/2",
            "demo": "example",
            "author": "claude",
            "verdict": "done"
        });
        assert!(parse_receipt(&demo).is_none());

        let blocked = json!({
            "schema": "ringo.check/2",
            "author": "claude",
            "verdict": "blocked"
        });
        assert!(parse_receipt(&blocked).is_none());
    }

    #[test]
    fn auto_keeps_default_when_best_agent_has_zero_pass_rate() {
        let claude = Agent::from_name("claude").unwrap();
        let codex = Agent::from_name("codex").unwrap();
        let recs: Vec<_> = ["claude", "codex"]
            .iter()
            .flat_map(|a| (0..10).map(move |_| rec("/r", a, "code", false, Some(0.05))))
            .collect();
        let decision = choose_auto_agent(&recs, &[claude, codex], &[], claude, Some("/r"), "code");
        assert_eq!(decision.agent, claude);
        assert!(decision.used_default);
        assert!(decision.reason.contains("0%"));
    }

    #[test]
    fn auto_keeps_a_default_without_history_and_ignores_other_repos() {
        let claude = Agent::from_name("claude").unwrap();
        let codex = Agent::from_name("codex").unwrap();
        // Same fixtures as tests/test_receipt_routing.py.
        let only_codex: Vec<_> = (0..20).map(|i| rec("/r", "codex", "code", i < 19, None)).collect();
        let d = choose_auto_agent(&only_codex, &[claude, codex], &[], claude, Some("/r"), "code");
        assert_eq!(d.agent, claude);
        assert!(d.reason.contains("to compare with codex"), "{}", d.reason);
        let elsewhere: Vec<_> = ["claude", "codex"]
            .iter()
            .flat_map(|a| (0..15).map(move |_| rec("/other", a, "code", *a == "codex", None)))
            .collect();
        let d = choose_auto_agent(&elsewhere, &[claude, codex], &[], claude, Some("/r"), "code");
        assert_eq!(d.agent, claude);
        assert!(d.used_default, "{}", d.reason);
    }

    #[test]
    fn limit_offer_never_names_an_agent_that_cannot_take_the_turn() {
        let claude = Agent::from_name("claude").unwrap();
        let grok = Agent::from_name("grok").unwrap();
        assert!(!grok.spec().read);
        assert_eq!(
            next_best_after_limit(&[], &[claude, grok], claude, &[], Some("/r")),
            None
        );
    }

    #[test]
    fn stats_hides_small_groups_and_keeps_unpriced_separate() {
        let mut recs = Vec::new();
        for _ in 0..4 {
            recs.push(rec("/r", "claude", "docs", true, Some(0.10)));
        }
        for i in 0..5 {
            recs.push(rec("/r", "codex", "code", i < 4, if i < 3 { Some(0.20) } else { None }));
        }
        let stats = compute_stats(&recs, Some("/r"), MIN_RECEIPTS_FOR_STATS);
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].author, "codex");
        assert_eq!(stats[0].n, 5);
        assert_eq!(stats[0].priced_n, 3);
        assert_eq!(stats[0].unpriced_n, 2);
        assert!((stats[0].mean_cost_usd.unwrap() - 0.20).abs() < 1e-9);
    }

    #[test]
    fn auto_uses_default_below_20_receipts() {
        let claude = Agent::from_name("claude").unwrap();
        let codex = Agent::from_name("codex").unwrap();
        let recs: Vec<_> = (0..19).map(|_| rec("/r", "codex", "code", true, Some(0.05))).collect();
        let decision = choose_auto_agent(&recs, &[claude, codex], &[], claude, Some("/r"), "code");
        assert_eq!(decision.agent, claude);
        assert!(decision.used_default);
        assert!(decision.reason.contains("< 20"));
    }

    #[test]
    fn auto_picks_best_pass_rate_per_dollar_when_priced() {
        let claude = Agent::from_name("claude").unwrap();
        let codex = Agent::from_name("codex").unwrap();
        let mut recs = Vec::new();
        // claude: 90% pass at $0.30 -> 3.0 pass/$
        for i in 0..10 {
            recs.push(rec("/r", "claude", "code", i < 9, Some(0.30)));
        }
        // codex: 80% pass at $0.10 -> 8.0 pass/$
        for i in 0..10 {
            recs.push(rec("/r", "codex", "code", i < 8, Some(0.10)));
        }
        let decision = choose_auto_agent(&recs, &[claude, codex], &[], claude, Some("/r"), "code");
        assert_eq!(decision.agent, codex);
        assert!(!decision.used_default);
        assert!(decision.reason.contains("codex"));
        assert!(decision.reason.contains("n=10"));
    }

    #[test]
    fn auto_falls_back_to_pass_rate_when_unpriced_never_coercing_to_zero() {
        let claude = Agent::from_name("claude").unwrap();
        let codex = Agent::from_name("codex").unwrap();
        let mut recs = Vec::new();
        for i in 0..10 {
            recs.push(rec("/r", "claude", "code", i < 9, Some(0.30)));
        }
        // codex has unpriced receipts -> must NOT be treated as $0 (infinite pass/$)
        for i in 0..10 {
            recs.push(rec("/r", "codex", "code", i < 6, None));
        }
        let decision = choose_auto_agent(&recs, &[claude, codex], &[], codex, Some("/r"), "code");
        assert_eq!(decision.agent, claude);
        assert!(decision.reason.contains("cost unpriced"));
    }

    #[test]
    fn next_best_after_limit_excludes_limited_agent() {
        let claude = Agent::from_name("claude").unwrap();
        let codex = Agent::from_name("codex").unwrap();
        let next = next_best_after_limit(&[], &[claude, codex], claude, &[], Some("/r"));
        assert_eq!(next.unwrap().0, codex);
        assert!(next_best_after_limit(&[], &[claude], claude, &[], Some("/r")).is_none());
    }
}
