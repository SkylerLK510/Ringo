//! Unified multi-provider quota, rate-limit, and burn-rate forecasting engine.
//!
//! Computes rolling 5-hour and 7-day token consumption per provider from `usage.jsonl`,
//! derives an adaptive P90 5-hour ceiling over the past 192 hours (8 days) for plan-billed
//! agents, forecasts exhaustion ETAs from 1h/5h token velocity, integrates explicit API
//! daily limits from `billing.rs`, and ranks the best-headroom provider.
//!
//! Invariants:
//! - Unknown token turns are never coerced to 0; they are reported in `unknown_turns_5h`.
//! - No background polling threads; purely on-demand over cached `JsonlUsageLedger`.

use crate::billing::{self, BillingAccountStatus, BillingSnapshot};
use crate::limits;
use crate::usage_ledger::{JsonlUsageLedger, UsageReader};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const HOUR_SECS: u64 = 3600;
const FIVE_HOURS_SECS: u64 = 5 * HOUR_SECS;
const SEVEN_DAYS_SECS: u64 = 7 * 86_400;
const P90_LOOKBACK_SECS: u64 = 192 * HOUR_SECS; // 8 days

/// Pace classification comparing current usage against active ceiling or reset window.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PaceStatus {
    /// Comfortable headroom (<60% of ceiling or well below window pace).
    Reserve,
    /// Tracking steadily within budget (60%–85%).
    OnTrack,
    /// Burning faster than sustainable (>=85% or projected to exhaust before window reset).
    Deficit,
    /// Active provider rate/usage limit hit or API daily cap reached.
    Exhausted,
    /// Not enough historical or billing data to classify pace.
    Unknown,
}

/// Active or recent provider limit hit observed in `usage.jsonl`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LimitStatus {
    pub kind: String,
    pub hit_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_in_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_display: Option<String>,
    pub active: bool,
}

/// Burn-rate velocity and exhaustion forecast for one provider.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct BurnRateForecast {
    pub tokens_per_min_1h: f64,
    pub tokens_per_hour_5h: f64,
    /// Adaptive 90th-percentile 5-hour token peak across the last 8 days (plan headroom reference).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p90_5h_ceiling_tokens: Option<u64>,
    /// Current 5-hour usage as a percentage of `p90_5h_ceiling_tokens` (0..=100+%).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_5h_utilization_pct: Option<f64>,
    /// Projected seconds until reaching `p90_5h_ceiling_tokens` at current 1h burn rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projected_exhaustion_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projected_exhaustion_unix: Option<u64>,
    pub pace: PaceStatus,
}

/// Quota, burn-rate, limit, and billing status for one agent/provider.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ProviderQuota {
    pub provider: String,
    pub billing_mode: String,
    pub tokens_1h: u64,
    pub tokens_5h: u64,
    pub tokens_7d: u64,
    pub turns_5h: u64,
    pub turns_7d: u64,
    pub unknown_turns_5h: u64,
    pub limit_hits_24h: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_limit: Option<LimitStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_billing: Option<BillingAccountStatus>,
    pub forecast: BurnRateForecast,
    /// 0.0..=100.0 heuristic headroom score (higher = more available capacity).
    pub headroom_score: f64,
}

/// Complete multi-provider quota & forecast snapshot for GUI status bar and quota page.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct QuotaSnapshot {
    pub generated_at: u64,
    pub providers: Vec<ProviderQuota>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended_provider: Option<String>,
    pub any_exhausted: bool,
    pub unreadable_rows: usize,
}

/// Builds a live `QuotaSnapshot` from `<state_root>/usage.jsonl` and `<state_root>/billing.json`.
pub fn snapshot(root: &Path) -> QuotaSnapshot {
    let ledger = JsonlUsageLedger::new(root.join("usage.jsonl"));
    let data = ledger.read_rows();
    let billing_snap = billing::snapshot(root).ok();
    build_snapshot_from_rows(&data.0, data.1, billing_snap.as_ref(), limits::unix_now())
}

/// Pure quota & burn-rate calculation (directly unit-testable without disk I/O).
pub fn build_snapshot_from_rows(
    rows: &[Value],
    unreadable_rows: usize,
    billing_snap: Option<&BillingSnapshot>,
    now_unix: u64,
) -> QuotaSnapshot {
    let tz_offset = limits::local_offset(now_unix);
    let cutoff_1h = now_unix.saturating_sub(HOUR_SECS);
    let cutoff_5h = now_unix.saturating_sub(FIVE_HOURS_SECS);
    let cutoff_24h = now_unix.saturating_sub(86_400);
    let cutoff_7d = now_unix.saturating_sub(SEVEN_DAYS_SECS);
    let cutoff_p90 = now_unix.saturating_sub(P90_LOOKBACK_SECS);

    let mut providers_seen: BTreeSet<String> = BTreeSet::new();
    let mut billing_by_account: BTreeMap<String, BillingAccountStatus> = BTreeMap::new();
    if let Some(bs) = billing_snap {
        for acct in &bs.accounts {
            providers_seen.insert(acct.account.clone());
            billing_by_account.insert(acct.account.clone(), acct.clone());
        }
    }

    #[derive(Default)]
    struct Acc {
        tokens_1h: u64,
        tokens_5h: u64,
        tokens_7d: u64,
        turns_5h: u64,
        turns_7d: u64,
        unknown_turns_5h: u64,
        limit_hits_24h: u64,
        latest_limit: Option<(u64, String, Option<u64>)>,
        /// Historical (at, tokens) within last 192h for P90 5h rolling peak calculation.
        history_p90: Vec<(u64, u64)>,
        last_billing: Option<String>,
    }

    let mut accs: BTreeMap<String, Acc> = BTreeMap::new();

    for row in rows {
        let Some(at) = row["at"].as_u64() else {
            continue;
        };
        if at > now_unix + 300 {
            continue;
        }
        let Some(agent) = row["agent"].as_str() else {
            continue;
        };
        if agent == "ringo" {
            continue;
        }
        providers_seen.insert(agent.to_string());
        let acc = accs.entry(agent.to_string()).or_default();

        if let Some(b) = row["billing"].as_str() {
            acc.last_billing = Some(b.to_string());
        }

        let unknown = row["unknown"].as_bool().unwrap_or(false);
        let tokens = if unknown {
            0
        } else {
            row["input"].as_u64().unwrap_or(0)
                + row["cache_read"].as_u64().unwrap_or(0)
                + row["cache_write"].as_u64().unwrap_or(0)
                + row["output"].as_u64().unwrap_or(0)
        };

        if at >= cutoff_p90 && !unknown && tokens > 0 {
            acc.history_p90.push((at, tokens));
        }
        if at >= cutoff_7d {
            acc.turns_7d += 1;
            acc.tokens_7d += tokens;
        }
        if at >= cutoff_5h {
            acc.turns_5h += 1;
            if unknown {
                acc.unknown_turns_5h += 1;
            } else {
                acc.tokens_5h += tokens;
            }
        }
        if at >= cutoff_1h && !unknown {
            acc.tokens_1h += tokens;
        }
        if let Some(kind) = row["limit"]["kind"].as_str() {
            if at >= cutoff_24h {
                acc.limit_hits_24h += 1;
            }
            let resets_at = row["limit"]["resets_at"].as_u64();
            let replace = acc
                .latest_limit
                .as_ref()
                .is_none_or(|(prev_at, _, _)| at >= *prev_at);
            if replace {
                acc.latest_limit = Some((at, kind.to_string(), resets_at));
            }
        }
    }

    let mut providers = Vec::with_capacity(providers_seen.len());
    let mut any_exhausted = false;

    for provider in providers_seen {
        let mut acc = accs.remove(&provider).unwrap_or_default();
        let api_billing = billing_by_account.get(&provider).cloned();
        let billing_mode = api_billing
            .as_ref()
            .map(|b| b.mode.clone())
            .or(acc.last_billing)
            .unwrap_or_else(|| "plan".to_string());

        let latest_limit = acc.latest_limit.map(|(hit_at, kind, resets_at)| {
            let active = match resets_at {
                Some(r) => r > now_unix,
                None => now_unix.saturating_sub(hit_at) < 15 * 60,
            };
            let resets_in_secs = resets_at.and_then(|r| r.checked_sub(now_unix));
            let resets_display = resets_at.map(|r| limits::fmt_reset(r, now_unix, tz_offset));
            LimitStatus {
                kind,
                hit_at,
                resets_at,
                resets_in_secs,
                resets_display,
                active,
            }
        });

        let api_cap_hit = api_billing.as_ref().is_some_and(|b| b.limit_reached);
        let limit_active = latest_limit.as_ref().is_some_and(|l| l.active);

        let tokens_per_min_1h = ((acc.tokens_1h as f64 / 60.0) * 10.0).round() / 10.0;
        let tokens_per_hour_5h = ((acc.tokens_5h as f64 / 5.0) * 10.0).round() / 10.0;
        let p90_5h_ceiling_tokens = compute_p90_5h_ceiling(&mut acc.history_p90);

        let estimated_5h_utilization_pct = p90_5h_ceiling_tokens
            .filter(|&c| c > 0)
            .map(|c| ((acc.tokens_5h as f64 / c as f64) * 1000.0).round() / 10.0);

        let (projected_exhaustion_secs, projected_exhaustion_unix) =
            match (p90_5h_ceiling_tokens, tokens_per_min_1h > 0.0) {
                (Some(ceiling), true) if acc.tokens_5h < ceiling => {
                    let remaining = (ceiling - acc.tokens_5h) as f64;
                    let secs = ((remaining / tokens_per_min_1h) * 60.0).round() as u64;
                    (Some(secs), Some(now_unix.saturating_add(secs)))
                }
                _ => (None, None),
            };

        let pace = if api_cap_hit || limit_active {
            any_exhausted = true;
            PaceStatus::Exhausted
        } else if let Some(api_pct) = api_billing.as_ref().and_then(|b| b.utilization_pct) {
            if api_pct >= 85.0 {
                PaceStatus::Deficit
            } else if api_pct >= 60.0 {
                PaceStatus::OnTrack
            } else {
                PaceStatus::Reserve
            }
        } else if let Some(pct) = estimated_5h_utilization_pct {
            if pct >= 85.0 || projected_exhaustion_secs.is_some_and(|s| s < 30 * 60) {
                PaceStatus::Deficit
            } else if pct >= 60.0 {
                PaceStatus::OnTrack
            } else {
                PaceStatus::Reserve
            }
        } else if acc.turns_5h == 0 && acc.turns_7d == 0 {
            PaceStatus::Reserve
        } else {
            PaceStatus::Unknown
        };

        let headroom_score = match pace {
            PaceStatus::Exhausted => 0.0,
            _ => {
                let util = api_billing
                    .as_ref()
                    .and_then(|b| b.utilization_pct)
                    .or(estimated_5h_utilization_pct)
                    .unwrap_or(0.0)
                    .clamp(0.0, 100.0);
                let penalty = (acc.limit_hits_24h.min(4) as f64) * 5.0;
                ((100.0 - util - penalty).clamp(0.0, 100.0) * 10.0).round() / 10.0
            }
        };

        providers.push(ProviderQuota {
            provider,
            billing_mode,
            tokens_1h: acc.tokens_1h,
            tokens_5h: acc.tokens_5h,
            tokens_7d: acc.tokens_7d,
            turns_5h: acc.turns_5h,
            turns_7d: acc.turns_7d,
            unknown_turns_5h: acc.unknown_turns_5h,
            limit_hits_24h: acc.limit_hits_24h,
            latest_limit,
            api_billing,
            forecast: BurnRateForecast {
                tokens_per_min_1h,
                tokens_per_hour_5h,
                p90_5h_ceiling_tokens,
                estimated_5h_utilization_pct,
                projected_exhaustion_secs,
                projected_exhaustion_unix,
                pace,
            },
            headroom_score,
        });
    }

    let recommended_provider = providers
        .iter()
        .filter(|p| p.forecast.pace != PaceStatus::Exhausted)
        .max_by(|a, b| {
            a.headroom_score
                .partial_cmp(&b.headroom_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.provider.cmp(&a.provider))
        })
        .map(|p| p.provider.clone());

    QuotaSnapshot {
        generated_at: now_unix,
        providers,
        recommended_provider,
        any_exhausted,
        unreadable_rows,
    }
}

/// Computes the 90th-percentile 5-hour rolling token volume across historical events in the last 8 days.
/// Requires at least 2 distinct 5-hour blocks so a single turn does not masquerade as a ceiling.
fn compute_p90_5h_ceiling(history: &mut [(u64, u64)]) -> Option<u64> {
    if history.is_empty() {
        return None;
    }
    history.sort_unstable_by_key(|(at, _)| *at);
    let mut blocks: Vec<u64> = Vec::new();
    let mut block_start: Option<u64> = None;
    let mut block_sum: u64 = 0;

    for &(at, tokens) in history.iter() {
        let floor = (at / HOUR_SECS) * HOUR_SECS;
        if let Some(start) = block_start
            && at >= start + FIVE_HOURS_SECS
        {
            blocks.push(block_sum);
            block_start = Some(floor);
            block_sum = tokens;
        } else {
            if block_start.is_none() {
                block_start = Some(floor);
            }
            block_sum = block_sum.saturating_add(tokens);
        }
    }
    if block_sum > 0 {
        blocks.push(block_sum);
    }
    if blocks.len() < 2 {
        return None;
    }
    blocks.sort_unstable();
    let idx = (((blocks.len() - 1) * 90) + 99) / 100;
    Some(blocks[idx.min(blocks.len() - 1)])
}

/// Formats a compact human-readable quota table for `ringo quota`.
pub fn format_summary(snap: &QuotaSnapshot) -> String {
    let mut lines = vec![format!(
        "Quota & Burn-Rate Monitor (recommended: {})",
        snap.recommended_provider.as_deref().unwrap_or("none")
    )];
    for p in &snap.providers {
        let pace = format!("{:?}", p.forecast.pace).to_lowercase();
        let util = p
            .forecast
            .estimated_5h_utilization_pct
            .map_or("n/a".into(), |u| format!("{u:.1}%"));
        let eta = p
            .forecast
            .projected_exhaustion_secs
            .map_or(String::new(), |s| format!(" · ETA {}m", s / 60));
        let limit_note = p
            .latest_limit
            .as_ref()
            .filter(|l| l.active)
            .map(|l| {
                format!(
                    " · LIMIT({}{})",
                    l.kind,
                    l.resets_display
                        .as_deref()
                        .map_or(String::new(), |r| format!(" resets {r}"))
                )
            })
            .unwrap_or_default();
        lines.push(format!(
            "  {:<10} [{}] pace={:<9} 5h={} tok (util {}) · 1h={:.0} tok/m · headroom {:.0}%{eta}{limit_note}",
            p.provider,
            p.billing_mode,
            pace,
            p.tokens_5h,
            util,
            p.forecast.tokens_per_min_1h,
            p.headroom_score
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn computes_p90_ceiling_burn_rate_and_recommends_non_exhausted_provider() {
        let now = 1_750_500_000u64;
        let rows = vec![
            // Historical claude blocks over past 3 days
            json!({"at": now - 72 * 3600, "agent": "claude", "input": 500_000, "output": 50_000}),
            json!({"at": now - 48 * 3600, "agent": "claude", "input": 800_000, "output": 100_000}),
            json!({"at": now - 24 * 3600, "agent": "claude", "input": 1_000_000, "output": 100_000}),
            // Active claude block with active usage limit
            json!({
                "at": now - 300,
                "agent": "claude",
                "input": 900_000,
                "output": 50_000,
                "limit": {"kind": "usage", "resets_at": now + 3600}
            }),
            // Codex with low usage and no limit
            json!({"at": now - 48 * 3600, "agent": "codex", "input": 400_000, "output": 40_000}),
            json!({"at": now - 600, "agent": "codex", "input": 50_000, "output": 5_000}),
        ];

        let snap = build_snapshot_from_rows(&rows, 0, None, now);
        assert!(snap.any_exhausted);
        assert_eq!(snap.recommended_provider.as_deref(), Some("codex"));

        let claude = snap.providers.iter().find(|p| p.provider == "claude").unwrap();
        assert_eq!(claude.forecast.pace, PaceStatus::Exhausted);
        assert!(claude.latest_limit.as_ref().unwrap().active);
        assert!(claude.forecast.p90_5h_ceiling_tokens.is_some());
        assert_eq!(claude.headroom_score, 0.0);

        let codex = snap.providers.iter().find(|p| p.provider == "codex").unwrap();
        assert_eq!(codex.forecast.pace, PaceStatus::Reserve);
        assert!(codex.headroom_score > 80.0);
        assert!(codex.forecast.projected_exhaustion_secs.is_some());
    }
}
