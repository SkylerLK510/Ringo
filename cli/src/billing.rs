//! Which agents bill an API key in place of the owner's plan. None, until the owner says so for one of them; a plan that is
//! used up never leads here. Ringo keeps the choice, a daily limit and what was spent, and never the key: it is read from
//! the environment Ringo was started in, or from the password manager that holds it, for one launch at a time. Claude Code
//! can also be signed in to the Claude Console, whose API credits its turns then bill: that is a key too, one that Claude
//! Code keeps itself.

use crate::registry::{Adapter, Agent};
use crate::schedules::{SystemTz, WallTz, now_unix};
use crate::secrets::{self, SecretRef, SecretValue};
use crate::state_file;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

const FILE: &str = "billing.json";
/// The agents a key was tried with.
const ACCOUNTS: [&str; 2] = ["claude", "codex"];
pub const NOT_SENT: &str = "not sent: that looks like an API key, and an agent would keep it in its conversation. /billing \
                            takes a key from the environment Ringo is started in, or from a password manager";
/// What `from` holds for Claude Code's own Console login. Anything else there is a reference to a password manager.
const LOGIN: &str = "login";
/// How long the owner has to unlock the password manager. The shell waits for it.
const UNLOCK: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
struct Account {
    /// The most for one day, in dollars (Claude) or tokens (Codex). With none, the agent is on its plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    daily_limit: Option<f64>,
    /// Where the key is, when it is not in the environment: `login`, or a reference such as `op://vault/item/field`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    from: Option<String>,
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

/// Where the key of a billed agent is.
#[derive(Clone, Debug, PartialEq)]
enum Source {
    Environment,
    /// Claude Code is signed in to the Claude Console.
    Login,
    Ref(SecretRef),
}

impl Source {
    /// Fails on what this Ringo does not know: another one may have written it.
    fn of(account: &str, kept: Option<&str>) -> Result<Source, String> {
        match kept {
            None => Ok(Source::Environment),
            Some(LOGIN) if account == ACCOUNTS[0] => Ok(Source::Login),
            Some(LOGIN) => Err(format!(
                "only claude can bill its own Console login: name the key of {account} by a variable or a reference"
            )),
            // never said again: it may be the key itself
            Some(other) => secrets::parse_ref(other).unwrap_or_else(|| {
                Err("after `from` goes `login` for a Claude Console login, or where a password manager holds the key: \
                     op://VAULT/ITEM/FIELD or keychain:SERVICE/ACCOUNT. Ringo does not take the key itself"
                    .into())
            }).map(Source::Ref),
        }
    }

    fn kept(&self) -> Option<String> {
        match self {
            Source::Environment => None,
            Source::Login => Some(LOGIN.into()),
            Source::Ref(reference) => Some(reference.display_ref()),
        }
    }

    fn said(&self, account: &str) -> String {
        match self {
            Source::Environment => format!("the key in {}", vars(account)[0]),
            Source::Login => "Claude Code's Console login".into(),
            Source::Ref(reference) => format!("the key at {}", reference.display_ref()),
        }
    }
}

/// A key for one launch, and where it came from.
pub struct Key {
    /// Whose account it bills: `claude` or `codex`.
    pub account: &'static str,
    /// None for a Console login, which Claude Code reads itself.
    value: Option<SecretValue>,
    /// What is left of the day's limit.
    pub left: f64,
}

impl Key {
    /// Gives it to Claude Code, which takes a key from its environment. Claude Code then keeps it, and whatever else looks
    /// like a key, from the commands and MCP servers it starts.
    pub fn give(&self, cmd: &mut Command) {
        if let Some(value) = &self.value {
            cmd.env(vars(self.account)[0], value.as_str());
        }
        cmd.env("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB", "1");
    }

    /// What Claude Code names as the source of its key when it bills this one. With any other name the turn bills something
    /// the owner did not choose.
    pub fn claude_source(&self) -> &'static str {
        match self.value {
            Some(_) => "ANTHROPIC_API_KEY",
            None => CONSOLE,
        }
    }

    /// The request that signs a Codex app server in with it. Codex ignores a key in its environment, and would write this one
    /// to its login file without `cli_auth_credentials_store="ephemeral"`.
    pub fn codex_login(&self) -> String {
        let key = self.value.as_ref().map_or("", SecretValue::as_str);
        serde_json::json!({"id": crate::parse::CODEX_LOGIN_ID, "method": "account/login/start",
                           "params": {"type": "apiKey", "apiKey": key}})
        .to_string()
    }
}

/// How Claude Code names the key of a Console login, in `claude auth status` and at the start of a turn (2.1.357).
const CONSOLE: &str = "/login managed key";

/// Whether what `claude auth status` says is a Console login, whose turns bill API credits.
pub fn is_console_login(status: &serde_json::Value) -> bool {
    status["loggedIn"] == true && status["authMethod"] == "api_key" && status["apiKeySource"] == CONSOLE
}

/// Reads a key from the password manager that holds it.
fn look_up(reference: &SecretRef) -> Result<SecretValue, String> {
    let value = secrets::resolve_ref(reference, &AtomicBool::new(false), UNLOCK)?;
    // one line of printable ASCII, as every provider's key is: another entry of the owner's is not sent to a provider
    if !value.as_bytes().iter().all(u8::is_ascii_graphic) {
        return Err("what is kept there is not an API key".into());
    }
    Ok(value)
}

fn today() -> String {
    let now = SystemTz.local_at(now_unix());
    format!("{:04}-{:02}-{:02}", now.year, now.month, now.day)
}

/// The account an agent's turns would bill: its own, or that of the agent a specialist is made from.
fn account_of(agent: Agent) -> Option<&'static str> {
    let spec = agent.spec();
    if spec.account.is_some() {
        return None; // an account of its own is signed in to, and a key chosen for the other one never goes there
    }
    let account = match spec.adapter {
        Adapter::Claude => ACCOUNTS[0],
        Adapter::Codex => ACCOUNTS[1],
        Adapter::Agy | Adapter::Local | Adapter::Plain | Adapter::Acp | Adapter::Grok => return None,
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

fn from_environment(account: &str) -> Option<SecretValue> {
    let mut held = vars(account).iter().filter_map(|var| std::env::var(var).ok());
    held.find_map(|value| SecretValue::new(&value).ok().filter(|_| !value.trim().is_empty()))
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
    let value = match Source::of(name, account.from.as_deref())? {
        Source::Environment => Some(from_environment(name).ok_or_else(|| no_key(name))?),
        Source::Login => None,
        Source::Ref(reference) => Some(look_up(&reference).map_err(|why| {
            format!(
                "{name} is to bill the key at {}, and Ringo did not get it: {why}. /billing {name} plan goes back to the plan",
                reference.display_ref()
            )
        })?),
    };
    Ok(Some(Key {
        account: name,
        value,
        left: limit - spent,
    }))
}

/// How an agent that bills a key is signed in.
#[derive(Clone, Debug, PartialEq)]
pub enum SignedIn {
    /// With a key that Ringo gives it. One in a password manager is not read for this: that could ask the owner to unlock.
    Key(String),
    /// With a Console login, which is Claude Code's to confirm (`is_console_login`).
    Login,
}

/// How an agent that bills a key is signed in; None for an agent on its plan.
pub fn signed_in(root: &Path, agent: Agent) -> Option<Result<SignedIn, String>> {
    let account = account_of(agent)?;
    let store = match load(root) {
        Err(why) => return Some(Err(why)),
        Ok(store) => store,
    };
    let kept = store.agents.get(account).filter(|a| a.daily_limit.is_some())?;
    Some(
        Source::of(account, kept.from.as_deref()).and_then(|source| match source {
            Source::Environment if from_environment(account).is_none() => Err(no_key(account)),
            Source::Environment => Ok(SignedIn::Key("your API key".into())),
            Source::Login => Ok(SignedIn::Login),
            Source::Ref(reference) => Ok(SignedIn::Key(format!("your API key at {}", reference.display_ref()))),
        }),
    )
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
    add_cost(root, account, turn, cost, true)
}

/// Adds what is known of a turn's cost. One with a call that did not say its own stays in sight as unknown.
pub fn add_cost(root: &Path, account: &str, turn: &str, cost: f64, whole: bool) -> Result<(), String> {
    if !cost.is_finite() || cost < 0.0 {
        return Err(format!("{cost} is no cost"));
    }
    update(root, account, |a| {
        a.spent += cost;
        if whole {
            a.open.remove(turn);
        }
    })
}

/// What a review runs on: the backend that was asked for, or the same one billed to the key that the owner chose.
pub struct Review {
    pub backend: String,
    pub key: Option<Key>,
}

/// The backend a review of the shell's is to run on. `claude` and `codex-chatgpt` follow `/billing`; any other is the
/// owner's own, and stays as it is. An error where the turn of that agent would be one: a review does not go to the plan
/// instead.
pub fn for_review(root: &Path, backend: &str) -> Result<Review, String> {
    let (preset, options) = backend
        .find('@')
        .map_or((backend, ""), |at| (&backend[..at], &backend[at..]));
    let of = match preset {
        "claude" | "claude-api" => ("claude", "claude-api"),
        "codex-chatgpt" | "codex-api" => ("codex", "codex-api"),
        _ => ("", backend),
    };
    let key = match Agent::from_name(of.0) {
        Some(agent) => for_turn(root, agent)?,
        None => None,
    };
    if key.is_none() {
        on_the_plan(backend)?;
    }
    if key.as_ref().is_some_and(|k| k.value.is_none()) {
        return Err(
            "claude bills its Console login, and a review cannot tell that login from the plan's: give it a key instead \
             (/billing claude api DOLLARS), or choose another reviewer with /backend"
                .into(),
        );
    }
    Ok(Review {
        backend: match key {
            Some(_) => format!("{}{options}", of.1),
            None => backend.into(),
        },
        key,
    })
}

/// Whether a pipeline that has no key may start on this backend: a preset that bills one was not chosen here, and `claude`
/// would bill API credits when Claude Code is signed in to the Console, which it does not say before it has run.
pub fn on_the_plan(backend: &str) -> Result<(), String> {
    let preset = backend.split('@').next().unwrap_or(backend);
    match preset {
        "claude-api" | "codex-api" => {
            let account = preset.trim_end_matches("-api");
            Err(format!(
                "{preset} bills an API key, and here only a review does, once you chose that: /billing {account} api LIMIT. \
                 For the plan: /backend {}",
                if account == "claude" { "claude" } else { "codex-chatgpt" }
            ))
        }
        // the program that the preset runs, whatever this shell's own claude is
        "claude" if crate::installed(Path::new("claude")) => match crate::claude_status(Path::new("claude")) {
            Ok(status) if is_console_login(&status) => Err(
                "Claude Code is signed in to the Claude Console, so this would bill API credits: `claude auth login` goes \
                 back to the plan's login, or choose another reviewer with /backend"
                    .into(),
            ),
            Ok(_) => Ok(()),
            Err(why) => Err(format!(
                "Ringo could not see whether claude would use your plan or bill API credits: {why}"
            )),
        },
        _ => Ok(()),
    }
}

impl Key {
    /// Gives it to `ringo review` or `ringo check`, which hands it on to the one backend that bills it.
    pub fn give_review(&self) -> Option<(&'static str, &str)> {
        let var = match self.account {
            "claude" => "ANTHROPIC_API_KEY",
            _ => "CODEX_API_KEY",
        };
        Some((var, self.value.as_ref()?.as_str()))
    }

    /// What a finished check says its review cost, in this account's unit, and whether that is all of it.
    pub fn check_cost(&self, receipt: &serde_json::Value) -> Option<(f64, bool)> {
        let cost = &receipt["cost"];
        if cost.is_null() && receipt["verdict"] == "blocked" {
            return Some((0.0, true)); // it stopped before the review
        }
        let none = |count: &str| cost[count].as_u64() == Some(0);
        // null when the review left no record: then it may have made a call
        if cost["model_calls"].as_u64()? == 0 {
            return Some((0.0, true));
        }
        match self.account {
            "claude" => Some((cost["cost_usd"].as_f64()?, none("unpriced_calls"))),
            _ => {
                let tokens = &cost["tokens"];
                let kinds = ["input", "cache_write", "cache_read", "output"].map(|k| tokens[k].as_f64());
                let known: f64 = kinds.iter().flatten().sum();
                let whole = none("untokened_calls") && kinds.iter().all(Option::is_some);
                (known > 0.0).then_some((known, whole))
            }
        }
    }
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
                // one that Ringo does not know is told of when a turn is to start, and not said here
                let source = Source::of(name, account.from.as_deref());
                let source = source.map_or("an API key from a place Ringo does not know".into(), |s| s.said(name));
                format!(
                    "  {name}: {source}, {} of {} used today{unknown}",
                    amount(name, spent),
                    amount(name, limit)
                )
            }
        });
    }
    lines.push("  every other agent: its own login (a key was not tried with them)".into());
    lines.push("  /billing claude api DOLLARS · /billing codex api TOKENS · /billing AGENT plan".into());
    lines.push("  the key of a password manager: /billing AGENT api LIMIT from op://VAULT/ITEM/FIELD".into());
    Ok(lines.join("\n"))
}

/// `/billing` and `ringo billing`. `claude` is the program that says how it is signed in.
pub fn handle(root: &Path, claude: &Path, words: &[String]) -> Result<String, String> {
    const USAGE: &str = "/billing · /billing claude api DOLLARS · /billing codex api TOKENS · /billing AGENT api LIMIT from \
                         op://VAULT/ITEM/FIELD · /billing claude api DOLLARS from login · /billing AGENT plan";
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let [name, rest @ ..] = words.as_slice() else {
        return show(root);
    };
    let Some(name) = ACCOUNTS.into_iter().find(|a| a == name) else {
        return Err(format!(
            "{} keeps its own login: a key was only tried with claude and codex",
            crate::parse::short(name, 40)
        ));
    };
    let (limit, from, yes) = match rest {
        ["plan"] => {
            update(root, name, |a| (a.daily_limit, a.from) = (None, None))?;
            return Ok(format!("{name} is on your plan"));
        }
        ["api"] => {
            return Err(format!(
                "say the most for one day too: /billing {name} api {}",
                if name == "claude" { "DOLLARS" } else { "TOKENS" }
            ));
        }
        ["api", limit] => (limit, None, false),
        ["api", limit, "yes"] => (limit, None, true),
        ["api", limit, "from", from] => (limit, Some(*from), false),
        ["api", limit, "from", from, "yes"] => (limit, Some(*from), true),
        _ => return Err(USAGE.into()),
    };
    let max = match name {
        "claude" => limit.trim_start_matches('$').parse().ok(),
        _ => limit.replace(['_', ','], "").parse::<u64>().ok().map(|n| n as f64),
    }
    .filter(|n| n.is_finite() && *n >= 0.01)
    .ok_or("the limit is a number above zero: dollars for claude, whole tokens for codex")?;
    let source = Source::of(name, from)?;
    match &source {
        Source::Environment if from_environment(name).is_none() => {
            let login = match name {
                "claude" => {
                    " To bill a Claude Console login that Claude Code has: /billing claude api DOLLARS from login."
                }
                _ => "",
            };
            return Err(format!(
                "{} is not set where Ringo was started. Set it there and start Ringo again, or say where a password manager \
                 holds it: /billing {name} api LIMIT from op://VAULT/ITEM/FIELD, or keychain:SERVICE/ACCOUNT.{login} Ringo \
                 keeps no key itself",
                vars(name)[0]
            ));
        }
        Source::Environment => {}
        Source::Login => {
            match crate::claude_status(claude) {
                Ok(status) if is_console_login(&status) => {}
                Ok(_) => {
                    return Err("Claude Code is not signed in to the Claude Console: `claude auth login --console` does that, in \
                            place of the plan's login"
                    .into());
                }
                Err(why) => return Err(format!("Ringo could not see how Claude Code is signed in: {why}")),
            }
        }
        Source::Ref(reference) => {
            look_up(reference).map_err(|why| format!("nothing changed: {}: {why}", reference.display_ref()))?;
        }
    }
    let billed = source.said(name);
    if !yes {
        let again = match source.kept() {
            None => String::new(),
            Some(from) if from.contains(char::is_whitespace) => format!(" from \"{from}\""),
            Some(from) => format!(" from {from}"),
        };
        let waits = match source {
            Source::Ref(_) => format!(
                " Each turn reads the key again, and the shell waits up to {} s for you to unlock it.",
                UNLOCK.as_secs()
            ),
            _ => String::new(),
        };
        return Ok(format!(
            "Each {name} turn then costs money, billed to {billed}. No turn starts after {} in a day, but one \
             that has started goes on: a long one can go past it. Several turns at once each start with all that \
             is left, so together they can pass it.{}{waits} Agents you make from {name} with /agent add bill the key too, \
             and the choice holds in every shell and project. {} /ask, /design, /research and /work stay on the plan, as \
             does a review or check you start outside the shell.\nTo turn it on: /billing {name} api {limit}{again} yes",
            amount(name, max),
            match name {
                "claude" => " The cost is Claude Code's own estimate.",
                _ => " Codex does not say what a turn costs, so the limit is in tokens, cached ones included.",
            },
            match source {
                Source::Login =>
                    "A review by claude does not start, as it cannot tell this login from the plan's.".into(),
                _ => format!("The shell's reviews and checks by {name} bill it as well."),
            },
        ));
    }
    update(root, name, |a| (a.daily_limit, a.from) = (Some(max), source.kept()))?;
    Ok(format!("{name} bills {billed}, up to {} a day", amount(name, max)))
}

/// Structured status of one billable account (`claude` or `codex`) for GUI/JSON consumers.
/// Never contains raw API keys or secret values.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct BillingAccountStatus {
    pub account: String,
    /// `"plan"` (default) or `"api"` (explicitly opted in).
    pub mode: String,
    /// `"usd"` for Claude, `"tokens"` for Codex.
    pub unit: String,
    /// Safe description of where the key comes from when on API billing (never the key itself).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_label: Option<String>,
    /// Primary environment variable checked for this account.
    pub env_var: String,
    /// Whether an API key environment variable is currently set in this process.
    pub env_var_present: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_limit: Option<f64>,
    pub spent_today: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_today: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utilization_pct: Option<f64>,
    pub open_unknown_turns: usize,
    pub day: String,
    pub limit_reached: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Complete billing state snapshot for GUI and `--json` inspection.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct BillingSnapshot {
    pub day: String,
    pub accounts: Vec<BillingAccountStatus>,
    pub any_api_active: bool,
}

/// Returns a structured snapshot of current billing configuration and today's API spend.
pub fn snapshot(root: &Path) -> Result<BillingSnapshot, String> {
    let store = load(root)?;
    let day = today();
    let mut accounts = Vec::with_capacity(ACCOUNTS.len());
    let mut any_api_active = false;
    for name in ACCOUNTS {
        let entry = store.agents.get(name).cloned().unwrap_or_default();
        let env_var = vars(name)[0].to_string();
        let env_var_present = from_environment(name).is_some();
        let unit = if name == "claude" { "usd" } else { "tokens" }.to_string();
        match entry.daily_limit {
            None => {
                accounts.push(BillingAccountStatus {
                    account: name.to_string(),
                    mode: "plan".to_string(),
                    unit,
                    source_label: None,
                    env_var,
                    env_var_present,
                    daily_limit: None,
                    spent_today: 0.0,
                    remaining_today: None,
                    utilization_pct: None,
                    open_unknown_turns: 0,
                    day: day.clone(),
                    limit_reached: false,
                    error: None,
                });
            }
            Some(limit) => {
                any_api_active = true;
                let (spent, open) = of_today(&entry);
                let remaining = (limit - spent).max(0.0);
                let utilization_pct = if limit > 0.0 {
                    Some(((spent / limit) * 1000.0).round() / 10.0)
                } else {
                    None
                };
                let (source_label, error) = match Source::of(name, entry.from.as_deref()) {
                    Ok(Source::Environment) => (
                        Some(format!("env:{}", vars(name)[0])),
                        if env_var_present { None } else { Some(no_key(name)) },
                    ),
                    Ok(Source::Login) => (Some("login".to_string()), None),
                    Ok(Source::Ref(r)) => (Some(r.display_ref()), None),
                    Err(why) => (Some("unknown".to_string()), Some(why)),
                };
                accounts.push(BillingAccountStatus {
                    account: name.to_string(),
                    mode: "api".to_string(),
                    unit,
                    source_label,
                    env_var,
                    env_var_present,
                    daily_limit: Some(limit),
                    spent_today: spent,
                    remaining_today: Some(remaining),
                    utilization_pct,
                    open_unknown_turns: open,
                    day: if entry.day.is_empty() {
                        day.clone()
                    } else {
                        entry.day.clone()
                    },
                    limit_reached: spent >= limit,
                    error,
                });
            }
        }
    }
    Ok(BillingSnapshot {
        day,
        accounts,
        any_api_active,
    })
}

/// Whether a message holds what looks like an API key, secret token, private key, or credential URL.
pub fn typed_key(text: &str) -> bool {
    if text.contains("-----BEGIN ") && text.contains("PRIVATE KEY-----") {
        return true;
    }
    if has_bearer_token(text) || has_credential_url(text) {
        return true;
    }
    text.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
        .map(|w| w.trim_matches('.'))
        .any(looks_like_secret_token)
}

fn looks_like_secret_token(word: &str) -> bool {
    const LONG_PREFIXES: &[(&str, usize)] = &[
        ("sk-ant-", 30),
        ("sk-proj-", 30),
        ("sk-svcacct-", 30),
        ("sk-or-v1-", 30),
        ("AIzaSy", 30),
        ("xai-", 30),
        ("ghp_", 36),
        ("gho_", 36),
        ("ghu_", 36),
        ("ghs_", 36),
        ("ghr_", 36),
        ("github_pat_", 30),
        ("sk_live_", 24),
        ("rk_live_", 24),
        ("xoxb-", 24),
        ("xoxp-", 24),
        ("xoxa-", 24),
        ("xoxr-", 24),
        ("xoxs-", 24),
        ("hf_", 30),
        ("glpat-", 24),
        ("npm_", 36),
        ("pypi-", 30),
        ("SG.", 30),
        ("gsk_", 30),
        ("pplx-", 30),
    ];
    if LONG_PREFIXES
        .iter()
        .any(|(prefix, min_len)| word.len() >= *min_len && word.starts_with(prefix))
    {
        return true;
    }
    // AWS access key IDs: AKIA / ASIA + 16 uppercase alphanumeric characters.
    if word.len() == 20
        && (word.starts_with("AKIA") || word.starts_with("ASIA"))
        && word[4..].bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return true;
    }
    // Legacy OpenAI keys: `sk-` followed by >= 40 ASCII alphanumeric characters.
    word.strip_prefix("sk-")
        .is_some_and(|k| k.len() >= 40 && k.bytes().all(|b| b.is_ascii_alphanumeric()))
}

fn has_bearer_token(text: &str) -> bool {
    let mut words = text.split_whitespace();
    while let Some(word) = words.next() {
        if word.eq_ignore_ascii_case("bearer")
            && let Some(next) = words.next()
        {
            let token = next.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | ')' | '}'));
            if token.len() >= 24
                && token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+' | b'/' | b'='))
            {
                return true;
            }
        }
    }
    false
}

fn has_credential_url(text: &str) -> bool {
    const SCHEMES: &[&str] = &[
        "postgres://",
        "postgresql://",
        "mysql://",
        "mariadb://",
        "mongodb://",
        "mongodb+srv://",
        "redis://",
        "rediss://",
        "amqp://",
        "amqps://",
    ];
    for word in text.split_whitespace() {
        // wherever in the word it begins: `DATABASE_URL=postgres://…` and `url:"postgres://…"` too
        let lower = word.to_ascii_lowercase();
        let Some(start) = SCHEMES.iter().find_map(|s| Some(lower.find(s)? + s.len())) else {
            continue;
        };
        let end = |c: char| matches!(c, '/' | '"' | '\'' | '<' | '>' | '(' | ')' | ',' | ';');
        let authority = word[start..].split(end).next().unwrap_or_default();
        if let Some((userinfo, host)) = authority.rsplit_once('@')
            && !host.is_empty()
            && let Some((_, pass)) = userinfo.split_once(':')
            && !pass.is_empty()
            && !stands_for_one(pass)
        {
            return true;
        }
    }
    false
}

/// Whether this is where a password goes, and not one: `${DB_PASS}`, `$DB_PASS`, `{password}` or `[REDACTED]`.
fn stands_for_one(password: &str) -> bool {
    let inside = |open: &str, close: char| {
        password
            .strip_prefix(open)
            .and_then(|p| p.strip_suffix(close))
            .is_some()
    };
    let variable = |name: &str| {
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    };
    inside("${", '}') || inside("{", '}') || inside("[", ']') || password.strip_prefix('$').is_some_and(variable)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn say(root: &Path, line: &str) -> Result<String, String> {
        handle(
            root,
            Path::new("/nonexistent/claude"),
            &line.split_whitespace().map(str::to_string).collect::<Vec<_>>(),
        )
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
    fn a_check_that_does_not_say_its_whole_cost_is_not_counted_as_free() {
        let key = |account| Key {
            account,
            value: None,
            left: 1.0,
        };
        let cost = |account, cost: serde_json::Value| key(account).check_cost(&serde_json::json!({ "cost": cost }));
        let tokens = serde_json::json!({"input": 5, "cache_write": 0, "cache_read": 1, "output": 2});
        for account in ACCOUNTS {
            let stopped = serde_json::json!({"verdict": "blocked", "reason": "x"});
            assert_eq!(key(account).check_cost(&stopped), Some((0.0, true)));
            // no review was started, and a review that left no record
            assert_eq!(cost(account, serde_json::json!({"model_calls": 0})), Some((0.0, true)));
            assert_eq!(
                cost(account, serde_json::json!({"model_calls": null, "cost_usd": null})),
                None
            );
            assert_eq!(cost(account, serde_json::json!({})), None);
        }
        let claude = |unpriced: serde_json::Value| {
            cost(
                "claude",
                serde_json::json!({"model_calls": 2, "cost_usd": 0.5, "unpriced_calls": unpriced}),
            )
        };
        assert_eq!(claude(0.into()), Some((0.5, true)));
        assert_eq!(
            (claude(1.into()), claude(().into())),
            (Some((0.5, false)), Some((0.5, false)))
        );
        let codex = |untokened: serde_json::Value| {
            cost(
                "codex",
                serde_json::json!({"model_calls": 2, "tokens": tokens, "untokened_calls": untokened}),
            )
        };
        assert_eq!(
            (codex(0.into()), codex(1.into())),
            (Some((8.0, true)), Some((8.0, false)))
        );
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
    fn a_choice_is_read_only_as_what_it_was_written_for() {
        let root = billed("source");
        let claude = Agent::from_name("claude").unwrap();
        let codex = Agent::from_name("codex").unwrap();
        let from = |account: &str, from: &str| {
            update(&root, account, |a| {
                (a.daily_limit, a.from) = (Some(5.0), Some(from.into()))
            })
            .unwrap();
        };
        from("claude", "login");
        let key = for_turn(&root, claude).unwrap().unwrap();
        assert_eq!((key.claude_source(), key.left), (CONSOLE, 5.0));
        let mut cmd = Command::new("x");
        key.give(&mut cmd);
        let vars: Vec<_> = cmd.get_envs().map(|(name, _)| name).collect();
        assert_eq!(vars, ["CLAUDE_CODE_SUBPROCESS_ENV_SCRUB"]);
        assert_eq!(signed_in(&root, claude), Some(Ok(SignedIn::Login)));
        // a reference is shown and not looked up
        from("claude", "op://v/i/f");
        let shown = Some(Ok(SignedIn::Key("your API key at op://v/i/f".into())));
        assert_eq!(signed_in(&root, claude), shown);
        assert!(
            say(&root, "")
                .unwrap()
                .contains("the key at op://v/i/f, $0.00 of $5.00")
        );
        // what this Ringo cannot read stops the agent, and is not said: it may be a key
        from("codex", "login");
        from("claude", "sk-typed-into-the-file");
        for agent in [claude, codex] {
            assert!(bills_key(&root, agent));
            let why = for_turn(&root, agent).err().unwrap();
            assert!(
                !why.contains("sk-typed") && signed_in(&root, agent).unwrap().is_err(),
                "{why}"
            );
        }
        assert!(!say(&root, "").unwrap().contains("sk-typed"));
        let why = say(&root, "claude api 5 from sk-typed-here yes").unwrap_err();
        assert!(!why.contains("sk-typed") && why.contains("op://"), "{why}");
        // back on the plan nothing of it is left
        say(&root, "claude plan").unwrap();
        assert!(!std::fs::read_to_string(root.join(FILE)).unwrap().contains("sk-typed"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_a_console_login_is_one_that_bills_credits() {
        let status = |method: &str, source: &str| serde_json::json!({"loggedIn": true, "authMethod": method, "apiKeySource": source});
        assert!(is_console_login(&status("api_key", CONSOLE)));
        for (method, source) in [
            ("claude.ai", ""),
            ("api_key", "ANTHROPIC_API_KEY"),
            ("api_key", "apiKeyHelper"),
        ] {
            assert!(!is_console_login(&status(method, source)), "{method} {source}");
        }
        assert!(!is_console_login(&serde_json::Value::Null));
    }

    #[test]
    fn a_key_in_a_message_is_told_from_ordinary_words() {
        assert!(typed_key(&format!("use sk-ant-{} please", "a1".repeat(20))));
        assert!(typed_key(&format!("token ghp_{}", "a1B2".repeat(9))));
        assert!(typed_key("AKIAIOSFODNN7EXAMPLE"));
        assert!(typed_key(&format!("stripe sk_live_{}", "9z8y".repeat(6))));
        assert!(typed_key(&format!("slack xoxb-{}", "1234567890-abcdef123456")));
        assert!(typed_key(&format!("openrouter sk-or-v1-{}", "ab12".repeat(8))));
        assert!(typed_key(&format!("hf_{}", "a1b2c3".repeat(6))));
        assert!(typed_key(&format!("glpat-{}", "a1b2c3d4e5f6g7h8i9j0")));
        assert!(typed_key(&format!("npm_{}", "a1b2".repeat(9))));
        assert!(typed_key(&format!("pypi-{}", "a1b2c3".repeat(6))));
        assert!(typed_key(&format!("SG.{}.{}", "a1b2c3d4e5f6g7h8", "z9y8x7w6v5u4t3s2")));
        assert!(typed_key(&format!("gsk_{}", "a1b2c3".repeat(6))));
        assert!(typed_key(&format!("pplx-{}", "a1b2c3".repeat(6))));
        assert!(typed_key(
            "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----"
        ));
        assert!(typed_key(
            "Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.abc"
        ));
        assert!(typed_key(
            "connect to postgres://admin:s3cr3tPass@db.internal:5432/prod"
        ));
        assert!(typed_key("DATABASE_URL=postgres://admin:s3cr3tPass@db.internal/prod"));
        assert!(typed_key("export DB_URL=\"mongodb+srv://me:s3cr3tPass@db.internal\""));
        assert!(!typed_key("DATABASE_URL=postgres://localhost:5432/development"));
        assert!(!typed_key("connect to postgres://db.internal:5432/prod"));
        for written in ["${DB_PASS}", "$DB_PASS", "{password}", "[REDACTED]", "<password>"] {
            let url = format!("postgres://app:{written}@localhost:5432/app");
            assert!(!typed_key(&url), "{url}");
        }
        assert!(typed_key("postgres://app:$ecret@localhost:5432/app"));
        assert!(!typed_key("Authorization: Bearer short"));
        assert!(!typed_key("AKIA is the AWS prefix"));
        assert!(!typed_key(
            "why does sk-learn-pipeline-with-a-very-long-name-fail in ci"
        ));
        assert!(!typed_key("the prefix sk-ant- is Anthropic's"));
    }
}
