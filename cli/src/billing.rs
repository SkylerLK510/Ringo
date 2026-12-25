//! Which agents bill an API key in place of the owner's plan. None, until the owner says so for one of them; a plan that is
//! used up never leads here. Ringo keeps the choice, a daily limit and what was spent, and never the key: it is read from
//! the environment Ringo was started in, for one launch at a time.

use crate::registry::{Adapter, Agent};
use crate::schedules::{SystemTz, WallTz, now_unix};
use crate::state_file;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

const FILE: &str = "billing.json";
/// The agents a key was tried with.
const ACCOUNTS: [&str; 2] = ["claude", "codex"];

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
struct Account {
    /// The most for one day, in dollars (Claude) or tokens (Codex). With none, the agent is on its plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    daily_limit: Option<f64>,
    #[serde(default)]
    spent: f64,
    /// The day `spent` is of, by the clock on the wall (`YYYY-MM-DD`).
    #[serde(default)]
    day: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    agents: BTreeMap<String, Account>,
}

/// A key for one launch, and where it came from.
pub struct Key {
    /// Whose account it bills: `claude` or `codex`.
    pub account: &'static str,
    var: &'static str,
    value: String,
    /// What is left of the day's limit.
    pub left: f64,
}

impl Key {
    /// Gives it to Claude Code, which takes a key from its environment. Claude Code then keeps it, and whatever else looks
    /// like a key, from the commands and MCP servers it starts.
    pub fn give(&self, cmd: &mut Command) {
        cmd.env(self.var, &self.value)
            .env("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB", "1");
    }

    /// The request that signs a Codex app server in with it. Codex ignores a key in its environment, and would write this one
    /// to its login file without `cli_auth_credentials_store="ephemeral"`.
    pub fn codex_login(&self) -> String {
        serde_json::json!({"id": crate::parse::CODEX_LOGIN_ID, "method": "account/login/start",
                           "params": {"type": "apiKey", "apiKey": self.value}})
        .to_string()
    }
}

fn today() -> String {
    let now = SystemTz.local_at(now_unix());
    format!("{:04}-{:02}-{:02}", now.year, now.month, now.day)
}

/// The account an agent's turns would bill: its own, or that of the agent a specialist is made from.
fn account_of(agent: Agent) -> Option<&'static str> {
    let spec = agent.spec();
    let account = match spec.adapter {
        Adapter::Claude => ACCOUNTS[0],
        Adapter::Codex => ACCOUNTS[1],
        Adapter::Agy | Adapter::Local | Adapter::Plain | Adapter::Acp => return None,
    };
    // another program that only speaks the same protocol gets no key
    let program = Path::new(&spec.program).file_stem()?.to_str()?;
    (program == account).then_some(account)
}

fn vars(account: &str) -> &'static [&'static str] {
    match account {
        "claude" => &["ANTHROPIC_API_KEY"],
        _ => &["OPENAI_API_KEY", "CODEX_API_KEY"],
    }
}

fn from_environment(account: &'static str) -> Option<Key> {
    vars(account).iter().find_map(|var| {
        let value = std::env::var(var).ok().filter(|v| !v.trim().is_empty())?;
        Some(Key {
            account,
            var,
            value,
            left: 0.0,
        })
    })
}

fn no_key(account: &str) -> String {
    format!(
        "{} is not set where Ringo was started, and {account} is to bill a key: set it, or /billing {account} plan",
        vars(account)[0]
    )
}

/// A file that is missing or cannot be read bills nothing.
fn load(root: &Path) -> Store {
    std::fs::read(root.join(FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Changes one account under a lock, starting from what is on disk: another shell may have changed it since.
fn update(root: &Path, account: &str, change: impl FnOnce(&mut Account)) -> Result<(), String> {
    let path = root.join(FILE);
    let failed = |e: std::io::Error| format!("{}: {e}", path.display());
    std::fs::create_dir_all(root).map_err(failed)?;
    let _lock = state_file::lock(&path).map_err(failed)?;
    let mut store = load(root);
    let account = store.agents.entry(account.into()).or_default();
    let day = today();
    if account.day != day {
        (account.spent, account.day) = (0.0, day);
    }
    change(account);
    let bytes = serde_json::to_vec_pretty(&store).map_err(|e| e.to_string())?;
    state_file::replace(&path, &bytes).map_err(failed)
}

fn spent_today(account: &Account) -> f64 {
    if account.day == today() { account.spent } else { 0.0 }
}

fn amount(account: &str, n: f64) -> String {
    match account {
        "claude" => format!("${n:.2}"),
        _ => format!("{n:.0} tokens"),
    }
}

/// Whether the owner chose a key for this agent.
pub fn bills_key(root: &Path, agent: Agent) -> bool {
    account_of(agent).is_some_and(|account| load(root).agents.get(account).is_some_and(|a| a.daily_limit.is_some()))
}

/// The accounts that bill a key.
pub fn with_key(root: &Path) -> Vec<&'static str> {
    let store = load(root);
    ACCOUNTS
        .into_iter()
        .filter(|a| store.agents.get(*a).is_some_and(|a| a.daily_limit.is_some()))
        .collect()
}

/// The key a turn of this agent's bills, or none when it is on the plan. An error when it may not start: the day's limit
/// is reached, or there is no key. It never goes to the plan instead, nor from the plan to a key.
pub fn for_turn(root: &Path, agent: Agent) -> Result<Option<Key>, String> {
    let Some(name) = account_of(agent) else {
        return Ok(None);
    };
    let store = load(root);
    let Some((account, limit)) = store.agents.get(name).and_then(|a| Some((a, a.daily_limit?))) else {
        return Ok(None);
    };
    let spent = spent_today(account);
    if spent >= limit {
        return Err(format!(
            "{name} has used {} of its API key today, and its limit is {}: /billing {name} plan goes back to the plan",
            amount(name, spent),
            amount(name, limit)
        ));
    }
    let key = from_environment(name).ok_or_else(|| no_key(name))?;
    Ok(Some(Key {
        left: limit - spent,
        ..key
    }))
}

/// Whether the key of an agent that bills one is there; None for an agent on its plan.
pub fn signed_in(root: &Path, agent: Agent) -> Option<Result<(), String>> {
    let account = account_of(agent).filter(|_| bills_key(root, agent))?;
    Some(from_environment(account).map(drop).ok_or_else(|| no_key(account)))
}

/// Adds what a turn cost to its account's day.
pub fn add_spent(root: &Path, account: &str, amount: f64) -> Result<(), String> {
    if !amount.is_finite() || amount <= 0.0 {
        return Ok(());
    }
    update(root, account, |a| a.spent += amount)
}

fn show(root: &Path) -> String {
    let store = load(root);
    let mut lines = vec!["What each agent bills. The plan is the default, and only you can change it.".to_string()];
    for name in ACCOUNTS {
        let account = store.agents.get(name).cloned().unwrap_or_default();
        lines.push(match account.daily_limit {
            None => format!("  {name}: your plan"),
            Some(limit) => format!(
                "  {name}: an API key, {} of {} used today",
                amount(name, spent_today(&account)),
                amount(name, limit)
            ),
        });
    }
    lines.push("  every other agent: its own login (a key was not tried with them)".into());
    lines.push("  /billing claude api DOLLARS · /billing codex api TOKENS · /billing AGENT plan".into());
    lines.join("\n")
}

/// `/billing` and `ringo billing`.
pub fn handle(root: &Path, words: &[String]) -> Result<String, String> {
    const USAGE: &str = "/billing · /billing claude api DOLLARS · /billing codex api TOKENS · /billing AGENT plan";
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let [name, rest @ ..] = words.as_slice() else {
        return Ok(show(root));
    };
    let Some(name) = ACCOUNTS.into_iter().find(|a| a == name) else {
        return Err(format!(
            "{name} keeps its own login: a key was only tried with claude and codex"
        ));
    };
    match rest {
        ["plan"] => {
            update(root, name, |a| a.daily_limit = None)?;
            Ok(format!("{name} is on your plan"))
        }
        ["api"] => Err(format!(
            "say the most for one day too: /billing {name} api {}",
            if name == "claude" { "DOLLARS" } else { "TOKENS" }
        )),
        ["api", limit, yes @ ..] if matches!(yes, [] | ["yes"]) => {
            let limit = match name {
                "claude" => limit.trim_start_matches('$').parse().ok(),
                _ => limit.replace(['_', ','], "").parse::<u64>().ok().map(|n| n as f64),
            }
            .filter(|n| n.is_finite() && *n >= 0.01)
            .ok_or("the limit is a number above zero: dollars for claude, whole tokens for codex")?;
            if from_environment(name).is_none() {
                return Err(format!(
                    "{} is not set where Ringo was started. Set it there and start Ringo again; Ringo keeps no key itself",
                    vars(name)[0]
                ));
            }
            if yes.is_empty() {
                return Ok(format!(
                    "Each {name} turn then costs money, billed to the key in {}. No turn starts after {} in a day, but one \
                     that has started goes on: a long one can go past it.{} Reviews and checks stay on the plan.\nTo turn it \
                     on: /billing {name} api {} yes",
                    vars(name)[0],
                    amount(name, limit),
                    match name {
                        "claude" => " The cost is Claude Code's own estimate.",
                        _ => " Codex does not say what a turn costs, so the limit is in tokens, cached ones included.",
                    },
                    rest[1]
                ));
            }
            update(root, name, |a| a.daily_limit = Some(limit))?;
            Ok(format!(
                "{name} bills your API key, up to {} a day",
                amount(name, limit)
            ))
        }
        _ => Err(USAGE.into()),
    }
}

/// Whether a message holds what looks like a model provider's key.
pub fn typed_key(text: &str) -> bool {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .any(|word| {
            let known = ["sk-ant-", "sk-proj-", "sk-svcacct-", "AIzaSy", "xai-"];
            let old = |w: &str| {
                w.strip_prefix("sk-")
                    .is_some_and(|k| k.len() >= 40 && k.bytes().all(|b| b.is_ascii_alphanumeric()))
            };
            word.len() >= 30 && (known.iter().any(|k| word.starts_with(k)) || old(word))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn say(root: &Path, line: &str) -> Result<String, String> {
        handle(root, &line.split_whitespace().map(str::to_string).collect::<Vec<_>>())
    }

    #[test]
    fn a_key_is_billed_only_after_a_yes_and_up_to_the_days_limit() {
        let root = std::env::temp_dir().join(format!("ringo-billing-{}", crate::task::request_id()));
        let claude = Agent::from_name("claude").unwrap();
        assert!(for_turn(&root, claude).unwrap().is_none());
        assert!(say(&root, "agy api 5").is_err() && say(&root, "claude api").is_err());
        for bad in ["0", "-1", "nan", "inf", "5x"] {
            assert!(say(&root, &format!("claude api {bad} yes")).is_err(), "{bad}");
        }
        assert!(!bills_key(&root, claude) && !root.join(FILE).exists());

        // chosen, by a shell that had the key
        update(&root, "claude", |a| a.daily_limit = Some(5.0)).unwrap();
        assert!(bills_key(&root, claude) && !bills_key(&root, Agent::from_name("codex").unwrap()));
        assert!(!bills_key(&root, Agent::from_name("agy").unwrap()));
        add_spent(&root, "claude", 4.0).unwrap();
        add_spent(&root, "claude", 1.5).unwrap();
        assert!(for_turn(&root, claude).err().unwrap().contains("$5.50"));
        // neither a new limit nor a detour to the plan forgets what the day has cost
        say(&root, "claude plan").unwrap();
        assert!(for_turn(&root, claude).unwrap().is_none());
        update(&root, "claude", |a| a.daily_limit = Some(5.0)).unwrap();
        assert!(for_turn(&root, claude).is_err());
        // and the next day starts at nothing
        let text = std::fs::read_to_string(root.join(FILE)).unwrap();
        std::fs::write(root.join(FILE), text.replace(&today(), "2020-01-01")).unwrap();
        assert!(say(&root, "").unwrap().contains("$0.00 of $5.00"));

        // a file nobody can read bills nothing
        std::fs::write(root.join(FILE), "{").unwrap();
        assert!(for_turn(&root, claude).unwrap().is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_key_in_a_message_is_told_from_ordinary_words() {
        assert!(typed_key(&format!("use sk-ant-{} please", "a1".repeat(20))));
        assert!(!typed_key(
            "why does sk-learn-pipeline-with-a-very-long-name-fail in ci"
        ));
        assert!(!typed_key("the prefix sk-ant- is Anthropic's"));
    }
}
