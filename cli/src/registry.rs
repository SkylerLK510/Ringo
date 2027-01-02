//! Agent registry, specifications, custom instruction file loading, and live unregister support.

use crate::error::RingoError;
use crate::{ringo_home, valid_model};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

/// How Ringo talks to an agent's program. The protocols are code; which agents use them, and how each one is
/// installed, signed in and updated, is data: agents.json in the binary, plus the owner's own entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Adapter {
    /// `codex exec --json`.
    Codex,
    /// `claude -p --output-format stream-json`.
    Claude,
    /// `agy --input-format stream-json --output-format stream-json`, the prompt on stdin.
    Agy,
    /// `ringo local-worker`: native OpenAI-compatible local model worker with Tier-0 folding.
    Local,
    /// Any other program: its own command line, the reply as plain text, write turns only.
    Plain,
    /// Agent Client Protocol: JSON-RPC over the agent's stdin and stdout. Write turns in a copy only, until a
    /// version is shown to hold a read-only mode.
    Acp,
    /// Grok Build over the same protocol (`grok agent stdio`), started so that it asks Ringo before it acts.
    Grok,
}

/// One agent Ringo can drive.
#[derive(Clone, Debug, PartialEq)]
pub struct Spec {
    pub name: String,
    pub company: String,
    pub adapter: Adapter,
    /// The program run (default: the name).
    pub program: String,
    pub install: String,
    /// Its own sign-in command, run in the owner's terminal (empty: its first interactive start signs in).
    pub login: Vec<String>,
    /// Whether it has a verified read-only mode; without one only `@name!` write turns run.
    pub read: bool,
    /// Plain adapter: the arguments after the program, `{prompt}` and `{cwd}` filled in; without `{prompt}` the
    /// prompt goes on stdin.
    pub args: Vec<String>,
    /// The npm package whose latest release the update check compares against (none: no release check).
    pub npm: Option<String>,
    /// The agent's own updater, for an install that is neither Homebrew nor npm.
    pub self_update: Option<String>,
    /// The vendor's install script for this OS: the update for any other install, run only by `/update`.
    pub installer: Option<String>,
    /// Added by the owner (kept in agents.json), not shipped with Ringo.
    pub custom: bool,
    /// What makes an agent of the owner's a specialist: a file of standing instructions that goes to its every turn
    /// (see `instructions`). A Claude or Codex agent only: Ringo has no place to give them to another.
    pub instructions: Option<String>,
    /// Claude only: outside read mode its turns load the owner's Claude Code skills, plugins and connectors, which
    /// every other turn goes without (see `launch_agent`).
    pub skills: bool,
    /// Another account of the owner's: the folder its sign-in is in, apart from the one the program uses by itself.
    /// A Claude or Codex agent only. The owner chooses it for each thread. Ringo never gives it work by itself: not
    /// when another's limit runs out, and not as a helper of another agent (see `Agent::apart_from`).
    pub account: Option<PathBuf>,
}

/// A path as its owner typed it: `~/` is their home folder.
pub fn home_path(path: &str) -> PathBuf {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default();
    path.strip_prefix("~/")
        .map_or_else(|| PathBuf::from(path), |rest| home.join(rest))
}

/// The most a specialist's instructions may hold: they are read on every call of its turns (about 100k tokens here).
pub const INSTRUCTIONS_MAX: usize = 400_000;

/// A specialist's file as it stands now: its standing instructions, and what its opening `---` block says of the
/// model it runs on and the tools it uses, as an agent file made for Claude Code has them.
#[derive(Debug, Default, PartialEq)]
pub struct OwnFile {
    pub text: Vec<u8>,
    /// `model:` (not `inherit`): the model its turns run on, unless the owner chose one with /model.
    pub model: Option<String>,
    /// `tools:` the built-in tools it is offered, and no others (a connector's tools are not Ringo's to offer): none
    /// when the line names none of those. No such line, or `default` in it: None, every tool as usual.
    pub tools: Option<Vec<String>>,
}

/// A specialist's standing instructions (`Spec::instructions`), read anew for each turn, so an edit applies at the
/// next one: the file's text without a leading `---` block (a Claude Code agent file opens with its name and
/// description there). An agent that has none: None. A file that cannot be read, holds nothing or is too large is an
/// error, never a turn without them: that turn would not be this agent's.
pub fn instructions(spec: &Spec) -> Result<Option<Vec<u8>>, String> {
    own_file(spec).map(|file| file.map(|f| f.text))
}

/// `instructions`, with what the file's opening block says of its model and tools.
pub fn own_file(spec: &Spec) -> Result<Option<OwnFile>, String> {
    let Some(path) = &spec.instructions else {
        return Ok(None);
    };
    let file = home_path(path);
    let opened = fs::File::open(&file).map_err(|e| {
        format!(
            "{}'s instructions could not be read ({}: {e})",
            spec.name,
            file.display()
        )
    })?;
    let meta = opened.metadata().map_err(|e| {
        format!(
            "{}'s instructions could not be read ({}: {e})",
            spec.name,
            file.display()
        )
    })?;
    if !meta.is_file() {
        return Err(format!(
            "{}'s instructions path is not a regular file ({})",
            spec.name,
            file.display()
        ));
    }
    const FRONTMATTER_BUDGET: usize = 64 * 1024;
    let cap = INSTRUCTIONS_MAX + FRONTMATTER_BUDGET;
    let mut bytes = Vec::new();
    opened.take((cap + 1) as u64).read_to_end(&mut bytes).map_err(|e| {
        format!(
            "{}'s instructions could not be read ({}: {e})",
            spec.name,
            file.display()
        )
    })?;
    if bytes.len() > cap {
        return Err(format!(
            "{}'s instructions are over {cap} bytes, and they are read on every call: \
                                                         keep them under {INSTRUCTIONS_MAX} ({})",
            spec.name,
            file.display()
        ));
    }
    let (mut body, mut head) = (&bytes[..], &bytes[..0]);
    if let Some(rest) = bytes.strip_prefix(b"---\n").or_else(|| bytes.strip_prefix(b"---\r\n")) {
        let mut at = 0;
        for line in rest.split_inclusive(|b| *b == b'\n') {
            if line.trim_ascii_end() == b"---" {
                (head, body) = (&rest[..at], &rest[at + line.len()..]);
                break;
            }
            at += line.len();
        }
    }
    let body = body.trim_ascii();
    match body.len() {
        0 => {
            return Err(format!(
                "{}'s instructions file has no text in it ({})",
                spec.name,
                file.display()
            ));
        }
        n if n > INSTRUCTIONS_MAX => {
            return Err(format!(
                "{}'s instructions are {n} bytes, and they are read on every call: \
                                                         keep them under {INSTRUCTIONS_MAX} ({})",
                spec.name,
                file.display()
            ));
        }
        _ => {}
    }
    // The block's `model:` and `tools:` lines, the two that change how a turn runs. A value is one line, or for the
    // tools a list: `tools: Read, Grep`, `tools: [Read, Grep]`, or `- Read` lines under it.
    let bare = |v: &str| v.trim().trim_matches(['"', '\'']).trim().to_string();
    let (mut model, mut tools, mut listing) = (None, None::<Vec<String>>, false);
    for line in String::from_utf8_lossy(head).lines() {
        if let Some(item) = line.trim_start().strip_prefix('-').filter(|_| listing) {
            tools.get_or_insert_default().push(bare(item));
        } else if let Some(value) = line.strip_prefix("model:") {
            listing = false;
            model = Some(bare(value)).filter(|m| m != "inherit" && valid_model(m));
        } else if let Some(value) = line.strip_prefix("tools:") {
            listing = value.trim().is_empty();
            tools = Some(value.trim().trim_matches(['[', ']']).split(',').map(bare).collect());
        } else if !line.trim().is_empty() {
            listing = false;
        }
    }
    // `default` is Claude Code's word for its whole set: no restriction. Otherwise the names Ringo can pass on are
    // kept, and a line that leaves none offers none: it was written to narrow, and must not widen by being unreadable.
    let tools = tools
        .filter(|all| !all.iter().any(|t| t.eq_ignore_ascii_case("default")))
        .map(|mut all| {
            all.retain(|t| {
                !t.is_empty() && !t.starts_with("mcp__") && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            });
            all
        });
    Ok(Some(OwnFile {
        text: body.to_vec(),
        model,
        tools,
    }))
}

/// A name that can be a program on PATH and go into a command line: letters, digits, `-`, `_`, `.`.
pub fn valid_name(name: &str) -> bool {
    name.len() <= 40
        && name.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

impl Spec {
    /// An agents.json entry, or why Ringo cannot run it.
    pub fn from_json(v: &serde_json::Value, custom: bool) -> Result<Spec, String> {
        let text = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
        let list = |k: &str| -> Result<Vec<String>, String> {
            let Some(items) = v.get(k) else { return Ok(Vec::new()) };
            items
                .as_array()
                .ok_or(format!("\"{k}\" must be a list of strings"))?
                .iter()
                .map(|x| {
                    x.as_str()
                        .map(str::to_string)
                        .ok_or(format!("\"{k}\" must be a list of strings"))
                })
                .collect()
        };
        let name = text("name").ok_or("an entry without a \"name\"")?;
        if !valid_name(&name) {
            return Err(format!(
                "`{name}` cannot be an agent name: use letters, digits, - _ or ."
            ));
        }
        let adapter_name = text("adapter").unwrap_or_else(|| "plain".to_string());
        let adapter = Adapter::from_name(&adapter_name).ok_or_else(|| {
            format!("{name}: no adapter `{adapter_name}` (codex, claude, agy, grok, local, acp or plain)")
        })?;
        let read = v.get("read").and_then(|b| b.as_bool()).unwrap_or(false);
        let instructions = text("instructions").filter(|p| !p.trim().is_empty());
        let skills = v.get("skills").and_then(|b| b.as_bool()).unwrap_or(false);
        adapter
            .protocol()
            .validate_spec(&name, read, instructions.is_some(), skills)?;
        let account = text("account").filter(|p| !p.trim().is_empty()).map(PathBuf::from);
        if let Some(folder) = &account {
            if !custom || adapter.account_variable().is_none() {
                return Err(format!(
                    "{name}: only an agent of yours on Claude or Codex takes an \"account\""
                ));
            }
            if !folder.is_absolute() {
                return Err(format!("{name}: \"account\" must be a whole path"));
            }
        }
        let args = list("args")?;
        if matches!(adapter, Adapter::Acp | Adapter::Grok) && args.iter().any(|a| a.contains("{prompt}")) {
            return Err(format!(
                "{name}: an ACP agent takes no {{prompt}} in \"args\": Ringo sends the prompt over its input"
            ));
        }
        if adapter == Adapter::Local {
            crate::local_agent::check_own_args(&args).map_err(|e| format!("{name}: {e}"))?;
        }
        let os = if cfg!(windows) { "windows" } else { "unix" };
        let installer = v
            .get("installer")
            .and_then(|i| i.get(os))
            .and_then(|s| s.as_str())
            .map(str::to_string);
        Ok(Spec {
            program: text("program").unwrap_or_else(|| name.clone()),
            company: text("company").unwrap_or_else(|| format!("{name} (added by you)")),
            install: text("install").unwrap_or_default(),
            login: list("login")?,
            read,
            args,
            npm: text("npm"),
            self_update: text("self_update"),
            installer,
            adapter,
            name,
            custom,
            instructions,
            skills,
            account,
        })
    }

    /// Makes `cmd`, a run of this agent's program, sign in to the agent's own account.
    pub fn use_account(&self, cmd: &mut Command) {
        if let (Some(folder), Some(variable)) = (&self.account, self.adapter.account_variable()) {
            cmd.env(variable, folder);
        }
    }
}

struct RegistryEntry {
    spec: &'static Spec,
    active: bool,
}

static REGISTRY: std::sync::RwLock<Vec<RegistryEntry>> = std::sync::RwLock::new(Vec::new());

/// Every agent this process knows, the built-in ones first.
fn registry() -> std::sync::RwLockReadGuard<'static, Vec<RegistryEntry>> {
    static BUILT_IN: std::sync::Once = std::sync::Once::new();
    BUILT_IN.call_once(|| {
        let list: Vec<serde_json::Value> = serde_json::from_str(include_str!("agents.json")).expect("agents.json");
        let mut r = REGISTRY.write().unwrap_or_else(|e| e.into_inner());
        let home = ringo_home();
        r.extend(list.iter().map(|v| {
            let mut spec = Spec::from_json(v, false).expect("built-in agent");
            spec.install = with_modelfile(&spec.install, &home);
            RegistryEntry {
                spec: Box::leak(Box::new(spec)),
                active: true,
            }
        }));
    });
    REGISTRY.read().unwrap_or_else(|e| e.into_inner())
}

/// The `ollama` agent's install hint names Ringo's own copy of the ringo-coder Modelfile: a path read from the folder
/// the owner happens to be in would not find it. An install without that copy (a release's) is told where it is.
pub(crate) fn with_modelfile(install: &str, home: &Path) -> String {
    const AT: &str = "{ringo_coder_modelfile}";
    if !install.contains(AT) {
        return install.to_string();
    }
    let file = home.join("scripts").join("ringo_coder").join("Modelfile.ringo-coder");
    let at = match file.is_file() {
        true => format!("'{}'", file.display()),
        false => "Modelfile.ringo-coder (from scripts/ringo_coder/ in Ringo's repository, \
                  github.com/SkylerLK510/Ringo)"
            .to_string(),
    };
    install.replace(AT, &at)
}

/// Whether first-run setup connects this installed agent on Enter, and `ringo doctor` probes it before the owner
/// has set it up. The experimental local agent (`ollama`) is neither: the `ollama` program on PATH says nothing of
/// the model it needs or of the owner wanting it. It is listed, and set up when the owner names it.
pub fn set_up_by_default(agent: Agent) -> bool {
    let spec = agent.spec();
    !spec.custom && spec.adapter.capabilities().set_up_by_default
}

/// An agent: a handle on its entry, cheap to copy and compare.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Agent(usize);

impl Agent {
    /// Every active agent Ringo knows: the built-in ones, then the owner's.
    pub fn all() -> Vec<Agent> {
        registry()
            .iter()
            .enumerate()
            .filter_map(|(i, e)| e.active.then_some(Agent(i)))
            .collect()
    }

    pub fn spec(self) -> &'static Spec {
        registry()[self.0].spec
    }

    pub fn name(self) -> &'static str {
        &self.spec().name
    }

    /// Whether Ringo may not hand work from one to the other by itself, because one of them is on an account the owner
    /// keeps apart (`Spec::account`). The owner still can.
    pub fn apart_from(self, other: Agent) -> bool {
        self != other && (self.spec().account.is_some() || other.spec().account.is_some())
    }

    pub fn from_name(name: &str) -> Option<Agent> {
        // The local-model agent was briefly called `local` on this branch: that word is too common to name an agent
        // (`names_agent` would read "my local changes" as asking it), so a saved `local` means `ollama` now.
        let name = if name == "local" { "ollama" } else { name };
        registry()
            .iter()
            .position(|e| e.active && e.spec.name == name)
            .map(Agent)
    }

    /// Adds an agent to this process; refused when an active agent already has that name.
    /// Re-adding a previously unregistered custom agent with an identical spec reuses its slot
    /// without allocating again.
    pub fn register(spec: Spec) -> Result<Agent, String> {
        drop(registry()); // the built-in agents first
        let mut r = REGISTRY.write().unwrap_or_else(|e| e.into_inner());
        if r.iter().any(|e| e.active && e.spec.name == spec.name) {
            return Err(RingoError::AgentAlreadyExists(spec.name).into());
        }
        if let Some((idx, entry)) = r.iter_mut().enumerate().find(|(_, e)| !e.active && *e.spec == spec) {
            entry.active = true;
            return Ok(Agent(idx));
        }
        r.push(RegistryEntry {
            spec: Box::leak(Box::new(spec)),
            active: true,
        });
        Ok(Agent(r.len() - 1))
    }

    /// Marks a custom agent inactive so its name is immediately free for reuse without restarting
    /// Ringo, while keeping historical `Agent` handles valid for completed jobs and logs.
    /// Built-in agents cannot be unregistered.
    pub fn unregister(name: &str) -> Result<bool, String> {
        drop(registry());
        let mut r = REGISTRY.write().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = r.iter_mut().find(|e| e.active && e.spec.name == name) else {
            return Ok(false);
        };
        if !entry.spec.custom {
            return Err(RingoError::BuiltInAgentImmutable(name.to_string()).into());
        }
        entry.active = false;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_local_model_of_the_owners_says_where_it_answers_and_nothing_else() {
        let entry =
            |args: &[&str]| serde_json::json!({"name": "my-model", "adapter": "local", "read": true, "args": args});
        let good = [
            "--url",
            "http://127.0.0.1:1234/v1/chat/completions",
            "--window",
            "65536",
            "--model",
            "qwen",
        ];
        assert_eq!(Spec::from_json(&entry(&good), true).unwrap().args, good);
        for bad in [
            &["--mode", "auto"][..],
            &["--url", "http://example.com/v1"],
            &["--window", "12"],
            &["--model"],
            &["--model", "--mode"],
        ] {
            assert!(Spec::from_json(&entry(bad), true).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn an_account_kept_apart_is_a_claude_or_codex_agents_and_goes_to_its_program() {
        let path = std::env::temp_dir().join("accounts").join("work");
        let folder = path.to_str().unwrap();
        let entry = |adapter: &str, folder: &str| {
            let read = !matches!(adapter, "plain" | "acp");
            serde_json::json!({"name": "work", "adapter": adapter, "read": read, "account": folder})
        };
        for (adapter, variable) in [("claude", "CLAUDE_CONFIG_DIR"), ("codex", "CODEX_HOME")] {
            let spec = Spec::from_json(&entry(adapter, folder), true).unwrap();
            let mut cmd = Command::new("x");
            spec.use_account(&mut cmd);
            let set: Vec<_> = cmd.get_envs().collect();
            assert_eq!(set, [(variable.as_ref(), Some(folder.as_ref()))]);
            assert!(Spec::from_json(&entry(adapter, "work"), true).is_err(), "a whole path");
            assert!(Spec::from_json(&entry(adapter, folder), false).is_err());
        }
        for adapter in ["plain", "acp", "agy", "local"] {
            assert!(Spec::from_json(&entry(adapter, folder), true).is_err(), "{adapter}");
        }
    }

    #[test]
    fn an_acp_entry_with_a_prompt_in_its_arguments_is_refused_with_the_reason() {
        let entry = serde_json::json!({"name": "a", "adapter": "acp", "args": ["run", "--say={prompt}"]});
        let why = Spec::from_json(&entry, true).unwrap_err();
        assert!(why.contains("{prompt}") && why.contains("over its input"), "{why}");
    }

    #[test]
    fn custom_agent_can_be_unregistered_and_re_registered_live() {
        let name = format!("live-readd-{}", std::process::id());
        let entry = serde_json::json!({
            "name": name,
            "adapter": "plain",
            "program": "echo",
            "args": ["{prompt}"]
        });
        let spec = Spec::from_json(&entry, true).unwrap();
        let first = Agent::register(spec.clone()).unwrap();
        assert_eq!(Agent::from_name(&name), Some(first));
        assert!(Agent::all().contains(&first));

        // Duplicate while active is refused.
        assert!(Agent::register(spec.clone()).is_err());

        // Unregister frees the name immediately without restart.
        assert_eq!(Agent::unregister(&name), Ok(true));
        assert_eq!(Agent::from_name(&name), None);
        assert!(!Agent::all().contains(&first));
        // Historical handle remains safe to inspect.
        assert_eq!(first.name(), name);

        // Re-registering identical spec reuses the tombstoned slot without leaking.
        let second = Agent::register(spec).unwrap();
        assert_eq!(second, first);
        assert_eq!(Agent::from_name(&name), Some(second));

        // Clean up so this test leaves global registry tidy.
        assert_eq!(Agent::unregister(&name), Ok(true));
    }

    #[test]
    fn builtin_agent_cannot_be_unregistered() {
        let err = Agent::unregister("claude").unwrap_err();
        assert!(err.contains("built-in"), "unexpected error: {err}");
        assert!(Agent::from_name("claude").is_some());
    }
}
