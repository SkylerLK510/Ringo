//! What each model used and cost over time, for a chart: one row for a model of an agent, with a value for every span
//! of the period, those with nothing in them included. It reads `usage.jsonl` when asked and keeps nothing.
//!
//! Money the owner was billed for (turns on an API key) is kept apart from what turns on a plan would have cost.

use crate::analytics::{Granularity, bucket_key, default_pricing_for_model, reported_cost};
use crate::limits;
use crate::usage_ledger::{JsonlUsageLedger, UsageReader};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

const HOUR: u64 = 3600;
const DAY: u64 = 24 * HOUR;
/// Days shown one by one when the period is all there is. With more, a span is a week.
const MOST_DAYS: u64 = 62;

/// How far back to look. Every one ends with the span that is running now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Back {
    /// 24 spans of an hour.
    Day,
    /// 7 spans of a day.
    Week,
    /// 30 spans of a day.
    Month,
    All,
}

/// What a model did in one span, or in all of them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Used {
    pub turns: u64,
    /// Turns that did not say what they used. They are in `turns` and in nothing else.
    pub unknown_turns: u64,
    /// Turns that said what they used, on a model with no known price. Their cost is in neither amount.
    pub unpriced_turns: u64,
    pub input: u64,
    pub cached: u64,
    pub output: u64,
    /// Billed to an API key.
    pub billed_usd: f64,
    /// What turns on a plan would have cost at API prices.
    pub plan_usd: f64,
}

impl Used {
    pub fn tokens(&self) -> u64 {
        self.input + self.cached + self.output
    }

    pub fn usd(&self) -> f64 {
        self.billed_usd + self.plan_usd
    }

    fn add(&mut self, more: &Used) {
        self.turns += more.turns;
        self.unknown_turns += more.unknown_turns;
        self.unpriced_turns += more.unpriced_turns;
        self.input += more.input;
        self.cached += more.cached;
        self.output += more.output;
        self.billed_usd += more.billed_usd;
        self.plan_usd += more.plan_usd;
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModelUse {
    pub agent: String,
    /// `None`: the agent did not say which model it ran on.
    pub model: Option<String>,
    pub total: Used,
    /// One for each of `Report::spans`.
    pub spans: Vec<Used>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub granularity: Granularity,
    /// Where each span starts, in Unix seconds, oldest first.
    pub spans: Vec<u64>,
    /// Every model that was ever used, the most used of all time first, so its place does not depend on the period.
    pub models: Vec<ModelUse>,
}

pub fn report(root: &Path, back: Back) -> Report {
    let rows = JsonlUsageLedger::new(root.join("usage.jsonl")).read_rows();
    let now = limits::unix_now();
    of_rows(&rows.0, back, now, &|at| limits::local_offset(at).unwrap_or(0))
}

/// `offset` is how far the owner's clock is from UTC at a moment, in seconds: a period may hold a change of the clocks.
fn of_rows(rows: &[Value], back: Back, now: u64, offset: &dyn Fn(u64) -> i64) -> Report {
    let first = rows
        .iter()
        .filter_map(|r| r["at"].as_u64())
        .min()
        .unwrap_or(now)
        .min(now);
    let (granularity, oldest) = match back {
        Back::Day => (Granularity::Hourly, now - now.min(23 * HOUR)),
        Back::Week => (Granularity::Daily, now - now.min(6 * DAY)),
        Back::Month => (Granularity::Daily, now - now.min(29 * DAY)),
        Back::All if now - first <= MOST_DAYS * DAY => (Granularity::Daily, first),
        Back::All => (Granularity::Weekly, first),
    };
    let start = |at: u64| bucket_key(at, offset(at), granularity).1;
    let step = match granularity {
        Granularity::Hourly => HOUR,
        Granularity::Weekly => 7 * DAY,
        _ => DAY,
    };
    let mut spans = vec![start(oldest)];
    loop {
        // from the middle of the next one: where the clocks change, a day is an hour longer or shorter
        let next = start(spans[spans.len() - 1] + step + step / 2);
        if next > now || next <= spans[spans.len() - 1] {
            break;
        }
        spans.push(next);
    }
    let mut models: BTreeMap<(String, Option<String>), (u64, ModelUse)> = BTreeMap::new();
    for row in rows {
        let Some(at) = row["at"].as_u64() else {
            continue;
        };
        let model = row["model"].as_str().map(str::to_string);
        let agent = agent_of(row["agent"].as_str().unwrap_or_default(), model.as_deref());
        let used = used_by(row, model.as_deref());
        let (ever, kept) = models.entry((agent.clone(), model.clone())).or_insert_with(|| {
            let none = ModelUse {
                agent,
                model,
                total: Used::default(),
                spans: vec![Used::default(); spans.len()],
            };
            (0, none)
        });
        *ever += used.tokens();
        if at >= spans[0] {
            let span = spans.partition_point(|s| *s <= at) - 1;
            kept.spans[span].add(&used);
            kept.total.add(&used);
        }
    }
    let mut models: Vec<_> = models.into_values().collect();
    models.sort_by_key(|(ever, _)| std::cmp::Reverse(*ever)); // the names keep the order of those that are even
    Report {
        granularity,
        spans,
        models: models.into_iter().map(|(_, m)| m).collect(),
    }
}

/// Ringo's own small jobs run on the owner's plans too. They count under the agent whose model they used.
fn agent_of(name: &str, model: Option<&str>) -> String {
    let at_work = match (name, model) {
        ("own-check" | "reader", Some(m)) if m.starts_with("claude") => "claude",
        ("own-check" | "reader", Some(m)) if m.starts_with("gpt") => "codex",
        ("", _) => "unknown",
        _ => name,
    };
    at_work.to_string()
}

fn used_by(row: &Value, model: Option<&str>) -> Used {
    let mut used = Used {
        turns: 1,
        ..Used::default()
    };
    let cost = if row["unknown"] == true {
        used.unknown_turns = 1;
        reported_cost(row)
    } else {
        let n = |key: &str| row[key].as_u64().unwrap_or(0);
        let (input, read, write, output) = (n("input"), n("cache_read"), n("cache_write"), n("output"));
        (used.input, used.cached, used.output) = (input + write, read, output);
        let listed = || Some(default_pricing_for_model(model?)?.cost_usd(input, read, write, output));
        let cost = reported_cost(row).or_else(listed);
        used.unpriced_turns = u64::from(cost.is_none() && used.tokens() > 0);
        cost
    };
    match row["billing"].as_str() {
        Some("api") => used.billed_usd = cost.unwrap_or(0.0),
        _ => used.plan_usd = cost.unwrap_or(0.0),
    }
    used
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: u64 = 1_798_740_000; // 2026-12-31 18:00 UTC

    #[test]
    fn every_span_is_there_and_a_bill_is_apart_from_a_plan() {
        let rows = [
            json!({"at": NOW - 40 * DAY, "agent": "codex", "model": "gpt-6.2-sol", "input": 9_000_000}),
            json!({"at": NOW - DAY, "agent": "claude", "model": "claude-opus-5-6", "input": 1_000_000, "output": 100_000}),
            json!({"at": NOW, "agent": "claude", "model": "claude-opus-5-6", "billing": "api", "input": 5, "cost_usd": 0.75}),
            json!({"at": NOW, "agent": "own-check", "model": "claude-opus-5-6", "unknown": true}),
            json!({"at": NOW, "agent": "mine", "model": "homemade", "input": 7}),
        ];
        let week = of_rows(&rows, Back::Week, NOW, &|_| 0);
        assert_eq!(week.spans.len(), 7);
        assert!(week.spans.windows(2).all(|w| w[1] - w[0] == DAY));
        let names: Vec<_> = week.models.iter().map(|m| m.agent.as_str()).collect();
        assert_eq!(names, ["codex", "claude", "mine"], "the order is of all time");
        assert_eq!(week.models[0].total, Used::default());
        let claude = &week.models[1];
        assert_eq!((claude.total.turns, claude.total.unknown_turns), (3, 1));
        assert_eq!((claude.total.plan_usd, claude.total.billed_usd), (6.0, 0.75));
        assert_eq!((claude.spans[5].tokens(), claude.spans[6].tokens()), (1_100_000, 5));
        assert_eq!(week.models[2].total.unpriced_turns, 1);
        assert_eq!(of_rows(&rows, Back::Day, NOW, &|_| 0).spans.len(), 24);
        assert_eq!(of_rows(&rows, Back::Month, NOW, &|_| 0).spans.len(), 30);
        assert_eq!(of_rows(&rows, Back::All, NOW, &|_| 0).spans.len(), 41);
        assert_eq!(of_rows(&[], Back::All, NOW, &|_| 0).spans.len(), 1);
    }

    #[test]
    fn days_stay_whole_when_the_clocks_change() {
        let change = 1_793_512_800; // 2026-11-01 06:00 UTC, when New York goes from 4 to 5 hours behind
        let clock = |at: u64| if at < change { -4 * 3600 } else { -5 * 3600 };
        let week = of_rows(&[], Back::Week, change + 3 * DAY, &clock);
        assert_eq!(week.spans.len(), 7);
        let long = week.spans.windows(2).filter(|w| w[1] - w[0] == 25 * HOUR).count();
        assert_eq!(long, 1);
    }
}
