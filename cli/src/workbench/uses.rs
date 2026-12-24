//! How agents use the tool, so that it can be made better from what happened and not from a guess: one line a call
//! with the names of its steps, which of them failed, and sizes. No code, path, command or search text is kept.

use super::{Event, Reply, script};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Past about this size nothing more is added: enough for tens of thousands of calls.
const MOST: u64 = 8 << 20;
const STEPS: [&str; 19] = [
    "show", "find", "refs", "edit", "after", "before", "write", "delete", "move", "run", "start", "term", "type",
    "press", "wait", "stop", "agent", "diff", "undo",
];

pub fn file(root: &Path) -> PathBuf {
    root.join("native-uses.jsonl")
}

/// Words that are no step here and that models know from other tools. Only these are kept as they were written.
const KNOWN: [&str; 32] = [
    "append", "apply", "bash", "cargo", "cat", "cd", "commit", "cp", "create", "echo", "git", "glob", "grep", "head",
    "insert", "ls", "make", "mkdir", "mv", "npm", "open", "patch", "pytest", "python3", "read", "rename", "replace",
    "rg", "rm", "search", "sed", "tail",
];

pub(super) fn word(label: &str) -> &str {
    label.split(' ').next().unwrap_or("").trim_end_matches('!')
}

/// Adds one call. A log that cannot be written never stands in the way of the work.
pub fn add(path: &Path, agent: &str, script: &str, reply: &Reply, took: Duration, repeated: bool) {
    if std::fs::metadata(path).is_ok_and(|m| m.len() > MOST) {
        return;
    }
    let mut steps: BTreeMap<String, u32> = BTreeMap::new();
    let mut unknown: Vec<&str> = Vec::new();
    for step in script::parse(script) {
        let label = step.label();
        // a word that is no step tells what a model reached for; one that is not on the list may be code or a name
        if let script::Step::Bad(why) = &step
            && let Some((said, _)) = why.strip_prefix('`').and_then(|w| w.split_once("` is not a step"))
        {
            unknown.push(KNOWN.iter().find(|k| **k == said).unwrap_or(&"other"));
        }
        *steps.entry(word(&label).to_string()).or_default() += 1;
    }
    let mut failed: BTreeMap<&str, u32> = BTreeMap::new();
    let ran = reply.events.iter().filter_map(|e| match e {
        Event::Step(text) if text.starts_with("✗ $ ") && !text.ends_with("not run") => Some("run"),
        _ => None,
    });
    for name in reply.refused.iter().map(String::as_str).chain(ran) {
        if let Some(name) = STEPS.iter().find(|s| **s == name) {
            *failed.entry(name).or_default() += 1;
        }
    }
    let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let line = json!({"at": at.map_or(0, |d| d.as_secs()), "agent": agent, "steps": steps, "failed": failed,
                      "repeated_failure": repeated, "unknown": unknown, "in": script.len(), "out": reply.text.len(), "ms": took.as_millis() as u64});
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    if let Ok(mut log) = options.open(path) {
        // one write, so that lines of agents at work side by side do not mix
        let _ = log.write_all(format!("{line}\n").as_bytes());
    }
}

#[derive(Default)]
struct Sum {
    calls: u64,
    single: u64,
    repeats: u64,
    steps: BTreeMap<String, u64>,
    failed: BTreeMap<String, u64>,
    unknown: BTreeMap<String, u64>,
    sent: u64,
    got: u64,
}

/// What the log says, one paragraph an agent.
pub fn report(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut agents: BTreeMap<String, Sum> = BTreeMap::new();
    for line in text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
        let sum = agents
            .entry(line["agent"].as_str().unwrap_or("?").to_string())
            .or_default();
        let mut n = 0;
        for (key, into) in [("steps", &mut sum.steps), ("failed", &mut sum.failed)] {
            for (name, count) in line[key].as_object().into_iter().flatten() {
                let count = count.as_u64().unwrap_or(0);
                *into.entry(name.clone()).or_default() += count;
                n += if key == "steps" { count } else { 0 };
            }
        }
        for name in line["unknown"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            *sum.unknown.entry(name.to_string()).or_default() += 1;
        }
        sum.calls += 1;
        sum.repeats += u64::from(line["repeated_failure"] == true);
        sum.single += u64::from(n <= 1);
        sum.sent += line["in"].as_u64().unwrap_or(0);
        sum.got += line["out"].as_u64().unwrap_or(0);
    }
    if agents.is_empty() {
        return format!("no calls are counted yet in {}", path.display());
    }
    let most = |counts: &BTreeMap<String, u64>| {
        let mut all: Vec<_> = counts.iter().collect();
        all.sort_by_key(|(name, n)| (std::cmp::Reverse(**n), (*name).clone()));
        all.iter()
            .take(8)
            .map(|(name, n)| format!("{name} {n}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut out = Vec::new();
    for (agent, s) in &agents {
        let steps: u64 = s.steps.values().sum();
        out.push(format!(
            "{agent}: {} calls, {:.1} steps a call, {}% with a single step\n  steps: {}\n  about {} bytes sent and {} returned a call",
            s.calls,
            steps as f64 / s.calls as f64,
            100 * s.single / s.calls,
            most(&s.steps),
            s.sent / s.calls,
            s.got / s.calls,
        ));
        if s.repeats > 0 {
            let word = if s.repeats == 1 { "retry" } else { "retries" };
            out.push(format!("  consecutive identical failed calls: {} {word}", s.repeats));
        }
        if !s.failed.is_empty() {
            let part = |(name, n): (&String, &u64)| {
                let of = s.steps.get(name).copied().unwrap_or(0).max(*n);
                format!("{name} {n} of {of}")
            };
            out.push(format!(
                "  failed: {}",
                s.failed.iter().map(part).collect::<Vec<_>>().join(", ")
            ));
        }
        if !s.unknown.is_empty() {
            out.push(format!("  tried, but not a step: {}", most(&s.unknown)));
        }
    }
    out.join("\n")
}
