//! State-of-the-art local analytics, prompt-cache intelligence, cost estimation, and
//! metadata-only telemetry engine for Ringo's GUI Analytics page and CLI `--json` parity.
//!
//! Design invariants:
//! - **Honest accounting**: rows with `unknown == true` are tracked explicitly and never
//!   coerced to zero tokens. Ratios without denominators remain `None`.
//! - **Zero external dependencies**: uses `std`, `serde`, `serde_json`, and Ringo's
//!   incremental `JsonlUsageLedger`.
//! - **Privacy-first**: never reads or stores raw prompts, replies, or secrets.
//! - **Fast incremental reads**: reuses `JsonlUsageLedger` prefix-verified caching.

use crate::limits;
use crate::state_file;
use crate::usage_ledger::{JsonlUsageLedger, UsageReader};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Metadata-only analytics event stream stored alongside `usage.jsonl` in Ringo's state root.
pub const ANALYTICS_FILE: &str = "gui-events.jsonl";
/// Five-hour rolling quota block duration (matches Anthropic/OpenAI plan windows).
pub const BILLING_BLOCK_SECS: u64 = 5 * 3600;

/// Time-series aggregation granularity.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Granularity {
    Hourly,
    #[default]
    Daily,
    Weekly,
    Monthly,
}

impl Granularity {
    pub fn from_name(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "hour" | "hourly" => Some(Self::Hourly),
            "day" | "daily" => Some(Self::Daily),
            "week" | "weekly" => Some(Self::Weekly),
            "month" | "monthly" => Some(Self::Monthly),
            _ => None,
        }
    }
}

/// Per-million-token API pricing rates (USD per 1M tokens) for API-equivalent cost modeling.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct ModelPricing {
    pub input_per_mtok: f64,
    pub cache_read_per_mtok: f64,
    pub cache_write_per_mtok: f64,
    pub output_per_mtok: f64,
}

impl ModelPricing {
    /// Computes API-equivalent USD cost for token counts.
    pub fn cost_usd(&self, input: u64, cache_read: u64, cache_write: u64, output: u64) -> f64 {
        const M: f64 = 1_000_000.0;
        (input as f64 / M) * self.input_per_mtok
            + (cache_read as f64 / M) * self.cache_read_per_mtok
            + (cache_write as f64 / M) * self.cache_write_per_mtok
            + (output as f64 / M) * self.output_per_mtok
    }

    /// Computes net USD saved by prompt caching compared to sending all cached tokens as uncached input.
    /// Negative if cache write surcharge exceeded cache read savings on a cold session.
    pub fn cache_savings_usd(&self, cache_read: u64, cache_write: u64) -> f64 {
        const M: f64 = 1_000_000.0;
        let read_saved = (cache_read as f64 / M) * (self.input_per_mtok - self.cache_read_per_mtok);
        let write_surcharge = (cache_write as f64 / M) * (self.cache_write_per_mtok - self.input_per_mtok);
        read_saved - write_surcharge
    }
}

/// The makers' list prices in USD per million tokens: input, cache read, cache write, output. Read on 2026-12-31 from
/// platform.claude.com/docs/en/about-claude/pricing, developers.openai.com/api/docs/pricing and
/// aistudio.google.com/docs/pricing. The write price is the one of the shortest cache; where a maker lists none, it is
/// the input price. A prompt long enough for a dearer rate is counted at the usual one: the ledger does not say how
/// long each prompt was.
const PRICES: [(&str, [f64; 4]); 46] = [
    ("claude-fable-5-2", [8.0, 0.20, 10.0, 40.0]),
    ("claude-fable-5-1", [10.0, 0.25, 12.5, 50.0]),
    ("claude-fable-5", [10.0, 1.0, 12.5, 50.0]),
    ("claude-opus-5-6", [4.0, 0.20, 5.0, 20.0]),
    ("claude-opus-5-5", [4.0, 0.20, 5.0, 20.0]),
    ("claude-opus-5", [5.0, 0.50, 6.25, 25.0]),
    ("claude-opus-4-8", [5.0, 0.50, 6.25, 25.0]),
    ("claude-opus-4-7", [5.0, 0.50, 6.25, 25.0]),
    ("claude-opus-4-6", [5.0, 0.50, 6.25, 25.0]),
    ("claude-opus-4-5", [5.0, 0.50, 6.25, 25.0]),
    ("claude-opus-4-1", [15.0, 1.50, 18.75, 75.0]),
    ("claude-opus-4", [15.0, 1.50, 18.75, 75.0]),
    ("claude-sonnet-5-6", [2.0, 0.10, 2.5, 10.0]),
    ("claude-sonnet-5-5", [2.0, 0.10, 2.5, 10.0]),
    ("claude-sonnet-5", [2.0, 0.20, 2.5, 10.0]),
    ("claude-sonnet-4-6", [3.0, 0.30, 3.75, 15.0]),
    ("claude-sonnet-4-5", [3.0, 0.30, 3.75, 15.0]),
    ("claude-sonnet-4", [3.0, 0.30, 3.75, 15.0]),
    ("claude-haiku-5-5", [0.10, 0.01, 0.125, 0.50]),
    ("claude-haiku-4-5", [1.0, 0.10, 1.25, 5.0]),
    ("gpt-6.3-astra", [8.0, 0.40, 10.0, 40.0]),
    ("gpt-6.2-astra", [8.0, 0.40, 10.0, 40.0]),
    ("gpt-6-astra", [10.0, 1.0, 12.5, 50.0]),
    ("gpt-6.2-sol", [2.0, 0.10, 2.5, 10.0]),
    ("gpt-6.1-sol", [2.0, 0.10, 2.5, 10.0]),
    ("gpt-6-sol", [2.0, 0.20, 2.5, 10.0]),
    ("gpt-6.1-terra", [1.0, 0.05, 1.25, 5.0]),
    ("gpt-6-luna", [0.10, 0.01, 0.125, 0.50]),
    ("gpt-5.6-sol", [5.0, 0.50, 6.25, 30.0]),
    ("gpt-5.6-terra", [2.0, 0.20, 2.5, 12.0]),
    ("gpt-5.6-luna", [0.20, 0.02, 0.25, 1.20]),
    ("gpt-5.5", [5.0, 0.50, 5.0, 30.0]),
    ("gpt-5.4", [2.5, 0.25, 2.5, 15.0]),
    ("gpt-5.4-mini", [0.75, 0.075, 0.75, 4.50]),
    ("gpt-5.4-nano", [0.20, 0.02, 0.20, 1.25]),
    ("gpt-5.2", [1.75, 0.175, 1.75, 14.0]),
    ("gpt-5.1", [1.25, 0.125, 1.25, 10.0]),
    ("gemini-4-carbon", [4.0, 0.20, 4.0, 20.0]),
    ("gemini-4-neon", [3.0, 0.15, 3.0, 15.0]),
    ("gemini-4-hydrogen", [1.5, 0.075, 1.5, 7.50]),
    ("gemini-helium", [1.5, 0.075, 1.5, 7.50]),
    ("gemini-3.8-flash", [1.5, 0.15, 1.5, 7.50]), // from 2027 on
    ("gemini-3.6-flash", [1.5, 0.15, 1.5, 7.50]), // from 2027 on
    ("gemini-3.5-flash-lite", [0.30, 0.03, 0.30, 2.50]),
    ("gemini-3.1-flash-lite", [0.25, 0.025, 0.25, 1.50]),
    ("gemini-3.1-pro-preview", [2.0, 0.20, 2.0, 12.0]),
];

/// The list price of a model, by its whole name. A date, an effort or a window in brackets may follow it; any other
/// ending is another model, whose price is not guessed: callers say which models have none.
pub fn default_pricing_for_model(model: &str) -> Option<ModelPricing> {
    let name = model.trim().to_ascii_lowercase();
    let same = |rest: &str| {
        rest.is_empty()
            || rest.starts_with('[')
            || rest.strip_prefix('-').is_some_and(|end| {
                matches!(end, "low" | "medium" | "high" | "xhigh" | "max")
                    || (end.len() == 8 && end.bytes().all(|b| b.is_ascii_digit()))
            })
    };
    let (_, [input, read, write, output]) = PRICES
        .iter()
        .find(|(known, _)| name.strip_prefix(known).is_some_and(same))?;
    Some(ModelPricing {
        input_per_mtok: *input,
        cache_read_per_mtok: *read,
        cache_write_per_mtok: *write,
        output_per_mtok: *output,
    })
}

/// Filter and aggregation options for building an `AnalyticsReport`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AnalyticsQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Filter by billing mode: `"plan"`, `"api"`, or `"unknown"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface: Option<String>,
    /// Substring filter matched against the resolved project folder or job path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default)]
    pub granularity: Granularity,
    /// Optional timezone offset from UTC in seconds; defaults to the host's local offset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tz_offset_secs: Option<i64>,
    /// Optional custom pricing overrides keyed by exact or lowercase model name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pricing_overrides: BTreeMap<String, ModelPricing>,
}

/// Aggregate token, turn, and API-equivalent cost counters.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct UsageTotals {
    pub turns: u64,
    pub known_turns: u64,
    pub unknown_turns: u64,
    pub limit_hit_turns: u64,
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub total_calls: u64,
    pub uncounted_calls: u64,
    pub native_compactions: u64,
    pub estimated_api_cost_usd: f64,
    pub estimated_cache_savings_usd: f64,
}

impl UsageTotals {
    /// Cache hit ratio = `cache_read / (input + cache_read + cache_write)`. `None` when denominator is 0.
    pub fn cache_hit_ratio(&self) -> Option<f64> {
        let denom = self.input_tokens + self.cache_read_tokens + self.cache_write_tokens;
        if denom == 0 {
            None
        } else {
            Some(round4(self.cache_read_tokens as f64 / denom as f64))
        }
    }
}

/// One bucket in a time series (`Hourly`, `Daily`, `Weekly`, or `Monthly`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TimeSeriesBucket {
    pub key: String,
    pub start_unix: u64,
    pub end_unix: u64,
    pub totals: UsageTotals,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_hit_ratio: Option<f64>,
}

/// Five-hour billing/quota session block (comparable to `ccusage blocks`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct BillingBlock {
    pub start_unix: u64,
    pub end_unix: u64,
    pub is_active: bool,
    pub totals: UsageTotals,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_hit_ratio: Option<f64>,
    pub agents: Vec<String>,
    pub models: Vec<String>,
}

/// Per-model usage, cache efficiency, latency, and API-equivalent cost breakdown.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ModelBreakdown {
    pub model: String,
    pub totals: UsageTotals,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_hit_ratio: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_p50_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_p95_ms: Option<u64>,
    pub pricing_known: bool,
}

/// Per-agent breakdown including billing split, latency, and limit hits.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AgentBreakdown {
    pub agent: String,
    pub totals: UsageTotals,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_hit_ratio: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_p50_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_p95_ms: Option<u64>,
    pub ttft_samples: usize,
    pub plan_turns: u64,
    pub api_turns: u64,
    pub unknown_billing_turns: u64,
}

/// Per-project/repository breakdown correlated from session `resume.json` metadata.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ProjectBreakdown {
    pub project: String,
    pub totals: UsageTotals,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_hit_ratio: Option<f64>,
    pub agents: Vec<String>,
    pub last_activity_unix: u64,
}

/// Root-cause classification of cache misses and expiry events.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct CacheRootCauseBreakdown {
    pub healthy_warm_turns: u64,
    pub cold_start_turns: u64,
    pub ttl_5m_expiry_turns: u64,
    pub ttl_1h_expiry_turns: u64,
    pub host_sleep_expiry_turns: u64,
    pub native_compaction_turns: u64,
    pub other_miss_turns: u64,
}

/// Bucket in the idle-gap vs. cache-hit-rate histogram.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct IdleGapBucket {
    pub label: String,
    pub min_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_secs: Option<u64>,
    pub turns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_first_call_hit_pct: Option<f64>,
}

/// Average context-window anatomy across turns that reported `ctx_*` fields.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ContextAnatomySummary {
    pub sampled_turns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_ctx_base: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_ctx_fixed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_ctx_carry: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_ctx_growth: Option<u64>,
}

/// Deep prompt-cache intelligence (hit ratio, reuse multiplier, savings, root causes, idle histogram).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct CacheIntelligence {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overall_hit_ratio: Option<f64>,
    /// `cache_read_tokens / cache_write_tokens` when `cache_write_tokens > 0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reuse_multiplier: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_first_call_hit_pct: Option<f64>,
    pub first_call_samples: u64,
    pub estimated_cache_savings_usd: f64,
    pub root_causes: CacheRootCauseBreakdown,
    pub idle_gap_histogram: Vec<IdleGapBucket>,
    pub context_anatomy: ContextAnatomySummary,
}

/// Latency distribution summary (Time to First Token).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct LatencySummary {
    pub ttft_samples: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_p50_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_p95_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_max_ms: Option<u64>,
}

/// Summary of context-policy handoff decisions and limit events.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct DecisionCompactionSummary {
    pub decision_linked_turns: u64,
    pub native_compaction_events: u64,
    pub usage_limit_hits: u64,
    pub rate_limit_hits: u64,
    pub overloaded_hits: u64,
}

/// Daily contribution-graph cell (GitHub-style heatmap for GUI analytics page).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct HeatmapDay {
    pub date: String,
    pub turns: u64,
    pub total_tokens: u64,
    pub estimated_api_cost_usd: f64,
    /// Quantized 0..=4 intensity relative to the maximum daily token volume in the report.
    pub level: u8,
}

/// Complete analytics report consumed by Ringo's GUI Analytics page and `ringo analytics --json`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AnalyticsReport {
    pub generated_at: u64,
    pub granularity: Granularity,
    pub tz_offset_secs: i64,
    pub totals: UsageTotals,
    pub cache_intelligence: CacheIntelligence,
    pub latency: LatencySummary,
    pub decisions: DecisionCompactionSummary,
    pub time_series: Vec<TimeSeriesBucket>,
    pub billing_blocks: Vec<BillingBlock>,
    pub by_model: Vec<ModelBreakdown>,
    pub by_agent: Vec<AgentBreakdown>,
    pub by_project: Vec<ProjectBreakdown>,
    pub activity_heatmap: Vec<HeatmapDay>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_pricing_models: Vec<String>,
    pub unreadable_rows: usize,
    pub custom_event_counts: BTreeMap<String, u64>,
}

/// Metadata-only analytics event persisted in `<state_root>/gui-events.jsonl`.
/// Strictly excludes raw prompts, replies, file contents, or secrets.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AnalyticsEvent {
    pub at: u64,
    /// Event name (e.g. `"gui.tab_opened"`, `"patch.applied"`, `"session.forked"`).
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tags: BTreeMap<String, String>,
}

/// Appends one metadata-only `AnalyticsEvent` under a file lock. Rejects control characters or oversized values.
pub fn emit(root: &Path, mut event: AnalyticsEvent) -> Result<(), String> {
    if event.kind.trim().is_empty() || event.kind.len() > 96 || event.kind.chars().any(char::is_control) {
        return Err("analytics event kind must be 1..=96 printable characters".into());
    }
    if event.at == 0 {
        event.at = limits::unix_now();
    }
    // Bound tag sizes so the file stays lean and metadata-only.
    event.tags.retain(|k, v| {
        !k.is_empty()
            && k.len() <= 64
            && v.len() <= 160
            && !k.chars().any(char::is_control)
            && !v.chars().any(char::is_control)
    });
    std::fs::create_dir_all(root).map_err(|e| format!("{}: {e}", root.display()))?;
    let path = root.join(ANALYTICS_FILE);
    let _lock = state_file::lock(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut line = serde_json::to_string(&event).map_err(|e| e.to_string())?;
    line.push('\n');
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    file.write_all(line.as_bytes())
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Reads custom analytics events from `<state_root>/gui-events.jsonl` within an optional time window.
pub fn read_events(root: &Path, since_unix: Option<u64>, until_unix: Option<u64>) -> Vec<AnalyticsEvent> {
    let path = root.join(ANALYTICS_FILE);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<AnalyticsEvent>(l).ok())
        .filter(|e| since_unix.is_none_or(|s| e.at >= s) && until_unix.is_none_or(|u| e.at <= u))
        .collect()
}

/// Builds a complete `AnalyticsReport` directly from `<state_root>/usage.jsonl` (and session metadata for project names).
pub fn build_report(root: &Path, query: &AnalyticsQuery) -> AnalyticsReport {
    let ledger = JsonlUsageLedger::new(root.join("usage.jsonl"));
    let snapshot = ledger.read_rows();
    let (rows, unreadable) = (&snapshot.0, snapshot.1);
    let session_projects = map_session_dirs_to_projects(root);
    let events = read_events(root, query.since_unix, query.until_unix);
    build_report_from_rows(rows, unreadable, &session_projects, &events, query, limits::unix_now())
}

/// Pure aggregation entry point (also directly testable without touching disk).
pub fn build_report_from_rows(
    rows: &[Value],
    unreadable_rows: usize,
    session_projects: &BTreeMap<PathBuf, String>,
    events: &[AnalyticsEvent],
    query: &AnalyticsQuery,
    now_unix: u64,
) -> AnalyticsReport {
    let tz_offset = query
        .tz_offset_secs
        .unwrap_or_else(|| limits::local_offset(now_unix).unwrap_or(0));

    let mut totals = UsageTotals::default();
    let mut missing_pricing = BTreeSet::new();
    let mut all_ttft: Vec<u64> = Vec::new();
    let mut decisions = DecisionCompactionSummary::default();

    // Cache intelligence accumulators
    let mut first_call_hit_sum = 0.0_f64;
    let mut first_call_samples = 0u64;
    let mut root_causes = CacheRootCauseBreakdown::default();
    let mut idle_buckets: [(u64, f64, u64); 5] = [(0, 0.0, 0); 5]; // (turns, hit_pct_sum, hit_pct_count)
    let mut ctx_samples = 0u64;
    let mut ctx_base_sum = 0u128;
    let mut ctx_fixed_sum = 0u128;
    let mut ctx_carry_sum = 0u128;
    let mut ctx_growth_sum = 0u128;

    // Grouping maps
    let mut ts_map: BTreeMap<String, (u64, u64, UsageTotals)> = BTreeMap::new();
    let mut day_map: BTreeMap<String, (u64, u64, f64)> = BTreeMap::new();
    let mut model_map: BTreeMap<String, (UsageTotals, Vec<u64>, bool)> = BTreeMap::new();
    let mut agent_map: BTreeMap<String, (UsageTotals, Vec<u64>, u64, u64, u64)> = BTreeMap::new();
    let mut project_map: BTreeMap<String, (UsageTotals, BTreeSet<String>, u64)> = BTreeMap::new();

    // Collect filtered rows sorted by timestamp for 5-hour billing blocks
    struct BlockRow {
        at: u64,
        agent: String,
        model: Option<String>,
        unknown: bool,
        limit_hit: bool,
        input: u64,
        cache_read: u64,
        cache_write: u64,
        output: u64,
        calls: u64,
        uncounted: u64,
        compactions: u64,
        cost_usd: f64,
        savings_usd: f64,
    }
    let mut block_rows: Vec<BlockRow> = Vec::new();

    for row in rows {
        let Some(at) = row["at"].as_u64() else {
            continue;
        };
        if query.since_unix.is_some_and(|s| at < s) || query.until_unix.is_some_and(|u| at > u) {
            continue;
        }
        let agent = row["agent"].as_str().unwrap_or("unknown").to_string();
        if let Some(filter_agent) = &query.agent
            && !agent.eq_ignore_ascii_case(filter_agent)
        {
            continue;
        }
        let model_opt = row["model"].as_str().map(str::to_string);
        if let Some(filter_model) = &query.model
            && !model_opt
                .as_deref()
                .is_some_and(|m| m.to_ascii_lowercase().contains(&filter_model.to_ascii_lowercase()))
        {
            continue;
        }
        let billing = row["billing"].as_str().unwrap_or("unknown");
        if let Some(filter_billing) = &query.billing
            && !billing.eq_ignore_ascii_case(filter_billing)
        {
            continue;
        }
        let surface = row["surface"].as_str().unwrap_or("unknown");
        if let Some(filter_surface) = &query.surface
            && !surface.eq_ignore_ascii_case(filter_surface)
        {
            continue;
        }
        let job_str = row["job"].as_str().unwrap_or("");
        let project = resolve_project_for_job(job_str, session_projects);
        if let Some(filter_project) = &query.project
            && !project
                .to_ascii_lowercase()
                .contains(&filter_project.to_ascii_lowercase())
            && !job_str
                .to_ascii_lowercase()
                .contains(&filter_project.to_ascii_lowercase())
        {
            continue;
        }

        let unknown = row["unknown"].as_bool().unwrap_or(false);
        let input = if unknown { 0 } else { row["input"].as_u64().unwrap_or(0) };
        let cache_read = if unknown {
            0
        } else {
            row["cache_read"].as_u64().unwrap_or(0)
        };
        let cache_write = if unknown {
            0
        } else {
            row["cache_write"].as_u64().unwrap_or(0)
        };
        let output = if unknown {
            0
        } else {
            row["output"].as_u64().unwrap_or(0)
        };
        let total = input + cache_read + cache_write + output;
        let calls = row["calls"].as_u64().unwrap_or(0);
        let uncounted = row["uncounted_calls"].as_u64().unwrap_or(0);
        let compactions = row["native_compactions"].as_u64().unwrap_or(0);
        let limit_kind = row["limit"]["kind"].as_str();
        let limit_hit = limit_kind.is_some();

        // Pricing lookup (custom override first, then pinned table)
        let pricing = model_opt.as_deref().and_then(|m| {
            query
                .pricing_overrides
                .get(m)
                .or_else(|| query.pricing_overrides.get(&m.to_ascii_lowercase()))
                .copied()
                .or_else(|| default_pricing_for_model(m))
        });
        let pricing_known = pricing.is_some() || reported_cost(row).is_some();
        if let (Some(m), false) = (&model_opt, pricing_known)
            && !unknown
            && total > 0
        {
            missing_pricing.insert(m.clone());
        }
        let (cost_usd, savings_usd) = match (unknown, pricing) {
            (false, Some(p)) => (
                p.cost_usd(input, cache_read, cache_write, output),
                p.cache_savings_usd(cache_read, cache_write),
            ),
            _ => (0.0, 0.0),
        };
        // what the agent itself said the turn cost goes before a price list
        let cost_usd = reported_cost(row).unwrap_or(cost_usd);

        let add_to = |t: &mut UsageTotals| {
            t.turns += 1;
            if unknown {
                t.unknown_turns += 1;
            } else {
                t.known_turns += 1;
                t.input_tokens += input;
                t.cache_read_tokens += cache_read;
                t.cache_write_tokens += cache_write;
                t.output_tokens += output;
                t.total_tokens += total;
            }
            if limit_hit {
                t.limit_hit_turns += 1;
            }
            t.total_calls += calls;
            t.uncounted_calls += uncounted;
            t.native_compactions += compactions;
            t.estimated_api_cost_usd += cost_usd;
            t.estimated_cache_savings_usd += savings_usd;
        };

        add_to(&mut totals);

        if row["decision_id"].as_str().is_some() {
            decisions.decision_linked_turns += 1;
        }
        decisions.native_compaction_events += compactions;
        match limit_kind {
            Some("usage") => decisions.usage_limit_hits += 1,
            Some("rate") => decisions.rate_limit_hits += 1,
            Some("overloaded") => decisions.overloaded_hits += 1,
            _ => {}
        }

        let ttft = row["ttft_ms"].as_u64();
        if let Some(ms) = ttft {
            all_ttft.push(ms);
        }

        // Cache intelligence & root causes
        let first_hit_pct = row["first_call_hit_pct"].as_f64();
        let first_idle_s = row["first_call_idle_s"].as_u64();
        let host_slept_s = row["host_slept_s"].as_u64().unwrap_or(0);
        let first_cr = row["first_call_cache_read"].as_u64();
        let first_cw = row["first_call_cache_write"].as_u64();

        if let Some(pct) = first_hit_pct {
            first_call_hit_sum += pct;
            first_call_samples += 1;
            if pct >= 80.0 {
                root_causes.healthy_warm_turns += 1;
            } else if compactions > 0 {
                root_causes.native_compaction_turns += 1;
            } else if host_slept_s > 0 {
                root_causes.host_sleep_expiry_turns += 1;
            } else if first_idle_s.is_some_and(|s| s >= 3600) {
                root_causes.ttl_1h_expiry_turns += 1;
            } else if first_idle_s.is_some_and(|s| s >= 300) {
                root_causes.ttl_5m_expiry_turns += 1;
            } else if first_cr == Some(0) && first_cw.unwrap_or(0) > 0 {
                root_causes.cold_start_turns += 1;
            } else {
                root_causes.other_miss_turns += 1;
            }
        } else if !unknown && cache_read == 0 && cache_write > 0 {
            root_causes.cold_start_turns += 1;
        }

        if let Some(idle_s) = first_idle_s {
            let idx = match idle_s {
                0..=59 => 0,
                60..=299 => 1,
                300..=899 => 2,
                900..=3599 => 3,
                _ => 4,
            };
            idle_buckets[idx].0 += 1;
            if let Some(pct) = first_hit_pct {
                idle_buckets[idx].1 += pct;
                idle_buckets[idx].2 += 1;
            }
        }

        if let (Some(b), Some(f), Some(c), Some(g)) = (
            row["ctx_base"].as_u64(),
            row["ctx_fixed"].as_u64(),
            row["ctx_carry"].as_u64(),
            row["ctx_growth"].as_u64(),
        ) {
            ctx_samples += 1;
            ctx_base_sum += b as u128;
            ctx_fixed_sum += f as u128;
            ctx_carry_sum += c as u128;
            ctx_growth_sum += g as u128;
        }

        // Time-series bucket
        let (ts_key, ts_start, ts_end) = bucket_key(at, tz_offset, query.granularity);
        let ts_entry = ts_map
            .entry(ts_key)
            .or_insert_with(|| (ts_start, ts_end, UsageTotals::default()));
        add_to(&mut ts_entry.2);

        // Daily heatmap
        let (day_key, _, _) = bucket_key(at, tz_offset, Granularity::Daily);
        let day_entry = day_map.entry(day_key).or_insert((0, 0, 0.0));
        day_entry.0 += 1;
        day_entry.1 += total;
        day_entry.2 += cost_usd;

        // Per-model
        let model_key = model_opt.clone().unwrap_or_else(|| "(unreported)".into());
        let m_entry = model_map
            .entry(model_key)
            .or_insert_with(|| (UsageTotals::default(), Vec::new(), pricing_known));
        add_to(&mut m_entry.0);
        if let Some(ms) = ttft {
            m_entry.1.push(ms);
        }

        // Per-agent
        let a_entry = agent_map
            .entry(agent.clone())
            .or_insert_with(|| (UsageTotals::default(), Vec::new(), 0, 0, 0));
        add_to(&mut a_entry.0);
        if let Some(ms) = ttft {
            a_entry.1.push(ms);
        }
        match billing {
            "plan" => a_entry.2 += 1,
            "api" => a_entry.3 += 1,
            _ => a_entry.4 += 1,
        }

        // Per-project
        let p_entry = project_map
            .entry(project)
            .or_insert_with(|| (UsageTotals::default(), BTreeSet::new(), 0));
        add_to(&mut p_entry.0);
        p_entry.1.insert(agent.clone());
        p_entry.2 = p_entry.2.max(at);

        block_rows.push(BlockRow {
            at,
            agent,
            model: model_opt,
            unknown,
            limit_hit,
            input,
            cache_read,
            cache_write,
            output,
            calls,
            uncounted,
            compactions,
            cost_usd,
            savings_usd,
        });
    }

    // Round USD totals to 6 decimal places for clean JSON
    totals.estimated_api_cost_usd = round6(totals.estimated_api_cost_usd);
    totals.estimated_cache_savings_usd = round6(totals.estimated_cache_savings_usd);

    // Build 5-hour billing blocks (session-anchored: a new block opens when a row is >= 5h after block start)
    block_rows.sort_by_key(|r| r.at);
    let mut billing_blocks: Vec<BillingBlock> = Vec::new();
    let mut cur_start: Option<u64> = None;
    let mut cur_totals = UsageTotals::default();
    let mut cur_agents = BTreeSet::new();
    let mut cur_models = BTreeSet::new();

    let flush_block = |start: u64,
                       mut t: UsageTotals,
                       agents: BTreeSet<String>,
                       models: BTreeSet<String>,
                       out: &mut Vec<BillingBlock>| {
        t.estimated_api_cost_usd = round6(t.estimated_api_cost_usd);
        t.estimated_cache_savings_usd = round6(t.estimated_cache_savings_usd);
        let end = start + BILLING_BLOCK_SECS;
        let hit = t.cache_hit_ratio();
        out.push(BillingBlock {
            start_unix: start,
            end_unix: end,
            is_active: now_unix >= start && now_unix < end,
            totals: t,
            cache_hit_ratio: hit,
            agents: agents.into_iter().collect(),
            models: models.into_iter().collect(),
        });
    };

    for r in block_rows {
        let block_floor = (r.at / 3600) * 3600; // align block starts to hour boundary like Anthropic 5h windows
        if let Some(start) = cur_start
            && r.at >= start + BILLING_BLOCK_SECS
        {
            flush_block(
                start,
                std::mem::take(&mut cur_totals),
                std::mem::take(&mut cur_agents),
                std::mem::take(&mut cur_models),
                &mut billing_blocks,
            );
            cur_start = None;
        }
        if cur_start.is_none() {
            cur_start = Some(block_floor);
        }
        cur_totals.turns += 1;
        if r.unknown {
            cur_totals.unknown_turns += 1;
        } else {
            cur_totals.known_turns += 1;
            cur_totals.input_tokens += r.input;
            cur_totals.cache_read_tokens += r.cache_read;
            cur_totals.cache_write_tokens += r.cache_write;
            cur_totals.output_tokens += r.output;
            cur_totals.total_tokens += r.input + r.cache_read + r.cache_write + r.output;
        }
        if r.limit_hit {
            cur_totals.limit_hit_turns += 1;
        }
        cur_totals.total_calls += r.calls;
        cur_totals.uncounted_calls += r.uncounted;
        cur_totals.native_compactions += r.compactions;
        cur_totals.estimated_api_cost_usd += r.cost_usd;
        cur_totals.estimated_cache_savings_usd += r.savings_usd;
        cur_agents.insert(r.agent);
        if let Some(m) = r.model {
            cur_models.insert(m);
        }
    }
    if let Some(start) = cur_start {
        flush_block(start, cur_totals, cur_agents, cur_models, &mut billing_blocks);
    }

    // Finalize time series
    let time_series = ts_map
        .into_iter()
        .map(|(key, (start_unix, end_unix, mut t))| {
            t.estimated_api_cost_usd = round6(t.estimated_api_cost_usd);
            t.estimated_cache_savings_usd = round6(t.estimated_cache_savings_usd);
            let cache_hit_ratio = t.cache_hit_ratio();
            TimeSeriesBucket {
                key,
                start_unix,
                end_unix,
                totals: t,
                cache_hit_ratio,
            }
        })
        .collect();

    // Finalize per-model
    let mut by_model: Vec<ModelBreakdown> = model_map
        .into_iter()
        .map(|(model, (mut t, mut ttfts, pricing_known))| {
            t.estimated_api_cost_usd = round6(t.estimated_api_cost_usd);
            t.estimated_cache_savings_usd = round6(t.estimated_cache_savings_usd);
            let cache_hit_ratio = t.cache_hit_ratio();
            let (ttft_p50_ms, ttft_p95_ms, _) = percentiles(&mut ttfts);
            ModelBreakdown {
                model,
                totals: t,
                cache_hit_ratio,
                ttft_p50_ms,
                ttft_p95_ms,
                pricing_known,
            }
        })
        .collect();
    by_model.sort_by(|a, b| {
        b.totals
            .total_tokens
            .cmp(&a.totals.total_tokens)
            .then_with(|| a.model.cmp(&b.model))
    });

    // Finalize per-agent
    let mut by_agent: Vec<AgentBreakdown> = agent_map
        .into_iter()
        .map(
            |(agent, (mut t, mut ttfts, plan_turns, api_turns, unknown_billing_turns))| {
                t.estimated_api_cost_usd = round6(t.estimated_api_cost_usd);
                t.estimated_cache_savings_usd = round6(t.estimated_cache_savings_usd);
                let cache_hit_ratio = t.cache_hit_ratio();
                let ttft_samples = ttfts.len();
                let (ttft_p50_ms, ttft_p95_ms, _) = percentiles(&mut ttfts);
                AgentBreakdown {
                    agent,
                    totals: t,
                    cache_hit_ratio,
                    ttft_p50_ms,
                    ttft_p95_ms,
                    ttft_samples,
                    plan_turns,
                    api_turns,
                    unknown_billing_turns,
                }
            },
        )
        .collect();
    by_agent.sort_by(|a, b| {
        b.totals
            .total_tokens
            .cmp(&a.totals.total_tokens)
            .then_with(|| a.agent.cmp(&b.agent))
    });

    // Finalize per-project
    let mut by_project: Vec<ProjectBreakdown> = project_map
        .into_iter()
        .map(|(project, (mut t, agents, last_activity_unix))| {
            t.estimated_api_cost_usd = round6(t.estimated_api_cost_usd);
            t.estimated_cache_savings_usd = round6(t.estimated_cache_savings_usd);
            let cache_hit_ratio = t.cache_hit_ratio();
            ProjectBreakdown {
                project,
                totals: t,
                cache_hit_ratio,
                agents: agents.into_iter().collect(),
                last_activity_unix,
            }
        })
        .collect();
    by_project.sort_by(|a, b| {
        b.totals
            .total_tokens
            .cmp(&a.totals.total_tokens)
            .then_with(|| a.project.cmp(&b.project))
    });

    // Finalize heatmap
    let max_day_tokens = day_map.values().map(|v| v.1).max().unwrap_or(0);
    let activity_heatmap = day_map
        .into_iter()
        .map(|(date, (turns, total_tokens, cost))| {
            let level = if total_tokens == 0 || max_day_tokens == 0 {
                if turns > 0 { 1 } else { 0 }
            } else {
                let ratio = total_tokens as f64 / max_day_tokens as f64;
                if ratio >= 0.75 {
                    4
                } else if ratio >= 0.50 {
                    3
                } else if ratio >= 0.25 {
                    2
                } else {
                    1
                }
            };
            HeatmapDay {
                date,
                turns,
                total_tokens,
                estimated_api_cost_usd: round6(cost),
                level,
            }
        })
        .collect();

    // Finalize cache intelligence
    let idle_specs = [
        ("<1m", 0u64, Some(59u64)),
        ("1-5m", 60, Some(299)),
        ("5-15m", 300, Some(899)),
        ("15-60m", 900, Some(3599)),
        (">60m", 3600, None),
    ];
    let idle_gap_histogram = idle_specs
        .into_iter()
        .enumerate()
        .map(|(i, (label, min_secs, max_secs))| {
            let (turns, sum, cnt) = idle_buckets[i];
            IdleGapBucket {
                label: label.to_string(),
                min_secs,
                max_secs,
                turns,
                avg_first_call_hit_pct: if cnt > 0 {
                    Some(((sum / cnt as f64) * 10.0).round() / 10.0)
                } else {
                    None
                },
            }
        })
        .collect();

    let reuse_multiplier = if totals.cache_write_tokens > 0 {
        Some(round2(
            totals.cache_read_tokens as f64 / totals.cache_write_tokens as f64,
        ))
    } else {
        None
    };

    let context_anatomy = ContextAnatomySummary {
        sampled_turns: ctx_samples,
        avg_ctx_base: (ctx_samples > 0).then(|| (ctx_base_sum / ctx_samples as u128) as u64),
        avg_ctx_fixed: (ctx_samples > 0).then(|| (ctx_fixed_sum / ctx_samples as u128) as u64),
        avg_ctx_carry: (ctx_samples > 0).then(|| (ctx_carry_sum / ctx_samples as u128) as u64),
        avg_ctx_growth: (ctx_samples > 0).then(|| (ctx_growth_sum / ctx_samples as u128) as u64),
    };

    let cache_intelligence = CacheIntelligence {
        overall_hit_ratio: totals.cache_hit_ratio(),
        reuse_multiplier,
        avg_first_call_hit_pct: if first_call_samples > 0 {
            Some(((first_call_hit_sum / first_call_samples as f64) * 10.0).round() / 10.0)
        } else {
            None
        },
        first_call_samples,
        estimated_cache_savings_usd: totals.estimated_cache_savings_usd,
        root_causes,
        idle_gap_histogram,
        context_anatomy,
    };

    // Finalize overall latency
    let ttft_samples = all_ttft.len();
    let (ttft_p50_ms, ttft_p95_ms, ttft_max_ms) = percentiles(&mut all_ttft);
    let latency = LatencySummary {
        ttft_samples,
        ttft_p50_ms,
        ttft_p95_ms,
        ttft_max_ms,
    };

    // Custom event counts
    let mut custom_event_counts = BTreeMap::new();
    for ev in events {
        *custom_event_counts.entry(ev.kind.clone()).or_insert(0) += 1;
    }

    AnalyticsReport {
        generated_at: now_unix,
        granularity: query.granularity,
        tz_offset_secs: tz_offset,
        totals,
        cache_intelligence,
        latency,
        decisions,
        time_series,
        billing_blocks,
        by_model,
        by_agent,
        by_project,
        activity_heatmap,
        missing_pricing_models: missing_pricing.into_iter().collect(),
        unreadable_rows,
        custom_event_counts,
    }
}

/// What the agent said this turn cost, in USD. On a plan it is what the turn would have cost.
pub(crate) fn reported_cost(row: &Value) -> Option<f64> {
    row["cost_usd"].as_f64().filter(|usd| usd.is_finite() && *usd >= 0.0)
}

/// Maps each session directory under `<state_root>` to its `folder` path from `resume.json`.
pub(crate) fn map_session_dirs_to_projects(root: &Path) -> BTreeMap<PathBuf, String> {
    let mut map = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(crate::session_index::sessions_dir(root)) else {
        return map;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let resume = dir.join(crate::KEPT);
        let Ok(bytes) = std::fs::read(&resume) else {
            continue;
        };
        let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        if let Some(folder) = val["folder"].as_str()
            && !folder.is_empty()
        {
            map.insert(dir, folder.to_string());
        }
    }
    map
}

fn resolve_project_for_job(job_str: &str, session_projects: &BTreeMap<PathBuf, String>) -> String {
    if job_str.is_empty() {
        return "(unattributed)".to_string();
    }
    let job_path = Path::new(job_str);
    if let Some(parent) = job_path.parent() {
        if let Some(folder) = session_projects.get(parent) {
            return folder.clone();
        }
        // Fallback: check grandparent if nested inside a jobs subdir
        if let Some(grand) = parent.parent()
            && let Some(folder) = session_projects.get(grand)
        {
            return folder.clone();
        }
        if let Some(name) = parent.file_name().and_then(|n| n.to_str()) {
            return format!("session:{name}");
        }
    }
    "(unattributed)".to_string()
}

fn percentiles(samples: &mut [u64]) -> (Option<u64>, Option<u64>, Option<u64>) {
    if samples.is_empty() {
        return (None, None, None);
    }
    samples.sort_unstable();
    let n = samples.len();
    let p50 = samples[(n - 1) / 2];
    let p95_idx = ((n - 1) * 95) / 100;
    let p95 = samples[p95_idx];
    let max = samples[n - 1];
    (Some(p50), Some(p95), Some(max))
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

fn round4(x: f64) -> f64 {
    (x * 10_000.0).round() / 10_000.0
}

fn round6(x: f64) -> f64 {
    (x * 1_000_000.0).round() / 1_000_000.0
}

/// Howard Hinnant's civil-from-days algorithm: days since 1970-01-01 -> (year, month 1..=12, day 1..=31).
fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y as i32, m as u32, d as u32)
}

/// Inverse civil-to-days: (year, month 1..=12, day 1..=31) -> days since 1970-01-01.
fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = i64::from(y) - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m_adj = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * m_adj + 2) / 5 + u64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Computes bucket label and [start_unix, end_unix) in UTC for a timestamp shifted by `tz_offset`.
pub(crate) fn bucket_key(at: u64, tz_offset: i64, granularity: Granularity) -> (String, u64, u64) {
    let local = at as i64 + tz_offset;
    let days = local.div_euclid(86_400);
    let secs_in_day = local.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    match granularity {
        Granularity::Hourly => {
            let hour = secs_in_day / 3600;
            let start_local = days * 86_400 + hour * 3600;
            let start_unix = (start_local - tz_offset).max(0) as u64;
            (
                format!("{y:04}-{m:02}-{d:02}T{hour:02}:00"),
                start_unix,
                start_unix + 3600,
            )
        }
        Granularity::Daily => {
            let start_local = days * 86_400;
            let start_unix = (start_local - tz_offset).max(0) as u64;
            (format!("{y:04}-{m:02}-{d:02}"), start_unix, start_unix + 86_400)
        }
        Granularity::Weekly => {
            // Monday-anchored week (1970-01-01 was Thursday, weekday index 3 with Mon=0)
            let dow = (days + 3).rem_euclid(7);
            let monday = days - dow;
            let (wy, wm, wd) = civil_from_days(monday);
            let start_local = monday * 86_400;
            let start_unix = (start_local - tz_offset).max(0) as u64;
            (format!("{wy:04}-{wm:02}-{wd:02}"), start_unix, start_unix + 7 * 86_400)
        }
        Granularity::Monthly => {
            let start_days = days_from_civil(y, m, 1);
            let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
            let end_days = days_from_civil(ny, nm, 1);
            let start_unix = (start_days * 86_400 - tz_offset).max(0) as u64;
            let end_unix = (end_days * 86_400 - tz_offset).max(0) as u64;
            (format!("{y:04}-{m:02}"), start_unix, end_unix)
        }
    }
}

/// Formats a compact human-readable summary of an `AnalyticsReport` for CLI output.
pub fn format_summary(report: &AnalyticsReport) -> String {
    let t = &report.totals;
    let hit = report
        .cache_intelligence
        .overall_hit_ratio
        .map_or("n/a".into(), |r| format!("{:.1}%", r * 100.0));
    let mut lines = vec![format!(
        "Analytics ({} turns: {} known, {} unknown, {} limit hits)",
        t.turns, t.known_turns, t.unknown_turns, t.limit_hit_turns
    )];
    lines.push(format!(
        "  Tokens: {} total ({} in · {} cache-read · {} cache-write · {} out)",
        t.total_tokens, t.input_tokens, t.cache_read_tokens, t.cache_write_tokens, t.output_tokens
    ));
    lines.push(format!(
        "  Cache:  hit {hit} · est. savings ${:.4} · API-equiv cost ${:.4}",
        t.estimated_cache_savings_usd, t.estimated_api_cost_usd
    ));
    if let Some(p50) = report.latency.ttft_p50_ms {
        let p95 = report.latency.ttft_p95_ms.unwrap_or(p50);
        lines.push(format!(
            "  TTFT:   p50 {p50} ms · p95 {p95} ms ({} samples)",
            report.latency.ttft_samples
        ));
    }
    if !report.by_agent.is_empty() {
        lines.push("  Agents:".into());
        for a in &report.by_agent {
            let ahit = a.cache_hit_ratio.map_or("n/a".into(), |r| format!("{:.1}%", r * 100.0));
            lines.push(format!(
                "    {:<10} {:>6} turns  {:>12} tok  cache {:>5}  ${:.4}",
                a.agent, a.totals.turns, a.totals.total_tokens, ahit, a.totals.estimated_api_cost_usd
            ));
        }
    }
    if !report.missing_pricing_models.is_empty() {
        lines.push(format!(
            "  Unpriced models: {}",
            report.missing_pricing_models.join(", ")
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn honest_accounting_keeps_unknown_turns_separate_and_computes_cache_savings() {
        let rows = vec![
            json!({
                "at": 1_750_000_000u64,
                "agent": "claude",
                "model": "claude-sonnet-4-5",
                "billing": "plan",
                "surface": "cli",
                "job": "/state/s1/j1",
                "input": 100_000,
                "cache_read": 900_000,
                "cache_write": 50_000,
                "output": 10_000,
                "ttft_ms": 420,
                "first_call_hit_pct": 90.0,
                "first_call_idle_s": 45
            }),
            json!({
                "at": 1_750_000_600u64,
                "agent": "claude",
                "model": "claude-sonnet-4-5",
                "billing": "plan",
                "surface": "cli",
                "job": "/state/s1/j2",
                "unknown": true,
                "ttft_ms": 980,
                "first_call_hit_pct": 12.0,
                "first_call_idle_s": 400
            }),
            json!({
                "at": 1_750_001_200u64,
                "agent": "codex",
                "model": "custom-local-7b",
                "billing": "api",
                "surface": "cli",
                "job": "/state/s2/j1",
                "input": 20_000,
                "cache_read": 0,
                "cache_write": 0,
                "output": 2_000,
                "limit": {"kind": "rate", "resets_at": 1_750_005_000u64}
            }),
        ];
        let mut projects = BTreeMap::new();
        projects.insert(PathBuf::from("/state/s1"), "/Users/dev/ringo".into());
        let query = AnalyticsQuery {
            tz_offset_secs: Some(0),
            granularity: Granularity::Daily,
            ..Default::default()
        };
        let report = build_report_from_rows(&rows, 1, &projects, &[], &query, 1_750_002_000);
        assert_eq!(report.totals.turns, 3);
        assert_eq!(report.totals.known_turns, 2);
        assert_eq!(report.totals.unknown_turns, 1);
        assert_eq!(report.totals.limit_hit_turns, 1);
        assert_eq!(report.totals.total_tokens, 1_082_000);
        assert_eq!(report.unreadable_rows, 1);
        assert_eq!(report.missing_pricing_models, vec!["custom-local-7b"]);
        assert!(report.totals.estimated_api_cost_usd > 0.0);
        assert!(report.totals.estimated_cache_savings_usd > 2.0);
        assert_eq!(report.cache_intelligence.root_causes.healthy_warm_turns, 1);
        assert_eq!(report.cache_intelligence.root_causes.ttl_5m_expiry_turns, 1);
        assert_eq!(report.by_project[0].project, "/Users/dev/ringo");
        assert_eq!(report.billing_blocks.len(), 1);
        assert!(report.billing_blocks[0].is_active);
        assert_eq!(report.latency.ttft_p50_ms, Some(420));
        assert_eq!(report.latency.ttft_p95_ms, Some(420));
        assert_eq!(report.latency.ttft_max_ms, Some(980));
        assert_eq!(report.decisions.rate_limit_hits, 1);
    }

    #[test]
    fn a_price_is_of_one_model_and_never_a_guess() {
        let input = |m: &str| default_pricing_for_model(m).map(|p| p.input_per_mtok);
        assert_eq!(input("claude-opus-5-6"), Some(4.0));
        assert_eq!(input("claude-opus-5-6[1m]"), Some(4.0));
        assert_eq!(input("claude-opus-4-20250514"), Some(15.0));
        assert_eq!(input("claude-opus-4-5-20251101"), Some(5.0));
        assert_eq!(input("gpt-5.4-mini"), Some(0.75));
        assert_eq!(input("gemini-helium-high"), Some(1.5));
        for unknown in ["claude-opus-6", "claude-opus-4-9", "gpt-5.4-huge", "gpt-6.5-sol", ""] {
            assert_eq!(input(unknown), None, "{unknown}");
        }
    }

    #[test]
    fn billing_blocks_split_across_five_hour_boundaries() {
        let rows = vec![
            json!({"at": 1_750_000_000u64, "agent": "claude", "input": 1000, "cache_read": 0, "cache_write": 0, "output": 100}),
            json!({"at": 1_750_020_000u64, "agent": "claude", "input": 2000, "cache_read": 0, "cache_write": 0, "output": 200}),
        ];
        let query = AnalyticsQuery {
            tz_offset_secs: Some(0),
            ..Default::default()
        };
        let report = build_report_from_rows(&rows, 0, &BTreeMap::new(), &[], &query, 1_750_025_000);
        assert_eq!(report.billing_blocks.len(), 2);
        assert!(!report.billing_blocks[0].is_active);
        assert!(report.billing_blocks[1].is_active);
    }

    #[test]
    fn emit_and_read_events_round_trip_and_reject_control_chars() {
        let dir = std::env::temp_dir().join(format!("ringo-analytics-{}", crate::task::request_id()));
        let bad = AnalyticsEvent {
            at: 100,
            kind: "bad\nkind".into(),
            agent: None,
            model: None,
            duration_ms: None,
            outcome: None,
            tags: BTreeMap::new(),
        };
        assert!(emit(&dir, bad).is_err());

        let good = AnalyticsEvent {
            at: 1_750_000_000,
            kind: "gui.analytics_opened".into(),
            agent: Some("claude".into()),
            model: None,
            duration_ms: Some(12),
            outcome: Some("ok".into()),
            tags: BTreeMap::from([("page".into(), "overview".into())]),
        };
        emit(&dir, good.clone()).unwrap();
        let read = read_events(&dir, Some(1_749_999_000), Some(1_750_001_000));
        assert_eq!(read, vec![good]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
