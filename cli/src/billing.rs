//! Which agents bill an API key in place of the owner's plan. None, until the owner says so for one of them; a plan that is
//! used up never leads here. Ringo keeps the choice, a daily limit and what was spent, and never the key: it is read from
//! the environment Ringo was started in, for one launch at a time.

use crate::registry::{Adapter, Agent};
use crate::schedules::{SystemTz, WallTz, now_unix};
use crate::state_file;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

const FILE: &str = "billing.json";
/// The agents a key was tried with.
const ACCOUNTS: [&str; 2] = ["claude", "codex"];
pub const NOT_SENT: &str = "not sent: that looks like an API key, and an agent would keep it in its conversation. /billing \
                            takes a key from the environment Ringo is started in";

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
    /// The turns started that day whose cost is not recorded: those running, and those that ended without saying it.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    open: BTreeSet<String>,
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

/// Only a file that is not there bills nothing: one that cannot be read may hold a yes.
fn load(root: &Path) -> Result<Store, String> {
    let path = root.join(FILE);
    let read = match std::fs::read(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Store::default()),
        read => read.map_err(|e| e.to_string()),
    };
    read.and_then(|bytes| serde_json::from_slice(&bytes).map_err(|e| e.to_string()))
        .map_err(|e| {
            format!(
                "{} cannot be read, so Ringo does not know what claude and codex are to bill ({e}). Fix it, or remove \
                 it to put both on the plan",
                path.display()
            )
        })
}

/// Changes one account under a lock, starting from what is on disk: another shell may have changed it since.
fn update(root: &Path, account: &str, change: impl FnOnce(&mut Account)) -> Result<(), String> {
    let path = root.join(FILE);
    let failed = |e: std::io::Error| format!("{}: {e}", path.display());
    std::fs::create_dir_all(root).map_err(failed)?;
    let _lock = state_file::lock(&path).map_err(failed)?;
    let mut store = load(root)?;
    let account = store.agents.entry(account.into()).or_default();
    let day = today();
    // only forward: a clock set back, or a shell in another time zone, does not start the day again
    if account.day < day {
        (account.spent, account.day) = (0.0, day);
        account.open.clear();
    }
    change(account);
    let bytes = serde_json::to_vec_pretty(&store).map_err(|e| e.to_string())?;
    state_file::replace(&path, &bytes).map_err(failed)
}

/// What the file holds of today: nothing of a day gone by.
fn of_today(account: &Account) -> (f64, usize) {
    if account.day >= today() {
        (account.spent, account.open.len())
    } else {
        (0.0, 0)
    }
}

fn amount(account: &str, n: f64) -> String {
    match account {
        "claude" => format!("${n:.2}"),
        _ => format!("{n:.0} tokens"),
    }
}

/// Whether the owner chose a key for this agent, or may have: with a file that cannot be read Ringo does not pick it.
pub fn bills_key(root: &Path, agent: Agent) -> bool {
    account_of(agent).is_some_and(|account| {
        load(root).map_or(true, |store| {
            store.agents.get(account).is_some_and(|a| a.daily_limit.is_some())
        })
    })
}

/// The accounts that bill a key.
pub fn with_key(root: &Path) -> Result<Vec<&'static str>, String> {
    let store = load(root)?;
    Ok(ACCOUNTS
        .into_iter()
        .filter(|a| store.agents.get(*a).is_some_and(|a| a.daily_limit.is_some()))
        .collect())
}

/// The key a turn of this agent's bills, or none when it is on the plan. An error when it may not start: the day's limit
/// is reached, there is no key, or the choice cannot be read. It never goes to the plan instead, nor from the plan to a
/// key.
pub fn for_turn(root: &Path, agent: Agent) -> Result<Option<Key>, String> {
    let Some(name) = account_of(agent) else {
        return Ok(None);
    };
    let store = load(root)?;
    let Some((account, limit)) = store.agents.get(name).and_then(|a| Some((a, a.daily_limit?))) else {
        return Ok(None);
    };
    let spent = of_today(account).0;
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
    let account = account_of(agent)?;
    match load(root) {
        Err(why) => Some(Err(why)),
        Ok(store) => store
            .agents
            .get(account)?
            .daily_limit
            .map(|_| from_environment(account).map(drop).ok_or_else(|| no_key(account))),
    }
}

/// Counts a turn that has started on a key as one whose cost is not known, until `turn_cost` takes it off: so one that is
/// stopped, or that Ringo does not live to see end, stays in sight.
pub fn turn_started(root: &Path, account: &str, turn: &str) -> Result<(), String> {
    update(root, account, |a| {
        a.open.insert(turn.into());
    })
}

/// Adds what a turn cost to its account's day.
pub fn turn_cost(root: &Path, account: &str, turn: &str, cost: f64) -> Result<(), String> {
    if !cost.is_finite() || cost < 0.0 {
        return Err(format!("{cost} is no cost"));
    }
    update(root, account, |a| {
        a.spent += cost;
        a.open.remove(turn);
    })
}

fn show(root: &Path) -> Result<String, String> {
    let store = load(root)?;
    let mut lines = vec!["What each agent bills. The plan is the default, and only you can change it.".to_string()];
    for name in ACCOUNTS {
        let account = store.agents.get(name).cloned().unwrap_or_default();
        lines.push(match account.daily_limit {
            None => format!("  {name}: your plan"),
            Some(limit) => {
                let (spent, open) = of_today(&account);
                let unknown = match open {
                    0 => String::new(),
                    n => format!(
                        "; {n} turn{} whose cost is not known, any still running included",
                        if n == 1 { "" } else { "s" }
                    ),
                };
                format!(
                    "  {name}: an API key, {} of {} used today{unknown}",
                    amount(name, spent),
                    amount(name, limit)
                )
            }
        });
    }
    lines.push("  every other agent: its own login (a key was not tried with them)".into());
    lines.push("  /billing claude api DOLLARS · /billing codex api TOKENS · /billing AGENT plan".into());
    Ok(lines.join("\n"))
}

/// `/billing` and `ringo billing`.
pub fn handle(root: &Path, words: &[String]) -> Result<String, String> {
    const USAGE: &str = "/billing · /billing claude api DOLLARS · /billing codex api TOKENS · /billing AGENT plan";
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let [name, rest @ ..] = words.as_slice() else {
        return show(root);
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
                     that has started goes on: a long one can go past it. Several turns at once each start with all that \
                     is left, so together they can pass it.{} Agents you make from {name} with /agent add bill the key too, \
                     and the choice holds in every shell and project. Reviews and checks with their usual backends stay on \
                     the plan.\nTo turn it on: /billing {name} api {} yes",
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
        turn_cost(&root, "claude", "1", 4.0).unwrap();
        turn_cost(&root, "claude", "2", 1.5).unwrap();
        assert!(for_turn(&root, claude).err().unwrap().contains("$5.50"));
        // neither a new limit nor a detour to the plan forgets what the day has cost
        say(&root, "claude plan").unwrap();
        assert!(for_turn(&root, claude).unwrap().is_none());
        update(&root, "claude", |a| a.daily_limit = Some(5.0)).unwrap();
        assert!(for_turn(&root, claude).is_err());
        // and the next day starts at nothing
        let dated = |day: &str| {
            let mut store = load(&root).unwrap();
            store.agents.get_mut("claude").unwrap().day = day.into();
            std::fs::write(root.join(FILE), serde_json::to_vec(&store).unwrap()).unwrap();
        };
        dated("2020-01-01");
        assert!(say(&root, "").unwrap().contains("$0.00 of $5.00"));
        std::fs::remove_dir_all(root).unwrap();
    }

    fn billed(name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("ringo-billing-{name}-{}", crate::task::request_id()));
        update(&root, "claude", |a| a.daily_limit = Some(5.0)).unwrap();
        root
    }

    #[test]
    fn a_day_ahead_of_the_clock_is_not_started_again() {
        let root = billed("ahead");
        update(&root, "claude", |a| (a.spent, a.day) = (6.0, "9999-01-01".into())).unwrap();
        assert!(say(&root, "").unwrap().contains("$6.00 of $5.00"));
        turn_cost(&root, "claude", "1", 1.0).unwrap();
        assert!(say(&root, "").unwrap().contains("$7.00 of $5.00"));
        assert!(
            for_turn(&root, Agent::from_name("claude").unwrap())
                .err()
                .unwrap()
                .contains("$7.00")
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_turn_is_told_of_as_of_unknown_cost_until_its_cost_is_recorded() {
        let root = billed("open");
        turn_started(&root, "claude", "a").unwrap();
        turn_started(&root, "claude", "b").unwrap();
        assert!(say(&root, "").unwrap().contains("2 turns whose cost is not known"));
        turn_cost(&root, "claude", "a", 0.5).unwrap();
        let said = say(&root, "").unwrap();
        assert!(
            said.contains("$0.50 of $5.00") && said.contains("1 turn whose"),
            "{said}"
        );
        turn_cost(&root, "claude", "b", 0.0).unwrap();
        assert!(!say(&root, "").unwrap().contains("not known"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_file_that_cannot_be_read_stops_billed_agents_instead_of_putting_them_on_the_plan() {
        let root = billed("damaged");
        std::fs::write(root.join(FILE), "{").unwrap();
        let claude = Agent::from_name("claude").unwrap();
        assert!(bills_key(&root, claude) && !bills_key(&root, Agent::from_name("agy").unwrap()));
        for why in [
            for_turn(&root, claude).err().unwrap(),
            signed_in(&root, claude).unwrap().unwrap_err(),
            with_key(&root).unwrap_err(),
            say(&root, "").unwrap_err(),
            say(&root, "claude plan").unwrap_err(),
            turn_cost(&root, "claude", "1", 1.0).unwrap_err(),
        ] {
            assert!(why.contains("cannot be read"), "{why}");
        }
        assert_eq!(std::fs::read(root.join(FILE)).unwrap(), b"{");
        // a folder in its place cannot be read either, and only a missing file is the plan
        std::fs::remove_file(root.join(FILE)).unwrap();
        assert!(for_turn(&root, claude).unwrap().is_none());
        std::fs::create_dir(root.join(FILE)).unwrap();
        assert!(for_turn(&root, claude).is_err() && bills_key(&root, claude));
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
