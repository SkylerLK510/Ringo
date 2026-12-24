//! The owner's choice to bill an API key for one agent. Off until they turn it on. Never a fallback.

use crate::state_file;
use crate::state_root;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AgentBill {
    /// `plan` or `api`.
    pub mode: String,
    /// Daily stop: dollars for Claude, tokens for Codex. None until asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
    #[serde(default)]
    pub spent: f64,
    /// UTC day this spent count belongs to (`YYYY-MM-DD`).
    #[serde(default)]
    pub day: String,
}

impl Default for AgentBill {
    fn default() -> Self {
        Self {
            mode: "plan".into(),
            limit: None,
            spent: 0.0,
            day: String::new(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    agents: BTreeMap<String, AgentBill>,
}

static CACHE: Mutex<Option<File>> = Mutex::new(None);

fn path() -> PathBuf {
    state_root().join("billing.json")
}

fn today() -> String {
    // UTC day is enough for a stop between turns.
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = secs / 86400;
    // Civil date from Unix day count (Howard Hinnant).
    let z = days as i64 + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

fn load() -> File {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(file) = cache.as_ref() {
        return file.clone();
    }
    let path = path();
    let file: File = fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    *cache = Some(file.clone());
    file
}

fn save(file: &File) -> Result<(), String> {
    let path = path();
    let _lock = state_file::lock(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let bytes = serde_json::to_vec_pretty(file).map_err(|e| e.to_string())?;
    state_file::replace(&path, &bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some(file.clone());
    Ok(())
}

pub fn reload() {
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

pub fn of(agent: &str) -> AgentBill {
    let mut bill = load().agents.get(agent).cloned().unwrap_or_default();
    let day = today();
    if bill.day != day {
        bill.spent = 0.0;
        bill.day = day;
    }
    bill
}

pub fn bills_api(agent: &str) -> bool {
    of(agent).mode == "api"
}

pub fn claude_api() -> bool {
    bills_api("claude")
}

pub fn codex_api() -> bool {
    bills_api("codex")
}

/// The one variable this agent may see, when it bills a key.
pub fn key_var(agent: &str) -> Option<&'static str> {
    match agent {
        "claude" if claude_api() => Some("ANTHROPIC_API_KEY"),
        _ => None,
    }
}

pub fn show() -> String {
    let mut lines = vec![
        "What each agent bills. The subscription is the default. A key is used only for an agent you chose.".into(),
        "agy, Grok and added agents: plan only; a key has not been tried for them.".into(),
    ];
    for name in ["claude", "codex"] {
        let bill = of(name);
        let limit = bill
            .limit
            .map(|n| {
                if name == "claude" {
                    format!("${n:.2} a day")
                } else {
                    format!("{n:.0} tokens a day")
                }
            })
            .unwrap_or_else(|| "no daily limit".into());
        lines.push(format!("  {name}: {} ({limit})", bill.mode));
    }
    lines.push("  /billing claude api DOLLARS · /billing codex api TOKENS · /billing AGENT plan".into());
    lines.join("\n")
}

pub fn set_plan(agent: &str) -> Result<String, String> {
    if agent != "claude" && agent != "codex" {
        return Err(format!("{agent} stays on the plan: a key has not been tried for it"));
    }
    let mut file = load();
    file.agents.insert(agent.into(), AgentBill::default());
    save(&file)?;
    Ok(format!("{agent} bills the plan again"))
}

pub fn set_api(agent: &str, limit: f64) -> Result<String, String> {
    if agent != "claude" && agent != "codex" {
        return Err(format!("{agent} stays on the plan: a key has not been tried for it"));
    }
    if !(limit.is_finite() && limit > 0.0) {
        return Err("give a daily limit above zero: dollars for Claude, tokens for Codex".into());
    }
    let var = if agent == "claude" {
        "ANTHROPIC_API_KEY"
    } else {
        "OPENAI_API_KEY"
    };
    if std::env::var(var).ok().filter(|v| !v.is_empty()).is_none()
        && !(agent == "codex" && std::env::var("CODEX_API_KEY").ok().filter(|v| !v.is_empty()).is_some())
    {
        return Err(format!(
            "{var} is not set in the environment Ringo was started in. Ringo keeps the name, never the key"
        ));
    }
    let mut file = load();
    file.agents.insert(
        agent.into(),
        AgentBill {
            mode: "api".into(),
            limit: Some(limit),
            spent: 0.0,
            day: today(),
        },
    );
    save(&file)?;
    Ok(format!(
        "{agent} will bill an API key. Each turn then costs money. The daily stop is between turns, so one long turn can go past it"
    ))
}

pub fn over_limit(agent: &str) -> Option<String> {
    let bill = of(agent);
    if bill.mode != "api" {
        return None;
    }
    let limit = bill.limit?;
    (bill.spent >= limit).then(|| {
        format!(
            "{agent} has reached its daily API limit; the next turn does not start. /billing {agent} plan goes back"
        )
    })
}

pub fn add_spent(agent: &str, amount: f64) {
    if !bills_api(agent) || amount <= 0.0 {
        return;
    }
    let mut file = load();
    let mut bill = of(agent);
    bill.spent += amount;
    file.agents.insert(agent.into(), bill);
    let _ = save(&file);
}

pub fn handle(args: &str) -> Result<String, String> {
    let mut words = args.split_whitespace();
    match (words.next(), words.next(), words.next()) {
        (None, _, _) => Ok(show()),
        (Some(agent), Some("plan"), None) => set_plan(agent),
        (Some(agent), Some("api"), Some(limit)) => {
            let n: f64 = limit.parse().map_err(|_| "the daily limit is a number")?;
            set_api(agent, n)
        }
        (Some(_), Some("api"), None) => Err(
            "say the daily limit too: dollars for Claude, tokens for Codex. Each turn then costs money, and one long turn can go past the stop"
                .into(),
        ),
        _ => Err("/billing · /billing AGENT api LIMIT · /billing AGENT plan".into()),
    }
}

/// A key typed into the message box is refused.
pub fn typed_key(text: &str) -> bool {
    text.split_whitespace().any(|w| {
        let w = w.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_');
        (w.starts_with("sk-") && w.len() > 20) || (w.starts_with("sk-ant-") && w.len() > 20)
    })
}

pub fn receipt_label(agent: &str) -> &'static str {
    if bills_api(agent) { "api" } else { "plan" }
}
