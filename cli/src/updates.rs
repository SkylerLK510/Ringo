//! Engine updates. When the shell opens, a background check says which set-up agents changed version since the last
//! session and (each feed at most once a day) which have a newer release out. `/update` runs the update for you in
//! this terminal; with `/update auto on` the shell runs package-manager updates (Homebrew, npm, `claude update`) by
//! itself when it opens. No model call is made. RINGO_NO_UPDATE_CHECK=1 turns the release lookup off.
//!
//! Ringo also stages its own updates (`update_ringo`). It prefers a SHA-256-verified prebuilt release archive and
//! falls back to building that release's commit in an isolated worktree. In the shell, `/restart` applies the
//! staged update.

use ringo_cli::Agent;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DAY_S: u64 = 24 * 3600;

/// An update Ringo can run explicitly, with a separate pinned command when eligible for unattended updates.
#[derive(Clone, Debug, PartialEq)]
pub struct Update {
    pub agent: Agent,
    pub command: String,
    pub unattended_command: Option<String>,
    /// The version installed when the check ran.
    pub have: String,
}

static VERSION_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\d+\.\d+\.\d+").expect("valid version regex"));

/// The first x.y.z in a line such as `codex-cli 0.165.0` or `2.1.314 (Claude Code)`.
fn version(text: &str) -> Option<String> {
    VERSION_RE.find(text).map(|m| m.as_str().to_string())
}

fn newer(latest: &str, installed: &str) -> bool {
    let parts = |v: &str| v.split('.').map(|n| n.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    parts(latest) > parts(installed)
}

fn runnable(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    p.is_file()
}

/// The agent's program as PATH finds it, symlinks resolved (the install method shows in the real path).
fn locate(name: &str) -> Option<PathBuf> {
    let exts: &[&str] = if cfg!(windows) { &["exe", "cmd"] } else { &[""] };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .flat_map(|d| exts.iter().map(move |e| d.join(name).with_extension(e)))
        .find(|p| runnable(p))
        .map(|p| fs::canonicalize(&p).unwrap_or(p))
}

/// Where to ask for the newest release, and the update for this install, from where the program lives.
fn source(agent: Agent, path: &Path) -> Option<(String, Update)> {
    let spec = agent.spec();
    let package = spec.npm.as_deref()?; // no npm package: no public release feed to ask
    let real = path.to_string_lossy().replace('\\', "/");
    // A Homebrew name comes from the path, so it goes into a shell command only if it looks like one.
    let brew = |dir: &str| {
        real.split(dir)
            .nth(1)
            .and_then(|rest| rest.split('/').next())
            .filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || "-_.@+".contains(c)))
            .map(str::to_string)
    };
    let npm_feed = format!("https://registry.npmjs.org/{package}/latest");
    let (feed, command) = if let Some(cask) = brew("/Caskroom/") {
        (
            format!("https://formulae.brew.sh/api/cask/{cask}.json"),
            format!("brew upgrade --cask {cask}"),
        )
    } else if let Some(formula) = brew("/Cellar/") {
        (
            format!("https://formulae.brew.sh/api/formula/{formula}.json"),
            format!("brew upgrade {formula}"),
        )
    } else if real.contains("/node_modules/") || real.ends_with(".cmd") {
        (npm_feed, format!("npm install -g {package}@latest")) // a .cmd is npm's Windows shim
    } else if let Some(own) = &spec.self_update {
        (npm_feed, own.clone())
    } else {
        (npm_feed, spec.installer.clone()?)
    };
    Some((
        feed,
        Update {
            agent,
            command,
            unattended_command: None,
            have: String::new(),
        },
    ))
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Compatibility {
    pub status: &'static str,
    pub tested_versions: &'static [&'static str],
}

pub fn compatibility(agent: Agent, installed: Option<&str>) -> Compatibility {
    // Exact versions exercised in docs/reference/SHELL.md and the pinned containment workflow. Versions
    // between these points may work, but the project has no test evidence for all of them.
    let tested_versions: &[_] = match agent.name() {
        "claude" => &["2.1.290", "2.1.316", "2.1.322", "2.1.353", "2.1.358"],
        "codex" => &[
            "0.165.0", "0.166.0", "0.167.0", "0.169.0", "0.170.0", "0.179.0", "0.180.0",
        ],
        "agy" => &["1.4.12", "1.5.5", "1.5.8"],
        _ => &[],
    };
    let status = match installed {
        Some(version) if tested_versions.contains(&version) => "tested",
        Some(_) => "untested",
        None => "version unknown",
    };
    Compatibility {
        status,
        tested_versions,
    }
}

fn pinned_update(update: &Update, version: &str) -> Option<String> {
    if compatibility(update.agent, Some(version)).status != "tested" {
        return None;
    }
    let package = update.agent.spec().npm.as_deref()?;
    (update.command == format!("npm install -g {package}@latest"))
        .then(|| format!("npm install -g {package}@{version}"))
}

/// Runs `cmd` with stdin closed and its output in `log`; kills it past `limit`. Returns whether it exited 0.
// ceiling: kills the direct child only; a package manager's own children can outlive a timeout.
fn bounded(mut cmd: Command, log: &Path, limit: Duration) -> Option<bool> {
    // A fresh file, never one already there: create_new does not follow a planted symlink.
    let _ = fs::remove_file(log);
    let out = fs::OpenOptions::new().write(true).create_new(true).open(log).ok()?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(out.try_clone().ok()?)
        .stderr(out)
        .spawn()
        .ok()?;
    let start = Instant::now();
    let mut pause = Duration::from_millis(2);
    loop {
        if let Some(status) = child.try_wait().ok()? {
            return Some(status.success());
        }
        let left = limit.saturating_sub(start.elapsed());
        if left.is_zero() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(pause.min(left));
        pause = (pause * 2).min(Duration::from_millis(50));
    }
}

fn fetch_version(url: &str) -> Option<String> {
    if !url.starts_with("https://") {
        return None;
    }
    let out = Command::new("curl")
        .args([
            "--disable",
            "-fsSL",
            "--globoff",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--max-filesize",
            "1048576",
            "-m",
            "5",
            url,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    v.get("version")
        .or_else(|| v.get("versions")?.get("stable"))?
        .as_str()
        .and_then(version)
}

/// `PROGRAM --version`, given 10 seconds: an agent that hangs is stopped and skipped, not waited on.
fn installed_version(path: &Path, state_dir: &Path) -> Option<String> {
    fs::create_dir_all(state_dir).ok()?;
    let log = state_dir.join(format!(
        "version-probe-{}-{:?}.txt",
        std::process::id(),
        std::thread::current().id()
    ));
    let mut cmd = Command::new(path);
    cmd.arg("--version");
    ringo_cli::agent_env(&mut cmd);
    let ok = bounded(cmd, &log, Duration::from_secs(10)) == Some(true);
    let text = fs::read_to_string(&log).unwrap_or_default();
    let _ = fs::remove_file(&log);
    version(&text).filter(|_| ok)
}

fn now_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn load(state: &Path) -> serde_json::Value {
    let mut memo: serde_json::Value = fs::read(state)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}));
    for key in ["installed", "latest", "stamp"] {
        if !memo[key].is_object() {
            memo[key] = serde_json::json!({}); // a damaged file starts over instead of failing
        }
    }
    memo
}

/// Written whole with owner-only permissions and renamed into place, so two shells cannot leave half a file.
fn save(state: &Path, memo: &serde_json::Value) {
    if let Ok(text) = serde_json::to_vec_pretty(memo) {
        let _ = ringo_cli::state_file::replace(state, &text);
    }
}

/// The program's version, from `--version` only when the program changed since the last check: a new path
/// (Homebrew and Claude keep each version in a folder of its own) or a new modification time (an install over it).
/// Otherwise the last answer in `memo` stands, and no process starts.
fn probe_version_of(
    memo: &serde_json::Value,
    name: &str,
    path: &Path,
    state_dir: &Path,
) -> (Option<String>, Option<String>) {
    let stamp = fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|t| format!("{}\t{}", path.display(), t.as_nanos()));
    let known = memo["installed"][name]
        .as_str()
        .filter(|_| stamp.is_some() && memo["stamp"][name].as_str() == stamp.as_deref());
    let have = known.map(str::to_string).or_else(|| installed_version(path, state_dir));
    (stamp, have)
}

fn apply_version_of(memo: &mut serde_json::Value, name: &str, stamp: Option<String>, have: Option<&str>) {
    if let Some(have) = have {
        memo["stamp"][name] = stamp.into();
        memo["installed"][name] = have.into();
    }
}

#[cfg(test)]
fn version_of(memo: &mut serde_json::Value, name: &str, path: &Path, state_dir: &Path) -> Option<String> {
    let (stamp, have) = probe_version_of(memo, name, path, state_dir);
    apply_version_of(memo, name, stamp, have.as_deref());
    have
}

/// Installed version of `agent` on PATH, or None if not installed or `--version` did not answer.
pub fn agent_version(agent: Agent) -> Option<String> {
    locate(&agent.spec().program).and_then(|p| installed_version(&p, &ringo_cli::state_root()))
}

/// Human-readable install method inferred from the resolved executable path.
fn install_method(agent: Agent, path: &Path) -> &'static str {
    let real = path.to_string_lossy().replace('\\', "/");
    if real.contains("/Caskroom/") {
        "brew cask"
    } else if real.contains("/Cellar/") {
        "brew formula"
    } else if real.contains("/node_modules/") || real.ends_with(".cmd") {
        "npm"
    } else if agent.spec().self_update.is_some() {
        "self-update"
    } else if agent.spec().installer.is_some() {
        "installer"
    } else {
        "manual"
    }
}

/// Snapshot of one agent's update state for `/update status` and `ringo update --check`.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct AgentUpdateStatus {
    pub name: String,
    pub installed: bool,
    pub path: Option<String>,
    pub current: Option<String>,
    pub latest: Option<String>,
    pub update_available: bool,
    pub method: String,
    pub command: Option<String>,
}

/// One line per agent that changed since the last session or has a newer release, and the updates that would bring
/// each outdated agent up to date. `state` holds the installed versions and each feed's last answer; it is rewritten.
pub fn check(agents: &[Agent], state: &Path) -> (Vec<String>, Vec<Update>) {
    check_fresh(agents, state, false)
}

/// Like `check`, but when `force` is true bypasses the 24-hour feed cache so explicit `/update check` or
/// `ringo update` queries live release feeds immediately.
pub fn check_fresh(agents: &[Agent], state: &Path, force: bool) -> (Vec<String>, Vec<Update>) {
    use std::collections::{BTreeSet, HashMap};
    let now = now_s();
    let mut memo = load(state);
    let releases = std::env::var_os("RINGO_NO_UPDATE_CHECK").is_none();
    let state_dir = ringo_cli::state_root();
    let probed: Vec<_> = std::thread::scope(|s| {
        let handles: Vec<_> = agents
            .iter()
            .map(|&agent| {
                let memo_ref = &memo;
                let state_dir_ref = &state_dir;
                s.spawn(move || {
                    let name = agent.name();
                    let path = locate(&agent.spec().program)?;
                    let before = memo_ref["installed"][name].as_str().map(str::to_string);
                    let (stamp, have) = probe_version_of(memo_ref, name, &path, state_dir_ref);
                    let have = have?;
                    let src = source(agent, &path).filter(|_| releases);
                    Some((name, before, stamp, have, src))
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().ok().flatten()).collect()
    });
    let stale_feeds: BTreeSet<String> = probed
        .iter()
        .flatten()
        .filter_map(|(_, _, _, _, src)| src.as_ref().map(|(feed, _)| feed))
        .filter(|feed| {
            force
                || memo["latest"][feed.as_str()]["checked"]
                    .as_u64()
                    .is_none_or(|t| now.saturating_sub(t) >= DAY_S)
        })
        .cloned()
        .collect();
    let fetched_feeds: HashMap<String, Option<String>> = std::thread::scope(|s| {
        let handles: Vec<_> = stale_feeds
            .iter()
            .map(|feed| {
                let feed_ref = feed.as_str();
                s.spawn(move || (feed_ref.to_string(), fetch_version(feed_ref)))
            })
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    for (feed, res) in &fetched_feeds {
        if let Some(out) = res {
            memo["latest"][feed.as_str()] = serde_json::json!({"version": out, "checked": now});
        }
    }
    let (mut lines, mut pending) = (Vec::new(), Vec::new());
    for item in probed.into_iter().flatten() {
        let (name, before, stamp, have, src) = item;
        apply_version_of(&mut memo, name, stamp, Some(&have));
        if let Some(before) = before.filter(|b| *b != have) {
            lines.push(format!(
                "  {name} changed {before} -> {have} since the last session; answers and token use \
                                can change with it"
            ));
        }
        let Some((feed, update)) = src else {
            continue;
        };
        if let Some(None) = fetched_feeds.get(&feed) {
            continue; // offline or the feed moved: say nothing, ask this feed again next time
        }
        if let Some(out) = memo["latest"][&feed]["version"]
            .as_str()
            .filter(|out| newer(out, &have))
        {
            let unattended_command = pinned_update(&update, out);
            let hold = if unattended_command.is_some() {
                ""
            } else {
                "; automatic update held (requires a tested version and a version-pinned installer)"
            };
            lines.push(format!(
                "  {name} {out} is out (you have {have}); /update installs it ({}{hold})",
                update.command
            ));
            pending.push(Update {
                have: have.clone(),
                unattended_command,
                ..update
            });
        }
    }
    save(state, &memo);
    (lines, pending)
}

/// Detailed per-agent update status for `/update status` and `ringo update --check`.
pub fn agent_statuses(agents: &[Agent], state: &Path, force: bool) -> Vec<AgentUpdateStatus> {
    use std::collections::{BTreeSet, HashMap};
    let now = now_s();
    let mut memo = load(state);
    let releases = std::env::var_os("RINGO_NO_UPDATE_CHECK").is_none();
    let state_dir = ringo_cli::state_root();
    let probed: Vec<_> = std::thread::scope(|s| {
        let handles: Vec<_> = agents
            .iter()
            .map(|&agent| {
                let memo_ref = &memo;
                let state_dir_ref = &state_dir;
                (
                    agent.name().to_string(),
                    s.spawn(move || {
                        let name = agent.name().to_string();
                        let Some(path) = locate(&agent.spec().program) else {
                            return (name, None);
                        };
                        let (stamp, current) = probe_version_of(memo_ref, &name, &path, state_dir_ref);
                        let method = install_method(agent, &path).to_string();
                        let src = source(agent, &path);
                        (name, Some((path, stamp, current, method, src)))
                    }),
                )
            })
            .collect();
        handles
            .into_iter()
            .map(|(name, h)| h.join().unwrap_or((name, None)))
            .collect()
    });
    let stale_feeds: BTreeSet<String> = if releases {
        probed
            .iter()
            .filter_map(|(_, details)| details.as_ref().and_then(|(_, _, _, _, src)| src.as_ref()))
            .map(|(feed, _)| feed)
            .filter(|feed| {
                force
                    || memo["latest"][feed.as_str()]["checked"]
                        .as_u64()
                        .is_none_or(|t| now.saturating_sub(t) >= DAY_S)
            })
            .cloned()
            .collect()
    } else {
        BTreeSet::new()
    };
    let fetched_feeds: HashMap<String, Option<String>> = std::thread::scope(|s| {
        let handles: Vec<_> = stale_feeds
            .iter()
            .map(|feed| {
                let feed_ref = feed.as_str();
                s.spawn(move || (feed_ref.to_string(), fetch_version(feed_ref)))
            })
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    for (feed, res) in &fetched_feeds {
        if let Some(v) = res {
            memo["latest"][feed.as_str()] = serde_json::json!({"version": v, "checked": now});
        }
    }
    let mut out = Vec::new();
    for (name, details) in probed {
        let Some((path, stamp, current, method, src)) = details else {
            out.push(AgentUpdateStatus {
                name,
                installed: false,
                path: None,
                current: None,
                latest: None,
                update_available: false,
                method: "not installed".into(),
                command: None,
            });
            continue;
        };
        apply_version_of(&mut memo, &name, stamp, current.as_deref());
        let (mut latest, mut command) = (None, None);
        if let Some((feed, update)) = src {
            command = Some(update.command);
            latest = memo["latest"][&feed]["version"].as_str().map(str::to_string);
        }
        let update_available = match (&latest, &current) {
            (Some(l), Some(c)) => newer(l, c),
            _ => false,
        };
        out.push(AgentUpdateStatus {
            name,
            installed: true,
            path: Some(path.display().to_string()),
            current,
            latest,
            update_available,
            method,
            command,
        });
    }
    save(state, &memo);
    out
}

fn shell(command: &str) -> Command {
    let mut cmd = Command::new(if cfg!(windows) { "cmd" } else { "sh" });
    cmd.args([if cfg!(windows) { "/C" } else { "-c" }, command]);
    ringo_cli::scrub_env(&mut cmd);
    // the owner's own update may need it to sign in to the registry their `.npmrc` names
    if let Some(token) = std::env::var_os("NODE_AUTH_TOKEN") {
        cmd.env("NODE_AUTH_TOKEN", token);
    }
    cmd
}

/// What an agent reports after its update ran, and whether it is now newer than when the check ran.
fn after(update: &Update, ran: Option<bool>, log: Option<&Path>) -> (String, bool) {
    let name = update.agent.name();
    let now = locate(&update.agent.spec().program).and_then(|p| installed_version(&p, &ringo_cli::state_root()));
    let output = log.map_or("its output is above the shell".into(), |l| {
        format!("its output is in {}", l.display())
    });
    let line = match (ran, &now) {
        (Some(true), Some(v)) if newer(v, &update.have) => format!("  {name} updated: {} -> {v}", update.have),
        (Some(true), Some(v)) => format!(
            "  {name}: `{}` ran, but {name} is still {v} (the release may not have \
                                          reached that installer yet)",
            update.command
        ),
        (Some(false), _) => format!("  {name}: `{}` failed; {output}", update.command),
        (None, _) => format!("  {name}: `{}` was stopped after 10 minutes; {output}", update.command),
        (Some(true), None) => {
            format!(
                "  {name}: `{}` finished, but `{name} --version` no longer answers",
                update.command
            )
        }
    };
    (line, now.is_some_and(|v| newer(&v, &update.have)))
}

/// Runs package-manager updates unattended (for `/update auto on`); output goes to `engine-update-NAME.log` beside
/// `state`. Returns what happened and every update still to do: installer scripts (left for `/update`) and any
/// that did not bring a newer version.
pub fn apply_unattended(pending: Vec<Update>, state: &Path) -> (Vec<String>, Vec<Update>) {
    let (mut lines, mut left) = (Vec::new(), Vec::new());
    for update in pending {
        let Some(command) = &update.unattended_command else {
            left.push(update);
            continue;
        };
        let log = state.with_file_name(format!("engine-update-{}.log", update.agent.name()));
        let ran = bounded(shell(command), &log, Duration::from_secs(600));
        let (line, done) = after(
            &Update {
                command: command.clone(),
                ..update.clone()
            },
            ran,
            Some(&log),
        );
        lines.push(line);
        if !done {
            left.push(update);
        }
    }
    (lines, left)
}

/// `/update`: runs each update in this terminal (the shell steps aside, as for /setup), so prompts and progress show.
/// Returns what happened and the updates that did not bring a newer version.
pub fn apply_here(pending: Vec<Update>) -> (Vec<String>, Vec<Update>) {
    let (mut lines, mut left) = (Vec::new(), Vec::new());
    for update in pending {
        println!("\n$ {}", update.command);
        let (line, done) = after(&update, shell(&update.command).status().ok().map(|s| s.success()), None);
        lines.push(line);
        if !done {
            left.push(update);
        }
    }
    (lines, left)
}

// Ringo's own update.

/// git with no prompt: a background fetch that would ask for a password or passphrase fails instead (ssh asks on the
/// terminal itself, over the shell's screen).
fn git_cmd(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    if std::env::var_os("GIT_SSH_COMMAND").is_none() {
        cmd.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }
    cmd
}

/// A local git question's answer, or None when git says no.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = git_cmd(dir)
        .args(args)
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// A bundled runtime can sit under an unrelated checkout (including a home dotfiles repo).
fn checkout_git(home: &Path, args: &[&str]) -> Option<String> {
    home.join(".git").exists().then(|| git(home, args)).flatten()
}

const DEFAULT_RELEASE_REPO: &str = "SkylerLK510/Ringo";

/// Prebuilt GitHub Release manifest published by `.github/workflows/release.yml`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct ReleaseManifest {
    pub tag: String,
    pub commit: String,
    pub assets: HashMap<String, ReleaseAsset>,
    /// Old feeds omit these. Newest first, excluding the release itself.
    #[serde(default)]
    first_parents: Vec<String>,
    #[serde(default)]
    recent_changes: Vec<String>,
    #[serde(skip)]
    verified_history: bool,
}

impl ReleaseManifest {
    /// Only a known forward step from a packaged runtime can skip the Git comparison.
    /// A source build, branch, or older release outside this window uses the full history.
    fn prebuilt_distance(&self, commit: &str, home: &Path, target: Option<&str>) -> Option<usize> {
        if !self.verified_history
            || commit.len() != 40
            || !commit.bytes().all(|b| b.is_ascii_hexdigit())
            || !self.assets.contains_key(target?)
            || home.join(".git").exists()
            || fs::read_to_string(home.join(".ringo-commit")).ok()?.trim() != commit
        {
            return None;
        }
        self.first_parents.iter().position(|id| id == commit).map(|i| i + 1)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub sha256: String,
    #[serde(default)]
    files: HashMap<String, String>,
}

/// Rust target triple for this binary's platform, matching `.github/workflows/release.yml`.
pub fn current_target() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        ("macos", "x86_64") => Some("x86_64-apple-darwin"),
        ("linux", "x86_64") => Some("x86_64-unknown-linux-gnu"),
        ("linux", "aarch64") => Some("aarch64-unknown-linux-gnu"),
        ("windows", "x86_64") => Some("x86_64-pc-windows-msvc"),
        _ => None,
    }
}

/// Lowercase hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    sha256_digest_hex(Sha256::digest(bytes).as_slice())
}

fn sha256_digest_hex(digest: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(digest.len() * 2);
    for &b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Streaming lowercase hex SHA-256 digest of a file (constant 64 KiB buffer).
fn sha256_file(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(sha256_digest_hex(hasher.finalize().as_slice()))
}

/// Byte-for-byte equality of two files using length pre-check and constant 64 KiB streaming reads.
fn files_equal(a: &Path, b: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let (mut fa, mut fb) = (fs::File::open(a)?, fs::File::open(b)?);
    if fa.metadata()?.len() != fb.metadata()?.len() {
        return Ok(false);
    }
    let (mut ba, mut bb) = ([0u8; 64 * 1024], [0u8; 64 * 1024]);
    loop {
        let na = fa.read(&mut ba)?;
        if na == 0 {
            return Ok(true);
        }
        let mut off = 0;
        while off < na {
            let nb = fb.read(&mut bb[off..na])?;
            if nb == 0 {
                return Ok(false);
            }
            off += nb;
        }
        if ba[..na] != bb[..na] {
            return Ok(false);
        }
    }
}

fn verify_file_sha256(path: &Path, expected_hex: &str) -> bool {
    let expected = expected_hex.trim();
    expected.len() == 64
        && expected.bytes().all(|b| b.is_ascii_hexdigit())
        && sha256_file(path).is_ok_and(|digest| digest.eq_ignore_ascii_case(expected))
}

fn release_repo() -> String {
    std::env::var("RINGO_RELEASE_REPO")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_RELEASE_REPO.to_string())
}

/// Where Ringo's releases are read from: RINGO_RELEASE_URL (HTTPS, or `file://` for a release on this computer),
/// else the GitHub repository's `latest` release. Any other scheme is refused rather than read in the clear.
fn release_base_url() -> Result<String, String> {
    let Some(url) = std::env::var("RINGO_RELEASE_URL").ok().filter(|s| !s.trim().is_empty()) else {
        return Ok(github_release_url(&release_repo()));
    };
    let url = url.trim().trim_end_matches('/').to_string();
    if url.starts_with("https://") || url.starts_with("file://") {
        Ok(url)
    } else {
        Err(format!(
            "RINGO_RELEASE_URL must start with https:// or file:// (it is {url})"
        ))
    }
}

fn github_release_url(repo: &str) -> String {
    format!("https://github.com/{repo}/releases/download/latest")
}

/// The GitHub token for `url`, only when it is GitHub's own over HTTPS: a token is never sent to a host
/// RINGO_RELEASE_URL names. curl does not carry a header given this way on to a redirect's other host (GitHub
/// serves the release files from one), so the token stays with GitHub.
fn token_for(url: &str) -> Option<String> {
    let authority = url
        .strip_prefix("https://")?
        .split(['/', '?', '#'])
        .next()?
        .to_ascii_lowercase();
    if !matches!(authority.as_str(), "github.com" | "api.github.com") {
        return None;
    }
    std::env::var("GITHUB_TOKEN")
        .ok()
        .or_else(|| std::env::var("GH_TOKEN").ok())
        .filter(|t| !t.trim().is_empty())
}

/// curl's configuration for a token, given on its standard input so the token is in no program's arguments
/// (which other users of the computer can list).
fn curl_token_config(token: &str) -> String {
    let quoted: String = token
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .flat_map(|c| match c {
            '"' | '\\' => vec!['\\', c],
            c => vec![c],
        })
        .collect();
    format!("header = \"Authorization: Bearer {quoted}\"\n")
}

/// Keep only the manifest in memory. curl can rewind its own output file on a retry, unlike stdout.
fn fetch_url(url: &str, timeout_secs: u64, dest: Option<&Path>) -> Option<Vec<u8>> {
    if let Some(path) = url.strip_prefix("file://") {
        return match dest {
            Some(file) => fs::copy(path, file).ok().map(|_| Vec::new()),
            None => fs::read(path).ok(),
        };
    }
    if !url.starts_with("https://") {
        return None;
    }
    let mut cmd = Command::new("curl");
    cmd.args([
        "--disable",
        "-fsSL",
        "--globoff",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "-m",
        &timeout_secs.to_string(),
    ]);
    if let Some(file) = dest {
        cmd.args([
            "--retry",
            "2",
            "--retry-max-time",
            "30",
            "--connect-timeout",
            "10",
            "-o",
        ])
        .arg(file);
    }
    if dest.is_none() {
        cmd.args(["--max-filesize", "1048576"]);
    }
    let token = token_for(url);
    if token.is_some() {
        cmd.args(["--config", "-"]);
    }
    let mut child = cmd
        .arg(url)
        .stdin(if token.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let (Some(token), Some(mut stdin)) = (token, child.stdin.take()) {
        use std::io::Write;
        let _ = stdin.write_all(curl_token_config(&token).as_bytes()); // dropped here: curl reads to its end
    }
    let out = child.wait_with_output().ok()?;
    out.status.success().then_some(out.stdout)
}

/// A manifest Ringo will act on: a full commit, and asset names that are plain file names.
fn valid_manifest(m: ReleaseManifest) -> Result<ReleaseManifest, String> {
    let plain = |n: &str| {
        !n.is_empty() && !n.starts_with('.') && n.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    if m.commit.len() != 40 || !m.commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("its manifest.json names no commit".into());
    }
    let digest = |v: &str| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit());
    if !m
        .assets
        .values()
        .all(|a| digest(&a.sha256) && a.files.values().all(|v| digest(v)))
    {
        return Err("its manifest.json contains an invalid SHA-256".into());
    }
    if !m.assets.values().all(|a| plain(&a.name)) {
        return Err("its manifest.json names a file that is not a plain file name".into());
    }
    Ok(m)
}

fn fetch_release_manifest(base_url: &str) -> Result<ReleaseManifest, String> {
    let parse = |bytes: &[u8]| {
        serde_json::from_slice::<ReleaseManifest>(bytes)
            .map_err(|e| format!("its manifest.json could not be read ({e})"))
            .and_then(valid_manifest)
    };
    let bytes = fetch_release_file(base_url, "manifest.json", 10, None)
        .ok_or_else(|| format!("the release at {base_url} could not be reached"))?;
    let mut manifest = parse(&bytes)?;
    if base_url.eq_ignore_ascii_case(&github_release_url(DEFAULT_RELEASE_REPO)) {
        if manifest.tag != "latest" {
            return Err("unexpected release tag".into());
        }
        if let Some(gh) = locate("gh") {
            verify_manifest(&gh, base_url, &bytes, &manifest.commit)?;
            manifest.verified_history = true;
        } else if manifest.first_parents.iter().any(|id| id == ringo_cli::COMMIT)
            && ringo_cli::COMMIT.len() == 40
            && ringo_cli::COMMIT.bytes().all(|b| b.is_ascii_hexdigit())
        {
            // An unsigned manifest alone cannot authorize a forward step. Compare exact
            // commits independently, falling back to Git when offline or rate limited.
            // Only the first page includes potentially large file patches.
            let url = format!(
                "https://api.github.com/repos/{DEFAULT_RELEASE_REPO}/compare/{}...{}?per_page=1&page=2",
                ringo_cli::COMMIT,
                manifest.commit
            );
            manifest.verified_history = fetch_url(&url, 10, None)
                .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
                .is_some_and(|v| v["status"] == "ahead" && v["base_commit"]["sha"] == ringo_cli::COMMIT);
        }
    } else if base_url.starts_with("file://") {
        // Local feeds are explicitly selected by the operator.
        manifest.verified_history = true;
    }
    Ok(manifest)
}

/// Never downgrade a failed verification to checksum-only. Cache only an exact
/// manifest previously verified in this process, never a receipt read from disk.
fn verify_manifest(gh: &Path, base_url: &str, bytes: &[u8], commit: &str) -> Result<(), String> {
    static VERIFIED: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
    let digest = sha256_hex(bytes);
    if VERIFIED.lock().is_ok_and(|last| last.as_ref() == Some(&digest)) {
        return Ok(());
    }
    let temp = Scratch::new(&std::env::temp_dir())?;
    let manifest = temp.0.join("manifest.json");
    let proof = temp.0.join("attestation.jsonl");
    fs::write(&manifest, bytes).map_err(|e| e.to_string())?;
    let name = format!("manifest-{digest}.jsonl");
    let bundle =
        fetch_release_file(base_url, &name, 15, None).ok_or("could not download the signed release attestation")?;
    fs::write(&proof, bundle).map_err(|e| e.to_string())?;
    let mut cmd = Command::new(gh);
    cmd.args(["attestation", "verify"])
        .arg(&manifest)
        .arg("--bundle")
        .arg(&proof)
        .args([
            "--repo",
            DEFAULT_RELEASE_REPO,
            "--signer-workflow",
            "SkylerLK510/Ringo/.github/workflows/release.yml",
            "--source-ref",
            "refs/heads/main",
            "--source-digest",
            commit,
            "--deny-self-hosted-runners",
        ])
        .env("GH_PROMPT_DISABLED", "1");
    if bounded(cmd, &temp.0.join("verify.log"), Duration::from_secs(30)) != Some(true) {
        return Err("release signature verification failed. Check your connection and GitHub CLI version".into());
    }
    if let Ok(mut last) = VERIFIED.lock() {
        *last = Some(digest);
    }
    Ok(())
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(parent: &Path) -> Result<Self, String> {
        let dir = parent.join(format!("unpack-{}", ringo_cli::task::request_id()));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(&dir)
            .map_err(|e| format!("could not create a private download directory: {e}"))?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fetch_release_file(base_url: &str, name: &str, timeout: u64, dest: Option<&Path>) -> Option<Vec<u8>> {
    fetch_url(&format!("{base_url}/{name}"), timeout, dest).or_else(|| {
        let repo = release_repo();
        if base_url != github_release_url(&repo) {
            return None;
        }
        let stdout = match dest {
            Some(file) => Stdio::from(fs::File::create(file).ok()?), // discard a partial curl download
            None => Stdio::piped(),
        };
        let out = Command::new("gh")
            .args(["release", "download", "latest", "-R", &repo, "-p", name, "-O", "-"])
            .stdout(stdout)
            .env("GH_PROMPT_DISABLED", "1")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        out.status.success().then_some(out.stdout)
    })
}

/// What one check of Ringo's own update found.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    /// Nothing newer that this build takes: it is the release, or holds all of it already.
    Current,
    /// The release is downloaded and verified, or built, ready to go in when the shell ends: the line and its binary.
    Staged(String, StagedUpdate),
    /// A newer release that this build does not take by itself; the line says why and how to take it.
    Available(String),
    /// An automatic check was disabled.
    Unavailable,
    /// The check did not finish (offline, no release, a download or build that failed); the line says why.
    Failed(String),
}

/// Where this build stands against the release: whether taking it moves forward along main.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Relation {
    /// The release holds this build's commit: it is newer.
    Behind,
    /// This build holds the release's commit already: taking it would go back.
    Ahead,
    /// Not on one line (a branch), or the history to tell could not be read.
    Unknown,
}

fn relation(commit: &str, new: &str, home: &Path, repo: Option<&Path>) -> Relation {
    let ancestor = |at: &Path, a: &str, b: &str| git(at, &["merge-base", "--is-ancestor", a, b]).is_some();
    let in_checkout = |a, b| checkout_git(home, &["merge-base", "--is-ancestor", a, b]).is_some();
    if repo.is_some_and(|r| ancestor(r, commit, new)) || in_checkout(commit, new) {
        Relation::Behind
    } else if in_checkout(new, commit) || repo.is_some_and(|r| ancestor(r, new, commit)) {
        Relation::Ahead
    } else {
        Relation::Unknown
    }
}

/// Ringo's own copy of its history (install/repo.git), fetched so it holds the release's commit `new`: None when
/// it cannot be (offline, no git). No checkout of the owner's is ever written to.
fn history(home: &Path, install: &Path, new: &str) -> Option<PathBuf> {
    fs::create_dir_all(install).ok()?;
    let (repo, log) = (install.join("repo.git"), install.join("update.log"));
    if !repo.join("HEAD").is_file() {
        let url = checkout_git(home, &["remote", "get-url", "origin"])
            .unwrap_or_else(|| format!("https://github.com/{}.git", release_repo()));
        let tmp = install.join(format!("repo-{}.tmp", std::process::id()));
        let mut clone = git_cmd(install);
        clone.args(["clone", "--bare", "--quiet", &url]).arg(&tmp);
        if bounded(clone, &log, Duration::from_secs(120)) != Some(true) || fs::rename(&tmp, &repo).is_err() {
            let _ = fs::remove_dir_all(&tmp); // offline, or another shell made it first
        }
    }
    if !repo.join("HEAD").is_file() {
        return None;
    }
    let has = || git(&repo, &["cat-file", "-e", &format!("{new}^{{commit}}")]).is_some();
    let mut fetch = git_cmd(&repo);
    fetch.args(["fetch", "--quiet", "origin", "+refs/heads/main:refs/heads/main"]);
    let _ = bounded(fetch, &log, Duration::from_secs(60));
    if !has() {
        // a tagged release off main's tip: asked for by name
        let mut fetch = git_cmd(&repo);
        fetch.args(["fetch", "--quiet", "origin", new]);
        let _ = bounded(fetch, &log, Duration::from_secs(60));
    }
    has().then_some(repo)
}

/// The file in a prebuilt version's folder that says what was unpacked there, so a later check can verify it.
const PREBUILT: &str = ".prebuilt.json";

fn bin_name() -> &'static str {
    if cfg!(windows) { "ringo.exe" } else { "ringo" }
}

/// Pinned to the verified download while a session waits for /restart.
#[derive(Clone, Debug, PartialEq)]
pub struct StagedUpdate {
    pub path: PathBuf,
    files: HashMap<String, String>,
    bundle: bool,
}

impl StagedUpdate {
    pub fn built(path: PathBuf) -> std::io::Result<Self> {
        let files = HashMap::from([(bin_name().to_string(), sha256_file(&path)?)]);
        Ok(Self {
            path,
            files,
            bundle: false,
        })
    }

    /// Whether what is staged is still what was verified or built.
    pub fn is_intact(&self) -> bool {
        let (Some(parent), Some(digest)) = (self.path.parent(), self.files.get(bin_name())) else {
            return false;
        };
        !self.path.is_symlink()
            && match self.bundle {
                true => bundle_files(parent).is_ok_and(|files| files == self.files),
                false => verify_file_sha256(&self.path, digest),
            }
    }

    /// What `/restart` runs once `installed` says how putting this in the place of `exe` went. One that could not go
    /// there (a folder the owner cannot write to, a full disk) runs from where it is staged, or every restart would
    /// come back to the old version. One that changed after it was verified never runs.
    pub fn restart_target(&self, exe: &Path, installed: &Result<(), String>) -> PathBuf {
        match installed {
            Err(_) if self.is_intact() => self.path.clone(),
            _ => exe.to_path_buf(),
        }
    }
}

/// Hash regular files without following links. Unexpected files also invalidate a
/// cached runtime: a local receipt isn't evidence that its contents came from CI.
fn bundle_files(root: &Path) -> std::io::Result<HashMap<String, String>> {
    use std::io::{Error, ErrorKind};
    let invalid = || Error::new(ErrorKind::InvalidData, "invalid bundle entry");
    if !root.symlink_metadata()?.is_dir() {
        return Err(invalid());
    }
    let mut files = HashMap::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                dirs.push(path);
            } else if kind.is_file() {
                let name = path
                    .strip_prefix(root)
                    .map_err(|_| invalid())?
                    .to_str()
                    .ok_or_else(invalid)?;
                if !matches!(name, PREBUILT | ".used") {
                    files.insert(name.replace(std::path::MAIN_SEPARATOR, "/"), sha256_file(&path)?);
                }
            } else {
                return Err(invalid());
            }
        }
    }
    Ok(files)
}

// Older feeds lack per-file hashes. Reuse only the last verified inventory
// from this process, keyed by the archive digest, never a local receipt.
static LAST_BUNDLE: std::sync::Mutex<Option<ReleaseAsset>> = std::sync::Mutex::new(None);

fn cached_prebuilt(dir: &Path, asset: &ReleaseAsset) -> bool {
    asset.files.contains_key(bin_name())
        && dir.join("ringo.py").is_file()
        && ["plans", "prompts", "local_worker"]
            .iter()
            .all(|name| dir.join(name).is_dir())
        && bundle_files(dir).is_ok_and(|actual| actual == asset.files)
}

/// The names in an archive, refused when one would land outside the folder it is unpacked into.
fn safe_members(archive: &Path) -> Result<(), String> {
    let out = Command::new("tar")
        .env_remove("TAR_OPTIONS")
        .arg("-tf")
        .arg(archive)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("tar could not run: {e}"))?;
    if !out.status.success() {
        return Err("it is not an archive tar can read".into());
    }
    let types = Command::new("tar")
        .env_remove("TAR_OPTIONS")
        .arg("-tvf")
        .arg(archive)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("tar could not run: {e}"))?;
    if !types.status.success()
        || String::from_utf8_lossy(&types.stdout)
            .lines()
            .any(|line| !line.starts_with(['-', 'd']))
    {
        return Err("it contains links or special files".into());
    }
    let names = String::from_utf8_lossy(&out.stdout);
    match names
        .lines()
        .find(|n| n.starts_with('/') || n.contains('\\') || n.contains(':') || n.split('/').any(|part| part == ".."))
    {
        Some(bad) => Err(format!("it holds a file outside its folder ({bad})")),
        None => Ok(()),
    }
}

/// Downloads, verifies and unpacks a release's prebuilt archive (the binary and its runtime files) into
/// `install/COMMIT`, whole or not at all: it is unpacked beside, checked, then renamed into place.
fn stage_prebuilt(
    manifest: &ReleaseManifest,
    asset: &ReleaseAsset,
    base_url: &str,
    install: &Path,
    lacks: &str,
) -> Outcome {
    let short = &manifest.commit[..7];
    let dir = install.join(&manifest.commit);
    let bin = dir.join(bin_name());
    let staged = |files| {
        let _ = ringo_cli::state_file::replace(&dir.join(".used"), b"");
        Outcome::Staged(
            format!("  Ringo updated to {short}{lacks} (prebuilt, SHA-256 verified) · /restart to apply"),
            StagedUpdate {
                path: bin.clone(),
                files,
                bundle: true,
            },
        )
    };
    let failed = |why: String| Outcome::Failed(format!("  Ringo {short} is out, but {why}"));
    // Each shell checks and, if necessary, repairs a release under the same lock.
    let _lock = match ringo_cli::state_file::lock(&dir) {
        Ok(lock) => lock,
        Err(err) => return failed(format!("{} could not be locked: {err}", dir.display())),
    };
    let legacy = if asset.files.is_empty() {
        LAST_BUNDLE
            .lock()
            .ok()
            .and_then(|last| last.as_ref().filter(|a| a.sha256 == asset.sha256).cloned())
    } else {
        None
    };
    let expected = legacy.as_ref().unwrap_or(asset);
    if cached_prebuilt(&dir, expected)
        && fs::read_to_string(dir.join(".ringo-commit")).is_ok_and(|id| id.trim() == manifest.commit)
    {
        return staged(expected.files.clone());
    }
    let request = ringo_cli::task::request_id();
    let scratch = match Scratch::new(install) {
        Ok(scratch) => scratch,
        Err(e) => return failed(e),
    };
    let archive = scratch.0.join("archive");
    let unpack = scratch.0.join("bundle");
    if fetch_release_file(base_url, &asset.name, 120, Some(&archive)).is_none() {
        return failed(format!("could not download {} from {base_url}", asset.name));
    }
    if !verify_file_sha256(&archive, &asset.sha256) {
        return Outcome::Failed(format!(
            "  Ringo {short} update rejected: SHA-256 checksum mismatch for {}",
            asset.name
        ));
    }
    if let Err(why) = safe_members(&archive) {
        return failed(format!("archive {} was refused: {why}", asset.name));
    }
    let extracted = fs::create_dir(&unpack).is_ok()
        && Command::new("tar")
            .env_remove("TAR_OPTIONS")
            .arg("-xf")
            .arg(&archive)
            .arg("-C")
            .arg(&unpack)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
    let _ = fs::remove_file(&archive);
    let unpacked_bin = unpack.join(bin_name());
    if !extracted || !unpacked_bin.is_file() {
        return failed(format!("archive {} could not be extracted", asset.name));
    }
    // a binary without its runtime files cannot run a pipeline: such an archive is not staged
    let required = [
        ("ringo.py", unpack.join("ringo.py").is_file()),
        ("prompts", unpack.join("prompts").is_dir()),
        ("plans", unpack.join("plans").is_dir()),
        ("local_worker", unpack.join("local_worker").is_dir()),
    ];
    if let Some((missing, _)) = required.into_iter().find(|(_, present)| !present) {
        return failed(format!("archive {} has no {missing}, so it was not staged", asset.name));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&unpacked_bin, fs::Permissions::from_mode(0o755));
    }
    let Ok(files) = bundle_files(&unpack) else {
        return failed("could not verify the unpacked files".into());
    };
    if !fs::read_to_string(unpack.join(".ringo-commit")).is_ok_and(|id| id.trim() == manifest.commit)
        || (!asset.files.is_empty() && files != asset.files)
    {
        return failed("archive contents do not match the release".into());
    }
    let binary_sha256 = &files[bin_name()];
    let meta = serde_json::json!({"commit": manifest.commit, "asset": asset.name, "archive_sha256": asset.sha256,
                                  "binary_sha256": binary_sha256});
    if fs::write(unpack.join(PREBUILT), meta.to_string()).is_err() {
        return failed(format!("{} could not be written", unpack.display()));
    }
    if dir.join(".git").exists() {
        return failed("the destination is a source checkout, refusing to replace it".into());
    }
    if asset.files.is_empty() {
        if let Ok(mut last) = LAST_BUNDLE.lock() {
            *last = Some(ReleaseAsset {
                files: files.clone(),
                ..asset.clone()
            });
        }
        // A different shell may already be running this verified version.
        if bundle_files(&dir).is_ok_and(|actual| actual == files) {
            return staged(files);
        }
    }
    // What is there is a damaged or older copy of this version: set it aside, and put it back if the new copy
    // cannot take its place, so a failed rename never leaves this version with no folder at all.
    let aside = dir.with_file_name(format!(
        "{}.old-{request}",
        dir.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()
    ));
    let set_aside = dir.exists() && fs::rename(&dir, &aside).is_ok();
    if fs::rename(&unpack, &dir).is_err() {
        if set_aside && !dir.exists() {
            let _ = fs::rename(&aside, &dir);
        } else if set_aside {
            let _ = fs::remove_dir_all(&aside);
        }
        // another shell put it there first
        return if cached_prebuilt(&dir, asset) {
            staged(asset.files.clone())
        } else {
            failed(format!("it could not be staged in {}", dir.display()))
        };
    }
    if set_aside {
        let _ = fs::remove_dir_all(&aside);
    }
    staged(files)
}

/// Ringo's own background update: checks the release (`.github/workflows/release.yml` publishes one only after the
/// tests pass for its commit) and stages it, a verified prebuilt archive where one is published for this platform,
/// else that same commit built from source in an isolated worktree. A build never goes back, and background checks
/// never replace a build of the owner's own (a branch, a dirty or moved checkout, RINGO_HOME): `/update` and
/// `ringo update` take the release for those.
pub fn update_ringo(exe: &Path) -> Outcome {
    update_ringo_mode(exe, false, fetch_release_manifest)
}

/// Explicit Ringo self-update invoked by `/update` or `ringo update`: takes the release even when the current binary
/// came from a feature branch or dirty checkout (never one that holds the release already).
pub fn update_ringo_explicit(exe: &Path) -> Outcome {
    update_ringo_mode(exe, true, fetch_release_manifest)
}

fn update_ringo_mode(
    exe: &Path,
    explicit: bool,
    manifest_for: impl FnOnce(&str) -> Result<ReleaseManifest, String>,
) -> Outcome {
    let (home, install) = (ringo_cli::ringo_home(), ringo_cli::state_root().join("install"));
    if home.starts_with(&install)
        && let Ok(_lock) = ringo_cli::state_file::lock(&home)
    {
        let _ = ringo_cli::state_file::replace(&home.join(".used"), b""); // this version is open: pruning leaves it (see prune)
    }
    if !explicit && std::env::var_os("RINGO_NO_UPDATE_CHECK").is_some() {
        return Outcome::Unavailable;
    }
    if exe.as_os_str().is_empty() {
        return Outcome::Failed("  Ringo was not updated: it could not find its own program".into());
    }
    if cfg!(windows) {
        let _ = fs::remove_file(exe.with_extension("old")); // the one the last install moved aside
    }
    let yours = std::env::var_os("RINGO_HOME").map(|_| "RINGO_HOME is set");
    match release_base_url() {
        Ok(base_url) => update_to_release(
            ringo_cli::COMMIT,
            &home,
            &install,
            &base_url,
            current_target(),
            OsStr::new("cargo"),
            explicit,
            yours,
            manifest_for,
        ),
        Err(why) => Outcome::Failed(format!("  Ringo was not updated: {why}")),
    }
}

/// The binary a shell's pipelines run: its version's own copy when the updater built it (never replaced), so they
/// stay its version after an update is installed; else the installed one.
pub fn own_binary(exe: &Path) -> PathBuf {
    let own = ringo_cli::ringo_home().join(exe.file_name().unwrap_or_default());
    if ringo_cli::ringo_home().starts_with(ringo_cli::state_root().join("install")) && own.is_file() {
        own
    } else {
        exe.to_path_buf()
    }
}

/// This build is the release. Ringo before #126 staged a release's binary alone in `install/COMMIT`, which is where a
/// release build finds its runtime, so a binary it installed has no `ringo.py`, prompts or plans to run pipelines
/// with. The release's bundle is unpacked there again. A folder with a runtime (a whole bundle, or a version built
/// from source as a worktree) is left alone, as is any build whose runtime is elsewhere.
fn repair_runtime(
    manifest: &ReleaseManifest,
    home: &Path,
    install: &Path,
    base_url: &str,
    target: Option<&str>,
) -> Outcome {
    let dir = install.join(&manifest.commit);
    if home != dir || dir.join("ringo.py").is_file() {
        return Outcome::Current;
    }
    let Some(asset) = target.and_then(|t| manifest.assets.get(t)) else {
        let platform = target.map_or_else(|| "this platform".to_string(), str::to_string);
        return Outcome::Failed(format!(
            "  Ringo {} runtime files are missing in {} and the release has no prebuilt for {platform}; \
             reinstall with install.sh or build from source (`cargo install --locked --path cli`)",
            &manifest.commit[..manifest.commit.len().min(7)],
            dir.display()
        ));
    };
    match stage_prebuilt(manifest, asset, base_url, install, "") {
        Outcome::Staged(..) => Outcome::Current, // the same binary: nothing to restart into
        Outcome::Failed(why) => Outcome::Failed(format!("{why} (its runtime files are missing)")),
        other => other,
    }
}

/// `commit`: this binary's (empty for a build with changes of its own). `yours`: why this build is the owner's to
/// update whatever its commit (RINGO_HOME is set). `explicit`: `/update` or `ringo update`, which take the release
/// even for such a build, never touching `home`.
#[allow(clippy::too_many_arguments)]
fn update_to_release(
    commit: &str,
    home: &Path,
    install: &Path,
    base_url: &str,
    target: Option<&str>,
    cargo: &OsStr,
    explicit: bool,
    yours: Option<&str>,
    manifest_for: impl FnOnce(&str) -> Result<ReleaseManifest, String>,
) -> Outcome {
    let manifest = match manifest_for(base_url) {
        Ok(m) => m,
        Err(why) => return Outcome::Failed(format!("  Ringo's update was not checked: {why}")),
    };
    let new = manifest.commit.as_str();
    if commit == new {
        return repair_runtime(&manifest, home, install, base_url, target);
    }
    let head = checkout_git(home, &["rev-parse", "HEAD"]);
    let changed = checkout_git(home, &["status", "--porcelain", "--untracked-files=no"]).is_some_and(|s| !s.is_empty());
    let yours = yours.or(match () {
        _ if commit.is_empty() => Some("it was built with changes of its own"),
        _ if head.as_deref().is_some_and(|h| h != commit) => Some("its checkout has moved on since it was built"),
        _ if changed => Some("its checkout has changes of its own"),
        _ => None,
    });
    // what the release is compared with: the commit this binary is, or where its checkout is when it has none
    let commit = if commit.is_empty() {
        head.as_deref().unwrap_or("")
    } else {
        commit
    };
    if commit == new {
        return Outcome::Current;
    }
    let short = &new[..7];
    let distance = manifest.prebuilt_distance(commit, home, target);
    let repo = if distance.is_some() {
        None
    } else {
        history(home, install, new)
    };
    let rel = if distance.is_some() {
        Relation::Behind
    } else if commit.is_empty() {
        Relation::Unknown
    } else {
        relation(commit, new, home, repo.as_deref())
    };
    if rel == Relation::Ahead {
        return Outcome::Current; // it holds the release already: taking it would go back
    }
    // how many of the release's changes it lacks; not known for a commit the release's history does not have
    let changes = repo
        .as_deref()
        .filter(|_| rel == Relation::Behind)
        .and_then(|r| git(r, &["rev-list", "--count", &format!("{commit}..{new}")]))
        .or_else(|| distance.map(|n| n.to_string()))
        .unwrap_or_default();
    let lacks = match changes.as_str() {
        "" | "0" => String::new(),
        "1" => " (1 new change)".into(),
        n => format!(" ({n} new changes)"),
    };
    let not_forward = match (rel, &repo) {
        (Relation::Behind, _) => None,
        (_, None) => Some("its history could not be compared with the release's"),
        _ => Some("it is from a commit that is not on main"),
    };
    if !explicit && let Some(why) = yours.or(not_forward) {
        let pull = if head.is_some() {
            format!(
                ", or git pull in {}, then cargo install --path cli there",
                home.display()
            )
        } else {
            String::new()
        };
        return Outcome::Available(format!(
            "  Ringo {short} is out{lacks}. This build does not update itself ({why}): \
                                          run /update to switch to it{pull}"
        ));
    }
    let outcome = match target.and_then(|t| manifest.assets.get(t)) {
        Some(asset) => stage_prebuilt(&manifest, asset, base_url, install, &lacks),
        None => {
            let platform = target.map_or_else(|| "this platform".to_string(), str::to_string);
            match repo.as_deref() {
                Some(repo) => build_release(repo, new, install, cargo, &lacks, &platform),
                None => Outcome::Failed(format!(
                    "  Ringo {short} is out, with no prebuilt for {platform}, and its source \
                                                 could not be fetched to build it"
                )),
            }
        }
    };
    if let Outcome::Staged(..) = &outcome {
        // A previous source install may still have worktrees to prune even if we skipped Git this time.
        let cached = install.join("repo.git");
        let history = repo
            .as_deref()
            .or_else(|| cached.join("HEAD").is_file().then_some(cached.as_path()));
        prune(history, install);
    }
    outcome
}

/// The release's commit built from source, for a platform the release has no prebuilt archive for.
fn build_release(repo: &Path, new: &str, install: &Path, cargo: &OsStr, lacks: &str, platform: &str) -> Outcome {
    let short = &new[..new.len().min(7)];
    let dir = install.join(new);
    let bin = dir.join(bin_name());
    if !bin.is_file() || !dir.join(".git").is_file() || dir.join(PREBUILT).exists() {
        // One build at a time, every version's: they share one build folder. A shell that finds one under way leaves
        // it be (a lock older than the build's limit is from a shell that ended mid-build).
        let lock = install.join("build.lock");
        if fs::create_dir(&lock).is_err() {
            let age = fs::metadata(&lock)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok());
            if age.is_none_or(|a| a < BUILD_LIMIT) {
                return Outcome::Failed(format!("  Ringo {short} is being built by another Ringo shell"));
            }
            let _ = fs::remove_dir(&lock);
            if fs::create_dir(&lock).is_err() {
                return Outcome::Failed(format!("  Ringo {short} is being built by another Ringo shell"));
            }
        }
        let built = build(repo, new, &dir, &bin, install, cargo);
        let _ = fs::remove_dir(&lock);
        if let Err(why) = built {
            return Outcome::Failed(format!("  Ringo {short} is out, but it did not build: {why}"));
        }
    }
    let Ok(bin) = StagedUpdate::built(bin) else {
        return Outcome::Failed("  Could not verify the built binary".into());
    };
    Outcome::Staged(
        format!(
            "  Ringo updated to {short}{lacks} (built from source: no prebuilt for {platform}) · /restart to apply"
        ),
        bin,
    )
}

const BUILD_LIMIT: Duration = Duration::from_secs(1800);

/// The version's own files (a worktree of Ringo's copy of the history) and its binary, built at low priority with
/// the build folder every version shares, so only Ringo itself compiles again.
fn build(repo: &Path, new: &str, dir: &Path, bin: &Path, install: &Path, cargo: &OsStr) -> Result<(), String> {
    let _ = git(repo, &["worktree", "remove", "--force", &dir.to_string_lossy()]); // a failed try's
    let _ = fs::remove_dir_all(dir);
    let _ = git(repo, &["worktree", "prune"]);
    git(
        repo,
        &[
            "worktree",
            "add",
            "--detach",
            "--force",
            "--quiet",
            &dir.to_string_lossy(),
            new,
        ],
    )
    .ok_or("git could not check it out")?;
    let mut cmd = if cfg!(unix) {
        Command::new("nice")
    } else {
        Command::new(cargo)
    };
    if cfg!(unix) {
        cmd.args(["-n", "10"]).arg(cargo);
    }
    let target = install.join("target");
    cmd.args(["build", "--release", "--locked", "--quiet", "--manifest-path"])
        .arg(dir.join("cli").join("Cargo.toml"))
        .env("RINGO_COMMIT", new)
        .env("RINGO_BUILD_HOME", dir)
        .env("CARGO_TARGET_DIR", &target);
    let log = install.join("build.log");
    match bounded(cmd, &log, BUILD_LIMIT) {
        Some(true) => {}
        Some(false) => {
            let detail = build_error_tail(&log).map(|l| format!(" ({l})")).unwrap_or_default();
            return Err(format!("cargo failed{detail}; its output is in {}", log.display()));
        }
        None => return Err("cargo did not start or did not finish in 30 minutes".into()),
    }
    let out = target.join("release").join(bin.file_name().unwrap_or_default());
    // Copied beside it, then renamed: `bin` being there is what says the version is built, and a copy cut short (a
    // full disk, a shell that ended) would leave part of a binary for the next shell to install.
    let part = bin.with_extension(format!("part{}", std::process::id()));
    fs::copy(&out, &part).and_then(|_| fs::rename(&part, bin)).map_err(|e| {
        let _ = fs::remove_file(&part);
        format!("{}: {e}", out.display())
    })
}

/// Puts the built `new` where `exe` is (nothing to do when it is there already), renamed into place whole, so a
/// `ringo` starting meanwhile runs one or the other. Windows cannot write over a running program but can rename it,
/// so the old one moves aside first.
pub fn install(exe: &Path, staged: &StagedUpdate) -> Result<(), String> {
    let new = &staged.path;
    let parent = new.parent().ok_or("missing update directory")?;
    let _lock = ringo_cli::state_file::lock(parent).map_err(|err| err.to_string())?;
    let digest = staged.files.get(bin_name()).ok_or("missing binary checksum")?;
    if !staged.is_intact() {
        return Err("the staged update changed after verification. Run the update again".into());
    }
    let say = |e: std::io::Error| {
        format!(
            "{} could not be replaced ({e}); {} is the new one",
            exe.display(),
            new.display()
        )
    };
    if files_equal(new, exe).unwrap_or(false) {
        return Ok(());
    }
    let tmp = exe.with_extension(format!("new-{}", ringo_cli::task::request_id()));
    let mut out = fs::File::create_new(&tmp).map_err(say)?;
    let copied = fs::File::open(new).and_then(|mut src| std::io::copy(&mut src, &mut out));
    drop(out);
    if copied.is_err() || !verify_file_sha256(&tmp, digest) {
        let _ = fs::remove_file(&tmp);
        return Err("could not copy and verify the new Ringo binary".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).map_err(say)?;
    }
    // Asked onto disk before it takes the old one's place: a rename can outlive a power cut that the copied bytes do
    // not. Best effort: where the copy cannot be synced (not every filesystem can, nor every handle), the install goes
    // on as it did before there was a sync, since the copy itself did not fail.
    let _ = fs::File::open(&tmp).and_then(|f| f.sync_all());
    let old = exe.with_extension("old");
    if cfg!(windows) {
        let _ = fs::remove_file(&old);
        fs::rename(exe, &old).map_err(say)?;
    }
    fs::rename(&tmp, exe).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        if cfg!(windows) {
            let _ = fs::rename(&old, exe);
        }
        say(e)
    })
}

/// Removes versions past the three newest that no open shell has used for three days: each open shell marks its own
/// (`.used`) when it opens and at every background check. A version built from source is a worktree of `repo`, left alone
/// when there is none to remove it from. Also sweeps sibling `<commit>.lock` files for removed or orphaned versions
/// and stale `unpack-*` / `*.old-*` leftovers from interrupted updates.
fn prune(repo: Option<&Path>, install: &Path) {
    prune_with_orphan_age(repo, install, BUILD_LIMIT);
}

fn is_commit_dir_name(name: &str) -> bool {
    name.len() >= 40 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_stale_temp_name(name: &str) -> bool {
    name.strip_prefix("unpack-").is_some_and(|rest| !rest.is_empty())
        || name
            .split_once(".old-")
            .is_some_and(|(stem, rest)| is_commit_dir_name(stem) && !rest.is_empty())
}

fn lock_sibling(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".lock");
    PathBuf::from(name)
}

enum ExistingLock {
    Missing,
    Busy,
    Held(fs::File),
}

fn try_lock_existing(path: &Path) -> ExistingLock {
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ExistingLock::Missing,
        Err(_) => return ExistingLock::Busy,
    };
    match file.try_lock() {
        Ok(()) => ExistingLock::Held(file),
        Err(_) => ExistingLock::Busy,
    }
}

fn remove_locked_file(path: &Path, lock: fs::File) {
    #[cfg(unix)]
    {
        let _ = fs::remove_file(path);
        drop(lock);
    }
    #[cfg(not(unix))]
    {
        drop(lock);
        let _ = fs::remove_file(path);
    }
}

fn prune_with_orphan_age(repo: Option<&Path>, install: &Path, max_orphan_age: Duration) {
    let age = |p: &Path| {
        fs::symlink_metadata(p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
    };
    let mut versions: Vec<(SystemTime, PathBuf)> = fs::read_dir(install)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            let lossy = name.to_string_lossy();
            is_commit_dir_name(&lossy) && e.file_type().is_ok_and(|t| t.is_dir())
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    versions.sort_by_key(|v| std::cmp::Reverse(v.0));
    for (_, dir) in versions.into_iter().skip(3) {
        if age(&dir.join(".used")).is_none_or(|a| a > Duration::from_secs(3 * DAY_S)) {
            let lock_path = lock_sibling(&dir);
            let held = match try_lock_existing(&lock_path) {
                ExistingLock::Busy => continue,
                ExistingLock::Missing => None,
                ExistingLock::Held(file) => Some(file),
            };
            if !dir.join(".git").is_file() {
                let _ = fs::remove_dir_all(&dir); // unpacked from a release archive, not a worktree
            } else if let Some(repo) = repo {
                let _ = git(repo, &["worktree", "remove", "--force", &dir.to_string_lossy()]);
            }
            if !dir.exists()
                && let Some(file) = held
            {
                remove_locked_file(&lock_path, file);
            }
        }
    }
    // Sweep orphaned `<commit>.lock` files (whose version directory no longer exists) and stale
    // `unpack-*` / `<commit>.old-*` leftovers from interrupted unpacks or renames.
    for entry in fs::read_dir(install).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let lossy = name.to_string_lossy();
        let path = entry.path();
        if let Some(stem) = lossy.strip_suffix(".lock")
            && is_commit_dir_name(stem)
        {
            if !install.join(stem).exists()
                && age(&path).is_some_and(|a| a >= max_orphan_age)
                && let ExistingLock::Held(file) = try_lock_existing(&path)
                && !install.join(stem).exists()
                && age(&path).is_some_and(|a| a >= max_orphan_age)
            {
                remove_locked_file(&path, file);
            }
            continue;
        }
        if is_stale_temp_name(&lossy) && age(&path).is_some_and(|a| a >= max_orphan_age) {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                let _ = fs::remove_dir_all(&path);
            } else {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

// The pipelines' release. Once a release is active, /review, /design, /research and /work run it rather than
// this Ringo's own files (docs/reference/RELEASES.md), so an update to Ringo leaves them where they were until the owner moves
// them. `/update` stages this Ringo and measures it against that release; `/update approve` activates it.

/// A release `/update` staged and measured, waiting for `/update approve`.
#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub id: String,
    /// The release it replaces: activation refuses if another has taken its place since.
    pub active: String,
    pub suite: String,
    /// What the speed check found, as the shell showed it.
    pub reason: String,
}

/// Whether a release runs the pipelines (with none, they run this Ringo's own files).
pub fn releases_on() -> bool {
    ringo_cli::state_root().join("active.json").exists()
}

/// Runtime files covered by a pipeline release inventory (matches `src/releases.py::RUNTIME`).
const RELEASE_RUNTIME: [&str; 19] = [
    "ringo.py",
    "src/harness.py",
    "src/taskreport.py",
    "src/backends.py",
    "src/pipelines.py",
    "src/context.py",
    "src/findings.py",
    "src/workflow.py",
    "src/spec_runner.py",
    "src/evaluate.py",
    "src/improve.py",
    "src/releases.py",
    "src/latency.py",
    "src/research.py",
    "src/siwc.py",
    "src/check.py",
    "src/ledger.py",
    "src/routing.py",
    "src/report.py",
];

/// Required runtime files for bundles staged before later modules joined (matches `REQUIRED_RUNTIME`).
const RELEASE_REQUIRED_RUNTIME: [&str; 11] = [
    "ringo.py",
    "src/harness.py",
    "src/backends.py",
    "src/pipelines.py",
    "src/context.py",
    "src/findings.py",
    "src/workflow.py",
    "src/evaluate.py",
    "src/improve.py",
    "src/releases.py",
    "src/latency.py",
];

const RELEASE_NATIVE_BINARY: &str = "bin/ringo";
const RELEASE_NATIVE_GATE: &str = "native-gate.json";

fn is_hex_64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_regular_no_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_file())
}

fn is_dir_no_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
}

fn read_regular_json(path: &Path) -> Result<serde_json::Value, String> {
    if !is_regular_no_symlink(path) {
        return Err("release metadata must be a regular file".into());
    }
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    ringo_cli::rt::workflow::strict_json_with_depth_limit(&text, 128).map_err(|e| e.to_string())
}

fn canonical_sha256(value: &serde_json::Value) -> String {
    use ringo_cli::rt::pyjson::{Opts, dumps_with};
    let text = dumps_with(
        value,
        Opts {
            separators: Some((",", ":")),
            sort_keys: true,
            ..Opts::default()
        },
    );
    sha256_hex(text.as_bytes())
}

fn valid_manifest_rel_path(name: &str) -> bool {
    if name.is_empty()
        || name == "."
        || name == "release.json"
        || name.starts_with('/')
        || name.ends_with('/')
        || name.contains("//")
    {
        return false;
    }
    name.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

fn release_pointer_active(root: &Path) -> Result<Option<String>, String> {
    let path = root.join("active.json");
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_symlink() => return Err("active pointer cannot be a symlink".into()),
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.to_string()),
    }
    let value = read_regular_json(&path)?;
    let obj = value.as_object().ok_or("invalid active pointer")?;
    if obj.len() != 3
        || !obj.contains_key("version")
        || !obj.contains_key("active")
        || !obj.contains_key("previous")
        || obj["version"].as_i64() != Some(1)
    {
        return Err("invalid active pointer".into());
    }
    for key in ["active", "previous"] {
        let entry = &obj[key];
        if !entry.is_null() {
            let e = entry.as_object().ok_or("invalid release/approval pointer identity")?;
            if e.len() != 2
                || !e.get("release").and_then(|v| v.as_str()).is_some_and(is_hex_64)
                || !e.get("approval").and_then(|v| v.as_str()).is_some_and(is_hex_64)
            {
                return Err("invalid release/approval pointer identity".into());
            }
        }
    }
    Ok(obj["active"]
        .as_object()
        .and_then(|a| a.get("release"))
        .and_then(|r| r.as_str())
        .map(str::to_string))
}

fn verify_release_bundle(root: &Path, rid: &str) -> Result<HashMap<String, String>, String> {
    if !is_hex_64(rid) {
        return Err("invalid release id".into());
    }
    let bundles_dir = root.join("bundles");
    let bundle = bundles_dir.join(rid);
    let manifest_path = bundle.join("release.json");
    if !is_dir_no_symlink(&bundles_dir)
        || !is_dir_no_symlink(&bundle)
        || fs::symlink_metadata(&manifest_path).is_ok_and(|m| m.file_type().is_symlink())
    {
        return Err("missing bundle or symlink".into());
    }
    let manifest = read_regular_json(&manifest_path)?;
    let obj = manifest.as_object().ok_or("release manifest integrity failure")?;
    let expected_keys = [
        "version",
        "files",
        "quality",
        "default_review_sha256",
        "python_cache_tag",
    ];
    let has_native = obj.contains_key("native");
    let expected_len = expected_keys.len() + usize::from(has_native);
    if obj.len() != expected_len
        || !expected_keys.iter().all(|k| obj.contains_key(*k))
        || obj["version"].as_i64() != Some(1)
        || canonical_sha256(&manifest) != rid
        || !obj["quality"].is_object()
        || !obj["default_review_sha256"].as_str().is_some_and(is_hex_64)
    {
        return Err("release manifest integrity failure".into());
    }
    let files_obj = obj["files"].as_object().ok_or("release manifest integrity failure")?;
    let mut files = HashMap::with_capacity(files_obj.len());
    for (name, val) in files_obj {
        let hash = val.as_str().ok_or("invalid bundle manifest path or hash")?;
        if !valid_manifest_rel_path(name) || !is_hex_64(hash) {
            return Err("invalid bundle manifest path or hash".into());
        }
        files.insert(name.clone(), hash.to_string());
    }
    let has_src = bundle.join("src").is_dir();
    for req in RELEASE_REQUIRED_RUNTIME {
        let key = if has_src {
            req
        } else {
            Path::new(req).file_name().and_then(|n| n.to_str()).unwrap_or(req)
        };
        if !files.contains_key(key) {
            return Err("release manifest integrity failure".into());
        }
    }
    if has_native {
        let native_ok = obj["native"].as_object().is_some_and(|n| {
            n.len() == 2
                && n.get("binary").and_then(|v| v.as_str()) == Some(RELEASE_NATIVE_BINARY)
                && n.get("gate").and_then(|v| v.as_str()) == Some(RELEASE_NATIVE_GATE)
        });
        if !native_ok || !files.contains_key(RELEASE_NATIVE_BINARY) || !files.contains_key(RELEASE_NATIVE_GATE) {
            return Err("release manifest integrity failure".into());
        }
    }
    let mut remaining: std::collections::HashSet<&str> = files.keys().map(String::as_str).collect();
    let mut pending = vec![(bundle.clone(), String::new())];
    let mut saw_manifest = false;
    while let Some((dir, prefix)) = pending.pop() {
        for entry in fs::read_dir(&dir).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let ftype = entry.file_type().map_err(|e| e.to_string())?;
            if ftype.is_symlink() {
                return Err("bundle contains a symlink".into());
            }
            let filename = entry.file_name();
            let name = format!("{prefix}{}", filename.to_str().ok_or("invalid bundle filename")?);
            if ftype.is_dir() {
                pending.push((entry.path(), format!("{name}/")));
            } else if ftype.is_file() {
                if name == "release.json" {
                    saw_manifest = true;
                    continue;
                }
                if !remaining.remove(name.as_str()) {
                    return Err("bundle file inventory changed".into());
                }
                let digest = sha256_file(&entry.path()).map_err(|e| e.to_string())?;
                if digest != files[&name] {
                    return Err("bundle content integrity failure".into());
                }
            } else {
                return Err("bundle contains an unsupported file type".into());
            }
        }
    }
    if !remaining.is_empty() || !saw_manifest {
        return Err("bundle file inventory changed".into());
    }
    Ok(files)
}

fn source_release_inventory(source: &Path) -> Result<HashMap<String, String>, String> {
    let source = fs::canonicalize(source).map_err(|e| e.to_string())?;
    for dir in ["plans", "prompts"] {
        if fs::symlink_metadata(source.join(dir)).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err("source directories cannot be symlinks".into());
        }
    }
    let mut rel_paths: Vec<String> = RELEASE_RUNTIME.iter().map(|s| (*s).to_string()).collect();
    for (dir, suffix) in [("prompts", ".md"), ("plans", ".json")] {
        let entries = match fs::read_dir(source.join(dir)) {
            Ok(entries) => entries,
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                continue;
            }
            Err(err) => return Err(err.to_string()),
        };
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry.file_name();
            let is_release_file = if cfg!(windows) {
                name.to_string_lossy().to_ascii_lowercase().ends_with(suffix)
            } else {
                name.as_encoded_bytes().ends_with(suffix.as_bytes())
            };
            if is_release_file {
                rel_paths.push(format!("{dir}/{}", name.to_str().ok_or("invalid source filename")?));
            }
        }
    }
    let mut inv = HashMap::with_capacity(rel_paths.len());
    for rel in rel_paths {
        let full = source.join(&rel);
        if !is_regular_no_symlink(&full) {
            return Err("source needs every runtime file, with no symlinks".into());
        }
        let digest = sha256_file(&full).map_err(|e| e.to_string())?;
        inv.insert(rel, digest);
    }
    Ok(inv)
}

/// Native Rust equivalent of `ringo.py release update --check` (zero Python subprocess spawned).
pub fn check_release_native(root: &Path, source: &Path) -> Result<serde_json::Value, String> {
    // A trailing separator or `/.` makes symlink_metadata follow the link on Unix.
    let root = root.components().as_path();
    if fs::symlink_metadata(root).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err("release state cannot be a symlink".into());
    }
    if let (Ok(root), Ok(source)) = (fs::canonicalize(root), fs::canonicalize(source))
        && root.starts_with(source)
    {
        return Err("release state must be outside the source repository".into());
    }
    let Some(active) = release_pointer_active(root)? else {
        return Ok(serde_json::json!({"active": serde_json::Value::Null, "behind": false}));
    };
    let manifest_files = verify_release_bundle(root, &active)?;
    let staged: HashMap<String, String> = manifest_files
        .into_iter()
        .filter(|(k, _)| !k.contains("__pycache__/") && k != RELEASE_NATIVE_BINARY && k != RELEASE_NATIVE_GATE)
        .collect();
    let current = source_release_inventory(source)?;
    Ok(serde_json::json!({"active": active, "behind": current != staged}))
}

/// `ringo.py release ARGS` from this Ringo's checkout: its JSON answer, or what it said went wrong.
fn release(args: &[&str]) -> Result<serde_json::Value, String> {
    let out = Command::new(ringo_cli::python())
        .arg(ringo_cli::ringo_home().join("ringo.py"))
        .arg("release")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr);
        return Err(said
            .lines()
            .last()
            .unwrap_or("it gave no reason")
            .trim_start_matches("release: ")
            .to_string());
    }
    serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())
}

/// The pipelines' release, run in the background. `full` is what `/update` runs: this Ringo staged and measured
/// against the active release, a few minutes of local work and no model call. Otherwise it is the shell's opening
/// check, which only says whether that release is behind this Ringo. Returns the line to show (empty: nothing to
/// say) and a release to approve.
pub fn check_release(full: bool) -> (String, Option<Release>) {
    let (line, ready, _) = check_release_detailed(full);
    (line, ready)
}

/// Like `check_release`, also returning any suppressed background error detail so `/dev` diagnostics can record it.
pub fn check_release_detailed(full: bool) -> (String, Option<Release>, Option<String>) {
    if !releases_on() {
        return (String::new(), None, None);
    }
    let outcome = if full {
        release(&["update"])
    } else {
        quick_release_check(&ringo_cli::state_root(), &ringo_cli::ringo_home(), || {
            release(&["update", "--check"])
        })
    };
    match outcome {
        Ok(answer) => {
            let (line, ready) = checked(&answer, full);
            (line, ready, None)
        }
        Err(e) if full => (format!("  the pipelines' release was not checked: {e}"), None, Some(e)),
        Err(e) => (String::new(), None, Some(e)),
    }
}

/// The shell's opening check, `release update --check`. Native on unix, where a differential test holds it to
/// Python's answer; Python's own (`python`) when the native check fails, since it refuses a few states Python
/// accepts, and on other systems, which have no native parity test.
fn quick_release_check(
    root: &Path,
    source: &Path,
    python: impl FnOnce() -> Result<serde_json::Value, String>,
) -> Result<serde_json::Value, String> {
    if cfg!(unix) {
        check_release_native(root, source).or_else(|_| python())
    } else {
        python()
    }
}

/// What a `release update` answer means for the owner (see check_release).
fn checked(answer: &serde_json::Value, full: bool) -> (String, Option<Release>) {
    let text = |key: &str| answer[key].as_str().unwrap_or("").to_string();
    let short = |key: &str| text(key).chars().take(8).collect::<String>();
    match (answer["behind"].as_bool().unwrap_or(false), full) {
        (false, false) => (String::new(), None),
        (false, true) => ("  the pipelines run this Ringo's release already".into(), None),
        (true, false) => (
            "  Ringo's pipelines (/review, /design, /research, /work) run an older release than this \
                           Ringo · /update checks the new one, then asks you"
                .into(),
            None,
        ),
        (true, true) if answer["slower"].as_u64() != Some(0) => (
            format!(
                "  the pipelines stay on {}: release {} was slower ({}), so it cannot go in",
                short("active"),
                short("release"),
                text("reason")
            ),
            None,
        ),
        (true, true) => {
            let ready = Release {
                id: text("release"),
                active: text("active"),
                suite: text("suite"),
                reason: text("reason"),
            };
            (
                format!(
                    "  the pipelines' new release {} is ready: {} · /update approve switches to it",
                    short("release"),
                    ready.reason
                ),
                Some(ready),
            )
        }
    }
}

/// `/update approve`: the checked release activated. The owner approves it, and the reason recorded for accepting
/// an uncertain check is what the shell showed them before they did.
pub fn approve(r: &Release) -> String {
    let who = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "the owner".into());
    let (by, why) = (
        format!("{who} with /update approve in the Ringo shell"),
        format!(
            "Approved with /update approve in the Ringo shell after it showed: {}",
            r.reason
        ),
    );
    match release(&[
        "activate",
        "--release",
        &r.id,
        "--latency-report",
        &r.suite,
        "--approved-by",
        &by,
        "--expected-current",
        &r.active,
        "--accept-uncertain",
        &why,
    ]) {
        Ok(_) => format!(
            "  the pipelines run release {} from their next run; to go back: ringo release rollback \
                          --expected-current {}",
            &r.id[..r.id.len().min(8)],
            r.id
        ),
        Err(e) => format!("  the pipelines were not switched: {e}"),
    }
}

/// Most informative diagnostic line from a failed cargo build log (prefers `error[...]` / `error:`, else last line).
fn build_error_tail(log: &Path) -> Option<String> {
    let text = fs::read_to_string(log).ok()?;
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let picked = lines
        .iter()
        .rev()
        .find(|l| l.starts_with("error[") || l.starts_with("error:"))
        .or_else(|| lines.last())?;
    Some(ringo_cli::parse::short(picked, 120))
}

/// Up to `max` commit one-liners between `from` and `to` in `repo`, for showing what an update contains.
pub fn recent_changes(repo: &Path, from: &str, to: &str, max: usize) -> Vec<String> {
    if from.is_empty() || to.is_empty() || from == to || max == 0 {
        return Vec::new();
    }
    let limit = max.to_string();
    let range = format!("{from}..{to}");
    git(repo, &["log", "--oneline", "--no-decorate", "-n", &limit, &range])
        .map(|s| {
            s.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Read-only status of Ringo's own build and how it compares to the published release (read when `fetch_remote`
/// is true; otherwise `relation` is "unchecked"). A release that could not be read is an `error`, never "up to date".
pub fn ringo_status(fetch_remote: bool) -> serde_json::Value {
    let home = ringo_cli::ringo_home();
    let install = ringo_cli::state_root().join("install");
    let commit = ringo_cli::COMMIT;
    let short_commit = &commit[..commit.len().min(7)];
    let head = checkout_git(&home, &["rev-parse", "HEAD"]);
    let compare_from = if commit.is_empty() {
        head.as_deref().unwrap_or("")
    } else {
        commit
    };
    let dirty = checkout_git(&home, &["status", "--porcelain", "--untracked-files=no"]).is_some_and(|s| !s.is_empty());
    let (mut release, mut behind_count, mut changes, mut error) = (None, 0u64, Vec::new(), None);
    let mut state = "unchecked";
    if fetch_remote {
        let manifest = release_base_url().and_then(|url| fetch_release_manifest(&url));
        match manifest.map(|m| (m.prebuilt_distance(commit, &home, current_target()), m)) {
            Err(why) => error = Some(why),
            Ok((_, m)) if m.commit == compare_from => {
                (release, state) = (Some(m.commit), "current");
            }
            Ok((Some(distance), m)) => {
                behind_count = distance as u64;
                changes = m
                    .recent_changes
                    .iter()
                    .take(distance.min(5))
                    .map(|line| line.chars().filter(|c| !c.is_control()).take(200).collect())
                    .collect();
                (release, state) = (Some(m.commit), "behind");
            }
            Ok((None, m)) => {
                let repo = history(&home, &install, &m.commit);
                let rel = if compare_from.is_empty() {
                    Relation::Unknown
                } else {
                    relation(compare_from, &m.commit, &home, repo.as_deref())
                };
                let comparable = |folder: &Path| {
                    !compare_from.is_empty()
                        && git(folder, &["cat-file", "-e", &format!("{compare_from}^{{commit}}")]).is_some()
                        && git(folder, &["cat-file", "-e", &format!("{}^{{commit}}", m.commit)]).is_some()
                };
                state = match rel {
                    Relation::Behind => "behind",
                    Relation::Ahead => "ahead",
                    Relation::Unknown
                        if (home.join(".git").exists() && comparable(&home))
                            || repo.as_deref().is_some_and(comparable) =>
                    {
                        "diverged"
                    }
                    Relation::Unknown => {
                        error = Some("the installed build and release histories could not be compared".into());
                        "unknown"
                    }
                };
                if let (Relation::Behind, Some(repo)) = (rel, &repo) {
                    behind_count = git(repo, &["rev-list", "--count", &format!("{compare_from}..{}", m.commit)])
                        .and_then(|c| c.parse().ok())
                        .unwrap_or(0);
                    changes = recent_changes(repo, compare_from, &m.commit, 5);
                }
                release = Some(m.commit);
            }
        }
    }
    let release_short = release.as_deref().map(|s| &s[..s.len().min(7)]);
    serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "commit": short_commit,
        "home": home.display().to_string(),
        "dirty_checkout": dirty,
        "release_commit": release_short,
        "latest_main": release_short, // the release's commit: kept under its old name for readers of this JSON
        "relation": state,
        "behind_commits": behind_count,
        "recent_changes": changes,
        "error": error,
    })
}

/// Crisp, aligned status summary for `/update status` and `ringo update --check`.
pub fn format_status(agents: &[Agent], state: &Path, force: bool, auto_update: bool) -> String {
    let r = ringo_status(force);
    let statuses = agent_statuses(agents, state, force);
    status_text(Some(&r), &statuses, auto_update, releases_on())
}

fn status_text(
    ringo: Option<&serde_json::Value>,
    statuses: &[AgentUpdateStatus],
    auto_update: bool,
    pipelines: bool,
) -> String {
    let mut out = Vec::new();
    if let Some(r) = ringo {
        let ver = r["version"].as_str().unwrap_or("0.1.0");
        let commit = r["commit"].as_str().unwrap_or("");
        let commit_tag = if commit.is_empty() {
            String::new()
        } else {
            format!(" ({commit})")
        };
        let behind = r["behind_commits"].as_u64().unwrap_or(0);
        let release = r["release_commit"].as_str().unwrap_or("the release");
        let ringo_state = match (r["relation"].as_str().unwrap_or(""), r["error"].as_str()) {
            (_, Some(why)) => format!("update not checked: {why}"),
            ("behind", _) if behind > 0 => {
                format!(
                    "update available -> {release} ({behind} new commit{})",
                    if behind == 1 { "" } else { "s" }
                )
            }
            ("behind", _) => format!("update available -> {release}"),
            ("diverged", _) => format!("release {release} is not on this build's branch (/update switches to it)"),
            ("unknown", _) => format!("release {release} is out; this build's history could not be compared with it"),
            ("current" | "ahead", _) => "up to date".into(),
            _ => "not checked (/update checks)".into(),
        };
        out.push(format!(
            "  Ringo {ver}{commit_tag} · {ringo_state} · auto agent updates: {}",
            if auto_update { "on" } else { "off" }
        ));
        if let Some(items) = r["recent_changes"].as_array() {
            for item in items.iter().filter_map(|v| v.as_str()) {
                out.push(format!("    · {item}"));
            }
        }
    }
    let pad = statuses.iter().map(|s| s.name.len()).max().unwrap_or(6).max(6);
    for s in statuses {
        let detail = if !s.installed {
            "not installed".to_string()
        } else {
            let cur = s.current.as_deref().unwrap_or("unknown");
            match (&s.latest, s.update_available) {
                (Some(lat), true) => format!("{cur} -> {lat} ({}; /update)", s.method),
                (Some(_), false) => format!("{cur} · up to date ({})", s.method),
                (None, _) => format!("{cur} ({})", s.method),
            }
        };
        out.push(format!("  {:<pad$}  {detail}", s.name));
    }
    if pipelines {
        let (line, _, error) = check_release_detailed(false);
        out.push(pipelines_status(line, error));
    }
    out.join("\n")
}

/// `/update status`'s pipelines line: a check that failed says so rather than passing for up to date.
fn pipelines_status(line: String, error: Option<String>) -> String {
    match error {
        Some(e) => format!("  pipelines  not checked: {e}"),
        None if line.is_empty() => "  pipelines  up to date with this Ringo".into(),
        None => line,
    }
}

const UPDATE_USAGE: &str = "\
usage: ringo update [OPTIONS]

Check and apply updates for Ringo, connected agent CLIs, and local pipeline releases.

Options:
  --check           Check for updates without installing them
  --json            Emit machine-readable JSON (implies --check)
  --agents-only     Only check/update connected agent CLIs
  --ringo-only      Only check/update Ringo itself
  --wait            Wait for a newly pushed release to publish before installing
  --commit <sha>    With --wait, wait until this commit (full or prefix) is published
  --timeout <secs>  Maximum seconds to wait with --wait (default: 900)
  --auto on|off     Toggle automatic package-manager agent updates on shell startup
  -h, --help        Show this help message
";

/// Strips the TUI-only `/restart to apply` suffix when printing from standalone `ringo update` CLI.
fn cli_staged_line(line: &str) -> &str {
    line.strip_suffix(" · /restart to apply").unwrap_or(line)
}

/// Returns runnable `ringo` binaries appearing earlier on `PATH` than `exe` that would shadow it.
fn shadowed_binaries(exe: &Path, path_env: Option<&OsStr>) -> Vec<PathBuf> {
    let Some(path_env) = path_env else {
        return Vec::new();
    };
    let target_real = fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    let name = bin_name();
    let mut shadows = Vec::new();
    for dir in std::env::split_paths(path_env) {
        let candidate = dir.join(name);
        if !runnable(&candidate) {
            continue;
        }
        let cand_real = fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
        if cand_real == target_real {
            break;
        }
        if !shadows.contains(&candidate) {
            shadows.push(candidate);
        }
    }
    shadows
}

/// Polls the release manifest until a newer release (or `target_commit` prefix, if specified) publishes.
fn wait_for_release(
    base_url: &str,
    current_commit: &str,
    target_commit: Option<&str>,
    timeout: Duration,
    poll_interval: Duration,
) -> Result<ReleaseManifest, String> {
    let target_lower = target_commit.map(|s| s.trim().to_ascii_lowercase());
    let matches = |m: &ReleaseManifest| match &target_lower {
        Some(prefix) if !prefix.is_empty() => m.commit.to_ascii_lowercase().starts_with(prefix),
        _ => m.commit != current_commit,
    };
    let start = Instant::now();
    let mut announced = false;
    loop {
        if let Ok(m) = fetch_release_manifest(base_url) {
            if matches(&m) {
                return Ok(m);
            }
            if !announced {
                let want = target_lower
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|s| format!("commit {s}"))
                    .unwrap_or_else(|| "a newer release".into());
                eprintln!(
                    "  Waiting for {want} to publish (latest is {}, polling every {}s, timeout {}s)...",
                    &m.commit[..m.commit.len().min(7)],
                    poll_interval.as_secs().max(1),
                    timeout.as_secs()
                );
                announced = true;
            }
        } else if !announced {
            eprintln!(
                "  Waiting for release manifest at {base_url} (polling every {}s, timeout {}s)...",
                poll_interval.as_secs().max(1),
                timeout.as_secs()
            );
            announced = true;
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Err(format!(
                "timed out after {}s waiting for release to publish",
                timeout.as_secs()
            ));
        }
        std::thread::sleep(poll_interval.min(remaining));
    }
}

/// Standalone `ringo update` subcommand.
pub fn run_cli(args: &[std::ffi::OsString]) -> std::process::ExitCode {
    let (mut check_only, mut json_out, mut agents_only, mut ringo_only, mut wait) = (false, false, false, false, false);
    let mut target_commit: Option<String> = None;
    let mut wait_timeout = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.to_str() {
            Some("--check") => check_only = true,
            Some("--json") => {
                check_only = true;
                json_out = true;
            }
            Some("--agents-only") => agents_only = true,
            Some("--ringo-only") => ringo_only = true,
            Some("--wait") => wait = true,
            Some("--commit") => match iter.next().and_then(|v| v.to_str()) {
                Some(sha)
                    if (1..=40).contains(&sha.trim().len()) && sha.trim().bytes().all(|b| b.is_ascii_hexdigit()) =>
                {
                    target_commit = Some(sha.trim().to_string());
                    wait = true;
                }
                _ => {
                    eprintln!("ringo update: --commit expects a hex commit SHA or prefix");
                    return std::process::ExitCode::from(2);
                }
            },
            Some("--timeout") => match iter.next().and_then(|v| v.to_str()).and_then(|v| v.parse::<u64>().ok()) {
                Some(secs) if secs > 0 => wait_timeout = Some(Duration::from_secs(secs)),
                _ => {
                    eprintln!("ringo update: --timeout expects a positive integer number of seconds");
                    return std::process::ExitCode::from(2);
                }
            },
            Some("--auto") => match iter.next().and_then(|v| v.to_str()) {
                Some("on") => match crate::theme::set_setting("auto_update", serde_json::json!(true)) {
                    Ok(()) => {
                        println!("ringo: automatic agent updates enabled on shell startup");
                        return std::process::ExitCode::SUCCESS;
                    }
                    Err(e) => {
                        eprintln!("ringo update: could not save setting: {e}");
                        return std::process::ExitCode::from(2);
                    }
                },
                Some("off") => match crate::theme::set_setting("auto_update", serde_json::json!(false)) {
                    Ok(()) => {
                        println!("ringo: automatic agent updates disabled on shell startup");
                        return std::process::ExitCode::SUCCESS;
                    }
                    Err(e) => {
                        eprintln!("ringo update: could not save setting: {e}");
                        return std::process::ExitCode::from(2);
                    }
                },
                _ => {
                    eprintln!("ringo update: --auto expects `on` or `off`");
                    return std::process::ExitCode::from(2);
                }
            },
            Some("-h" | "--help") => {
                print!("{UPDATE_USAGE}");
                return std::process::ExitCode::SUCCESS;
            }
            other => {
                eprintln!("ringo update: unknown argument {other:?}\n\n{UPDATE_USAGE}");
                return std::process::ExitCode::from(2);
            }
        }
    }
    if agents_only && ringo_only {
        eprintln!("ringo update: --agents-only and --ringo-only cannot be combined");
        return std::process::ExitCode::from(2);
    }
    if wait && (agents_only || check_only) {
        eprintln!("ringo update: --wait cannot be combined with --agents-only, --check, or --json");
        return std::process::ExitCode::from(2);
    }
    if wait_timeout.is_some() && !wait {
        eprintln!("ringo update: --timeout requires --wait or --commit");
        return std::process::ExitCode::from(2);
    }
    let agents = ringo_cli::configured_agents()
        .filter(|a| !a.is_empty())
        .unwrap_or_else(Agent::all);
    let state = ringo_cli::state_root().join("engine-versions.json");
    let auto = crate::theme::settings_all()
        .get("auto_update")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if check_only {
        let r = (!agents_only).then(|| ringo_status(true));
        let agents = if ringo_only {
            Vec::new()
        } else {
            agent_statuses(&agents, &state, true)
        };
        let pipelines = !ringo_only && !agents_only && releases_on();
        if json_out {
            let payload =
                serde_json::json!({"ringo": r, "auto_update": auto, "agents": agents, "releases_active": pipelines});
            println!("{}", serde_json::to_string_pretty(&payload).unwrap_or_default());
        } else {
            println!("{}", status_text(r.as_ref(), &agents, auto, pipelines));
        }
        return if r.as_ref().is_some_and(|status| status["error"].is_string()) {
            std::process::ExitCode::FAILURE
        } else {
            std::process::ExitCode::SUCCESS
        };
    }
    let mut any_failed = false;
    if !ringo_only {
        let (lines, pending) = check_fresh(&agents, &state, true);
        for line in &lines {
            println!("{line}");
        }
        if pending.is_empty() {
            println!("  All connected agents are up to date.");
        } else {
            let (done_lines, left) = apply_here(pending);
            for line in &done_lines {
                println!("{line}");
            }
            if !left.is_empty() {
                any_failed = true;
            }
        }
    }
    if !agents_only {
        let exe = std::env::current_exe()
            .map(|e| fs::canonicalize(&e).unwrap_or(e))
            .unwrap_or_default();
        let outcome = if wait {
            update_ringo_mode(&exe, true, |url| {
                let manifest = wait_for_release(
                    url,
                    ringo_cli::COMMIT,
                    target_commit.as_deref(),
                    wait_timeout.unwrap_or(Duration::from_secs(900)),
                    Duration::from_secs(10),
                )?;
                println!("  Release {} is now published.", &manifest.commit[..7]);
                Ok(manifest)
            })
        } else {
            println!("  Checking for a Ringo release...");
            update_ringo_explicit(&exe)
        };
        match outcome {
            Outcome::Staged(line, bin) => {
                println!("{}", cli_staged_line(&line));
                if let Err(e) = install(&exe, &bin) {
                    eprintln!("ringo update: {e}");
                    any_failed = true;
                } else {
                    println!("  Installed new Ringo binary at {}", exe.display());
                    for shadow in shadowed_binaries(&exe, std::env::var_os("PATH").as_deref()) {
                        eprintln!(
                            "  Warning: {} appears earlier on PATH and will shadow {}",
                            shadow.display(),
                            exe.display()
                        );
                    }
                }
            }
            Outcome::Unavailable => println!("  Ringo update checks are disabled."),
            Outcome::Available(line) => println!("{line}"),
            Outcome::Failed(line) => {
                eprintln!("{line}");
                any_failed = true;
            }
            Outcome::Current => println!("  Ringo itself is up to date."),
        }
        if !ringo_only && releases_on() {
            let (line, _) = check_release(false);
            if !line.is_empty() {
                println!("{line}");
            }
        }
    }
    if any_failed {
        std::process::ExitCode::FAILURE
    } else {
        std::process::ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pipelines_release_is_offered_only_when_measured_and_not_slower() {
        use serde_json::json;
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        // the opening check speaks only when the release is behind; /update always answers
        assert_eq!(
            checked(&json!({"active": a, "behind": false}), false),
            (String::new(), None)
        );
        assert!(
            checked(&json!({"active": a, "behind": false}), true)
                .0
                .contains("already")
        );
        assert!(
            checked(&json!({"active": a, "behind": true}), false)
                .0
                .contains("/update checks the new one")
        );
        let measured = json!({"active": a, "behind": true, "release": b, "suite": "/s/suite.json", "slower": 0,
                              "negligible": 3, "uncertain": 6, "reason": "0 slower, 3 negligible, 6 uncertain"});
        let (line, ready) = checked(&measured, true);
        assert!(
            line.contains("bbbbbbbb is ready: 0 slower, 3 negligible, 6 uncertain · /update approve"),
            "{line}"
        );
        assert_eq!(
            ready,
            Some(Release {
                id: b.clone(),
                active: a.clone(),
                suite: "/s/suite.json".into(),
                reason: "0 slower, 3 negligible, 6 uncertain".into()
            })
        );
        let slower = json!({"active": a, "behind": true, "release": b, "slower": 1, "reason": "1 slower"});
        let (line, ready) = checked(&slower, true);
        assert!(line.contains("stay on aaaaaaaa") && ready.is_none(), "{line}");
        // an answer that does not say how many were slower is not offered
        assert!(
            checked(&json!({"active": a, "behind": true, "release": b}), true)
                .1
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn ringo_updates_only_to_the_published_release() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ringo-self-update-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (origin, home, install, exe) = (
            dir.join("origin"),
            dir.join("home"),
            dir.join("install"),
            dir.join("bin/ringo"),
        );
        let run = |at: &Path, args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(at)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        let commit = |at: &Path, text: &str| {
            fs::write(at.join("a.txt"), text).unwrap();
            run(at, &["add", "."]);
            run(at, &["commit", "-qm", text]);
            git(at, &["rev-parse", "HEAD"]).unwrap()
        };
        fs::create_dir_all(&origin).unwrap();
        run(&origin, &["init", "-q", "-b", "main"]);
        let a = commit(&origin, "one");
        run(&dir, &["clone", "-q", &origin.to_string_lossy(), "home"]);
        let b = commit(&origin, "two");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, "old").unwrap();
        // a cargo that "builds" a binary naming the commit and home it was given, and counts its builds
        let cargo = dir.join("cargo");
        fs::write(
            &cargo,
            format!(
                "#!/bin/sh\necho x >> '{}/builds'\nmkdir -p \"$CARGO_TARGET_DIR/release\"\n\
            printf 'new %s %s' \"$RINGO_COMMIT\" \"$RINGO_BUILD_HOME\" > \"$CARGO_TARGET_DIR/release/ringo\"\n",
                dir.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
        let release_dir = dir.join("release");
        fs::create_dir_all(&release_dir).unwrap();
        let publish = |sha: &str| {
            fs::write(
                release_dir.join("manifest.json"),
                serde_json::json!({"tag":"latest", "commit":sha, "assets":{}}).to_string(),
            )
            .unwrap()
        };
        publish(&b);
        let base_url = format!("file://{}", release_dir.display());
        let update = |commit: &str| {
            update_to_release(
                commit,
                &home,
                &install,
                &base_url,
                None,
                cargo.as_os_str(),
                false,
                None,
                fetch_release_manifest,
            )
        };
        let builds = || {
            fs::read_to_string(dir.join("builds"))
                .map(|t| t.lines().count())
                .unwrap_or(0)
        };

        let said = format!(
            "  Ringo updated to {} (1 new change) (built from source: no prebuilt for this platform) · /restart to apply",
            &b[..7]
        );
        let Outcome::Staged(line, bin) = update(&a) else {
            panic!("not staged")
        };
        assert_eq!(line, said);
        assert_eq!(
            fs::read_to_string(&bin.path).unwrap(),
            format!("new {b} {}", install.join(&b).display()),
            "the version's own binary, whose prompts are its own version's"
        );
        assert_eq!(fs::read_to_string(install.join(&b).join("a.txt")).unwrap(), "two");
        assert_eq!(
            fs::read_to_string(&exe).unwrap(),
            "old",
            "an open shell keeps its version until it ends"
        );
        assert_eq!(
            update(&a),
            Outcome::Staged(said, bin.clone()),
            "said again (the shell shows a line once)"
        );
        assert_eq!(builds(), 1, "a version is built once");
        super::install(&exe, &bin).unwrap();
        assert_eq!(
            fs::read(&exe).unwrap(),
            fs::read(&bin.path).unwrap(),
            "in place when the shell ends"
        );
        assert_eq!(update(&b), Outcome::Current, "up to date");
        assert_eq!(
            fs::read_to_string(home.join("a.txt")).unwrap(),
            "one",
            "the owner's checkout is never written"
        );

        fs::create_dir(install.join("build.lock")).unwrap();
        let c = commit(&origin, "three");
        assert!(
            matches!(update(&a), Outcome::Staged(_, _)),
            "unpublished main is ignored"
        );
        publish(&c);
        assert!(matches!(update(&a), Outcome::Failed(s) if s.contains("another Ringo shell")));
        fs::remove_dir(install.join("build.lock")).unwrap();
        assert!(matches!(update(&a), Outcome::Staged(l, _) if l.contains(&c[..7]) && l.contains("2 new changes")));

        // Background check does not silently overwrite a dev/branch build, and tells how to update
        let (built, out) = (builds(), format!("  Ringo {} is out", &c[..7]));
        let how = format!(
            "run /update to switch to it, or git pull in {}, then cargo install --path cli there",
            home.display()
        );
        let told = |commit: &str, yours: Option<&str>| {
            let Outcome::Available(line) = update_to_release(
                commit,
                &home,
                &install,
                &base_url,
                None,
                cargo.as_os_str(),
                false,
                yours,
                fetch_release_manifest,
            ) else {
                panic!("not available")
            };
            assert!(line.ends_with(&how), "{line}");
            line
        };
        fs::write(home.join("a.txt"), "mine").unwrap();
        assert_eq!(
            told(&a, None),
            format!(
                "{out} (2 new changes). This build does not update itself (its checkout has changes of its own): {how}"
            )
        );
        assert!(told(&a, Some("RINGO_HOME is set")).contains("(RINGO_HOME is set)"));
        let d = commit(&home, "mine");
        assert_eq!(
            told(&d, None),
            format!("{out}. This build does not update itself (it is from a commit that is not on main): {how}")
        );
        assert!(told(&a, None).contains(
            "(2 new changes). This build does not update itself (its checkout has moved on since it was built)"
        ));
        assert!(
            told("", None).contains("(it was built with changes of its own)"),
            "a build with no commit is compared from its checkout"
        );
        assert_eq!(builds(), built, "none of them is built on background check");
        // Explicit /update (force=true) switches even a branch build to latest main without touching home
        let Outcome::Staged(forced_line, forced_bin) = update_to_release(
            &d,
            &home,
            &install,
            &base_url,
            None,
            cargo.as_os_str(),
            true,
            None,
            fetch_release_manifest,
        ) else {
            panic!("not staged")
        };
        assert!(
            forced_line.contains(&c[..7]) && forced_bin.path.is_file(),
            "{forced_line}"
        );
        // a branch that already holds main's newest lacks nothing, and neither does a build at main's newest
        run(&home, &["fetch", "-q", "origin"]);
        run(&home, &["reset", "-q", "--hard", "origin/main"]);
        assert_eq!(
            update(""),
            Outcome::Current,
            "at main's newest, with no commit of its own"
        );
        let e = commit(&home, "ahead");
        assert_eq!(
            (update(&e), update("")),
            (Outcome::Current, Outcome::Current),
            "ahead of main with all of main in it"
        );
        assert_eq!(
            update_to_release(
                &e,
                &home,
                &install,
                &base_url,
                None,
                cargo.as_os_str(),
                true,
                None,
                fetch_release_manifest
            ),
            Outcome::Current
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_versions_and_order() {
        assert_eq!(version("codex-cli 0.165.0").as_deref(), Some("0.165.0"));
        assert_eq!(version("2.1.314 (Claude Code)").as_deref(), Some("2.1.314"));
        assert_eq!(version("no version"), None);
        assert!(newer("0.166.0", "0.165.0"));
        assert!(newer("2.1.314", "2.1.99"));
        assert!(!newer("2.1.314", "2.1.314"));
        assert!(!newer("0.165.0", "0.166.0"));
    }

    #[test]
    fn picks_the_install_method() {
        let at = |agent, path: &str| source(agent, Path::new(path)).unwrap();
        let (codex, claude) = (Agent::from_name("codex").unwrap(), Agent::from_name("claude").unwrap());
        let (feed, update) = at(codex, "/opt/homebrew/Caskroom/codex/0.165.0/bin/codex");
        assert_eq!(feed, "https://formulae.brew.sh/api/cask/codex.json");
        assert_eq!(update.command, "brew upgrade --cask codex");
        assert_eq!(pinned_update(&update, "0.169.0"), None);
        let (feed, update) = at(claude, "/opt/homebrew/Caskroom/claude-code/2.1.314/claude");
        assert_eq!(feed, "https://formulae.brew.sh/api/cask/claude-code.json");
        assert_eq!(update.command, "brew upgrade --cask claude-code");
        assert_eq!(
            at(codex, "/opt/homebrew/Cellar/codex/0.165.0/bin/codex").1.command,
            "brew upgrade codex"
        );
        assert_eq!(
            at(codex, "/usr/local/lib/node_modules/@openai/codex/bin/codex.js")
                .1
                .command,
            "npm install -g @openai/codex@latest"
        );
        let shim = at(codex, r"C:\Users\u\AppData\Roaming\npm\codex.cmd");
        assert_eq!(shim.1.command, "npm install -g @openai/codex@latest");
        assert_eq!(
            pinned_update(&shim.1, "0.169.0").as_deref(),
            Some("npm install -g @openai/codex@0.169.0")
        );
        assert_eq!(pinned_update(&shim.1, "0.168.0"), None);
        assert_eq!(pinned_update(&shim.1, "0.999.0"), None);
        assert_eq!(
            at(claude, "/Users/u/.local/share/claude/versions/2.1.314").1.command,
            "claude update"
        );
        let native = at(codex, "/Users/u/.local/bin/codex").1;
        assert!(native.command.contains("chatgpt.com/codex/install") && pinned_update(&native, "0.169.0").is_none());
        assert!(source(Agent::from_name("grok").unwrap(), Path::new("/usr/local/bin/grok")).is_none());
        assert!(source(Agent::from_name("agy").unwrap(), Path::new("/opt/homebrew/bin/agy")).is_none());
        // A path segment that is not a Homebrew name never reaches a shell command.
        let odd = at(codex, "/opt/homebrew/Caskroom/codex;rm -rf ~/1/bin/codex").1;
        assert!(!odd.command.contains("rm -rf"));
    }

    #[test]
    fn a_damaged_state_file_starts_over() {
        let dir = std::env::temp_dir().join(format!("ringo-updates-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let state = dir.join("engine-versions.json");
        fs::write(&state, r#"{"installed": 3, "latest": []}"#).unwrap();
        assert_eq!(check(&[], &state), (vec![], vec![]));
        let memo: serde_json::Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
        assert!(memo["installed"].is_object() && memo["latest"].is_object());
        fs::write(&state, "[1, 2]").unwrap();
        assert_eq!(check(&[], &state), (vec![], vec![]));
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn the_version_is_asked_again_only_when_the_program_changed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ringo-stamp-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (bin, calls) = (dir.join("codex"), dir.join("calls"));
        let write = |version: &str| {
            fs::write(
                &bin,
                format!(
                    "#!/bin/sh\necho x >> '{}'\necho 'codex-cli {version}'\n",
                    calls.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        };
        let probes = || fs::read_to_string(&calls).map(|t| t.lines().count()).unwrap_or(0);
        let mut memo = load(&dir.join("none.json"));
        write("0.165.0");
        assert_eq!(version_of(&mut memo, "codex", &bin, &dir).as_deref(), Some("0.165.0"));
        assert_eq!(version_of(&mut memo, "codex", &bin, &dir).as_deref(), Some("0.165.0"));
        assert_eq!(probes(), 1, "an unchanged program is not asked again");
        std::thread::sleep(Duration::from_millis(20));
        write("0.166.0"); // installed over it: a new modification time
        assert_eq!(version_of(&mut memo, "codex", &bin, &dir).as_deref(), Some("0.166.0"));
        assert_eq!(probes(), 2);
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_stopped_update_and_a_failed_one_are_told_apart() {
        let dir = std::env::temp_dir().join(format!("ringo-bounded-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("out.log");
        assert_eq!(bounded(shell("echo hi"), &log, Duration::from_secs(5)), Some(true));
        assert_eq!(fs::read_to_string(&log).unwrap(), "hi\n");
        assert_eq!(bounded(shell("exit 3"), &log, Duration::from_secs(5)), Some(false));
        let start = Instant::now();
        assert_eq!(bounded(shell("sleep 5"), &log, Duration::from_millis(200)), None);
        assert!(start.elapsed() < Duration::from_secs(3));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn build_error_tail_extracts_compiler_error_or_last_line() {
        let dir = std::env::temp_dir().join(format!("ringo-err-tail-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("build.log");
        fs::write(
            &log,
            "Compiling ringo-cli\nerror[E0425]: cannot find value `x`\nhelp: try `y`\n",
        )
        .unwrap();
        assert_eq!(
            build_error_tail(&log).as_deref(),
            Some("error[E0425]: cannot find value `x`")
        );
        fs::write(&log, "line one\nlast useful line\n").unwrap();
        assert_eq!(build_error_tail(&log).as_deref(), Some("last useful line"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_token_goes_only_to_github_over_https_and_never_in_arguments() {
        // SAFETY: tests in this module that read these variables run in this one test
        unsafe { std::env::set_var("GITHUB_TOKEN", "ghp_secret\"x") };
        assert_eq!(
            token_for("https://github.com/o/r/releases/download/latest/manifest.json").as_deref(),
            Some("ghp_secret\"x")
        );
        assert!(token_for("https://api.github.com/repos/o/r").is_some());
        for url in [
            "http://github.com/o/r",
            "https://evil.example/github.com/",
            "https://github.com@evil.example/x",
            "https://github.com.evil.example/x",
            "https://github.com:8443/x",
            "file:///tmp/x",
        ] {
            assert_eq!(token_for(url), None, "{url}");
        }
        assert_eq!(
            curl_token_config("ghp_secret\"x\n"),
            "header = \"Authorization: Bearer ghp_secret\\\"x\"\n"
        );
        unsafe { std::env::remove_var("GITHUB_TOKEN") };
        assert_eq!(token_for("https://github.com/o/r"), None, "no token set");
        assert_eq!(
            fetch_url("http://127.0.0.1:9/manifest.json", 1, None),
            None,
            "plain http is never fetched"
        );
    }

    #[cfg(unix)]
    #[test]
    fn signature_verification_pins_the_workflow_ref_and_commit_and_fails_closed() {
        use std::os::unix::fs::PermissionsExt;
        let temp = Scratch::new(&std::env::temp_dir()).unwrap();
        let dir = &temp.0;
        let url = format!("file://{}", dir.display());
        let gh = dir.join("gh");
        let commit = "a".repeat(40);
        let raw = b"test manifest";
        let proof = dir.join(format!("manifest-{}.jsonl", sha256_hex(raw)));
        assert!(verify_manifest(&gh, &url, raw, &commit).is_err());
        fs::write(&proof, "fixture").unwrap();
        fs::write(&gh, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&gh, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(verify_manifest(&gh, &url, raw, &commit).is_err());
        fs::write(&gh, format!(r#"#!/bin/sh
test "$1 $2" = "attestation verify" && test "$(cat "$3")" = "test manifest" &&
test "$4" = "--bundle" && test "$(cat "$5")" = fixture &&
shift 5 && test "$*" = "--repo SkylerLK510/Ringo --signer-workflow SkylerLK510/Ringo/.github/workflows/release.yml --source-ref refs/heads/main --source-digest {commit} --deny-self-hosted-runners"
"#)).unwrap();
        verify_manifest(&gh, &url, raw, &commit).unwrap();
        assert!(verify_manifest(&gh, &url, b"changed", &commit).is_err());
    }

    #[test]
    fn verify_sha256_accepts_exact_match_and_rejects_tampering() {
        let data = b"ringo-release-binary-payload";
        let hash = sha256_hex(data);
        assert_eq!(hash.len(), 64);
        let file = std::env::temp_dir().join(format!("ringo-sha256-{}", ringo_cli::task::request_id()));
        fs::write(&file, data).unwrap();
        assert!(verify_file_sha256(&file, &hash));
        assert!(verify_file_sha256(&file, &hash.to_uppercase()));
        assert!(!verify_file_sha256(&file, "not-a-valid-sha256"));
        fs::write(&file, b"tampered").unwrap();
        assert!(!verify_file_sha256(&file, &hash));
        fs::remove_file(file).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn prebuilt_release_updater_verifies_sha256_extracts_and_installs_atomically() {
        let dir = std::env::temp_dir().join(format!("ringo-prebuilt-update-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (release_dir, payload_dir, install, exe) = (
            dir.join("rel"),
            dir.join("payload"),
            dir.join("install"),
            dir.join("bin/ringo"),
        );
        fs::create_dir_all(&release_dir).unwrap();
        fs::create_dir_all(&payload_dir).unwrap();
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"old-binary").unwrap();
        fs::write(payload_dir.join("ringo"), b"#!/bin/sh\necho new-prebuilt-ringo\n").unwrap();

        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .arg(&dir)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["remote", "add", "origin"])
                .arg(dir.join("missing-origin"))
                .status()
                .unwrap()
                .success()
        );
        fs::write(payload_dir.join("ringo.py"), "# runtime").unwrap();
        fs::create_dir(payload_dir.join("prompts")).unwrap();
        fs::create_dir(payload_dir.join("plans")).unwrap();
        fs::create_dir(payload_dir.join("local_worker")).unwrap();
        let target = "aarch64-apple-darwin";
        let asset_name = format!("ringo-{target}.tar.gz");
        let archive = release_dir.join(&asset_name);
        let package = |member: &str| {
            assert!(
                Command::new("tar")
                    .arg("-czf")
                    .arg(&archive)
                    .arg("-C")
                    .arg(&payload_dir)
                    .arg(member)
                    .status()
                    .unwrap()
                    .success(),
                "tar archive creation"
            );
            sha256_hex(&fs::read(&archive).unwrap())
        };
        let new_commit = "1c9c856786962e50417e9037cdc112c29b0d0f49";
        fs::write(payload_dir.join(".ringo-commit"), new_commit).unwrap();
        let write_manifest = |sha: &str| {
            let mut assets = HashMap::new();
            assets.insert(
                target.to_string(),
                ReleaseAsset {
                    name: asset_name.clone(),
                    sha256: sha.to_string(),
                    files: bundle_files(&payload_dir).unwrap(),
                },
            );
            let manifest = ReleaseManifest {
                tag: "latest".into(),
                commit: new_commit.into(),
                first_parents: vec!["a".repeat(40)],
                recent_changes: vec![],
                verified_history: false,
                assets,
            };
            fs::write(
                release_dir.join("manifest.json"),
                serde_json::to_vec(&manifest).unwrap(),
            )
            .unwrap();
        };
        let base_url = format!("file://{}", release_dir.display());

        // A verified archive still needs the matching runtime.
        write_manifest(&package("ringo"));
        let incomplete = update_to_release(
            "aaaaaaa",
            &dir,
            &install,
            &base_url,
            Some(target),
            OsStr::new("cargo"),
            true,
            None,
            fetch_release_manifest,
        );
        assert!(matches!(incomplete, Outcome::Failed(line) if line.contains("has no ringo.py")));
        assert!(checkout_git(&dir, &["remote", "get-url", "origin"]).is_some());
        assert_eq!(checkout_git(&payload_dir, &["remote", "get-url", "origin"]), None);

        // 1. Tampered / mismatched SHA-256 must be rejected before extraction.
        let good_sha = package(".");
        write_manifest(&"0".repeat(64));
        let Outcome::Failed(bad_line) = update_to_release(
            "aaaaaaa",
            &dir,
            &install,
            &base_url,
            Some(target),
            OsStr::new("cargo"),
            true,
            None,
            fetch_release_manifest,
        ) else {
            panic!("checksum not rejected")
        };
        assert!(bad_line.contains("SHA-256 checksum mismatch"), "{bad_line}");
        assert!(!install.join(new_commit).join("ringo").exists());

        // 2. Background check on a dev build (RINGO_HOME set) notifies without overwriting.
        write_manifest(&good_sha);
        let Outcome::Available(dev_line) = update_to_release(
            "aaaaaaa",
            &dir,
            &install,
            &base_url,
            Some(target),
            OsStr::new("cargo"),
            false,
            Some("RINGO_HOME is set"),
            fetch_release_manifest,
        ) else {
            panic!("not available")
        };
        assert!(dev_line.contains("run /update to switch to it"), "{dev_line}");

        // A packaged build on the published first-parent chain needs neither a clone nor Cargo.
        let previous = "a".repeat(40);
        let managed = install.join(&previous);
        fs::create_dir_all(&managed).unwrap();
        fs::write(managed.join(".ringo-commit"), format!("{previous}\n")).unwrap();
        let fast_install = dir.join("fast-install");
        let background = |yours| {
            update_to_release(
                &previous,
                &managed,
                &fast_install,
                &base_url,
                Some(target),
                OsStr::new("no-cargo"),
                false,
                yours,
                fetch_release_manifest,
            )
        };
        assert!(matches!(background(Some("RINGO_HOME is set")), Outcome::Available(_)));
        assert!(matches!(background(None), Outcome::Staged(line, _) if line.contains("1 new change")));
        assert!(!fast_install.join("update.log").exists());
        assert!(!fast_install.join("repo.git").exists());
        let published = fetch_release_manifest(&base_url).unwrap();
        let mut legacy = published.assets[target].clone();
        legacy.files.clear();
        let stage_legacy = || stage_prebuilt(&published, &legacy, &base_url, &fast_install, "");
        assert!(matches!(stage_legacy(), Outcome::Staged(..)));
        let held = archive.with_extension("held");
        fs::rename(&archive, &held).unwrap();
        assert!(matches!(stage_legacy(), Outcome::Staged(..)), "no second download");
        fs::write(fast_install.join(new_commit).join("ringo.py"), "changed").unwrap();
        assert!(matches!(stage_legacy(), Outcome::Failed(_)), "modified cache rejected");
        fs::rename(held, &archive).unwrap();
        let mut unsigned = published.clone();
        unsigned.verified_history = false;
        assert_eq!(unsigned.prebuilt_distance(&previous, &managed, Some(target)), None);
        assert_eq!(published.prebuilt_distance(&previous, &managed, None), None);
        assert_eq!(published.prebuilt_distance(&previous, &dir, Some(target)), None);
        fs::write(managed.join(".ringo-commit"), "b".repeat(40)).unwrap();
        assert_eq!(published.prebuilt_distance(&previous, &managed, Some(target)), None);
        assert_eq!(
            published.prebuilt_distance(&"b".repeat(40), &managed, Some(target)),
            None
        );

        // 3. Explicit /update downloads, verifies SHA-256, extracts, and stages the binary.
        let Outcome::Staged(ok_line, staged) = update_to_release(
            "aaaaaaa",
            &dir,
            &install,
            &base_url,
            Some(target),
            OsStr::new("cargo"),
            true,
            Some("RINGO_HOME is set"),
            |url| {
                let selected = wait_for_release(
                    url,
                    "aaaaaaa",
                    Some(&new_commit[..7]),
                    Duration::from_secs(1),
                    Duration::from_millis(10),
                )?;
                let mut next = selected.clone();
                next.commit = "b".repeat(40);
                fs::write(release_dir.join("manifest.json"), serde_json::to_vec(&next).unwrap()).unwrap();
                Ok(selected)
            },
        ) else {
            panic!("not staged")
        };
        assert!(
            ok_line.contains("1c9c856") && ok_line.contains("SHA-256 verified"),
            "{ok_line}"
        );
        assert_eq!(fs::read(&staged.path).unwrap(), b"#!/bin/sh\necho new-prebuilt-ringo\n");

        write_manifest(&good_sha);

        // Reject changes between staging and restart, even with a matching local receipt.
        let runtime = install.join(new_commit).join("ringo.py");
        fs::write(&runtime, "changed").unwrap();
        let refused = super::install(&exe, &staged);
        assert!(refused.is_err());
        assert_eq!(staged.restart_target(&exe, &refused), exe, "a changed copy never runs");
        assert_eq!(fs::read(&exe).unwrap(), b"old-binary");
        fs::write(&runtime, "# runtime").unwrap();
        let extra = install.join(new_commit).join("extra.py");
        fs::write(&extra, "unexpected").unwrap();
        assert!(super::install(&exe, &staged).is_err());
        fs::remove_file(&extra).unwrap();
        std::os::unix::fs::symlink(&runtime, &extra).unwrap();
        assert!(super::install(&exe, &staged).is_err());
        fs::remove_file(&extra).unwrap();

        // An install that cannot be written to leaves /restart the verified copy, not the old version again.
        let nowhere = dir.join("missing").join("ringo");
        let unwritten = super::install(&nowhere, &staged);
        assert!(unwritten.is_err());
        assert_eq!(staged.restart_target(&nowhere, &unwritten), staged.path);
        assert_eq!(staged.restart_target(&exe, &Ok(())), exe);

        // 4. Atomic install swaps the binary in place; subsequent check at same commit returns None.
        super::install(&exe, &staged).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"#!/bin/sh\necho new-prebuilt-ringo\n");
        assert_eq!(
            update_to_release(
                new_commit,
                &dir,
                &install,
                &base_url,
                Some(target),
                OsStr::new("cargo"),
                true,
                None,
                fetch_release_manifest,
            ),
            Outcome::Current
        );
        fs::write(&staged.path, "tampered").unwrap();
        let manifest = fetch_release_manifest(&base_url).unwrap();
        let asset = &manifest.assets[target];
        let receipt = install.join(new_commit).join(PREBUILT);
        let mut meta: serde_json::Value = serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
        meta["binary_sha256"] = sha256_hex(b"tampered").into();
        fs::write(&receipt, meta.to_string()).unwrap();
        assert!(!cached_prebuilt(&install.join(new_commit), asset));
        assert!(super::install(&exe, &staged).is_err());
        let start = std::sync::Barrier::new(2);
        let repair = || {
            start.wait();
            assert!(matches!(
                stage_prebuilt(&manifest, asset, &base_url, &install, ""),
                Outcome::Staged(_, path) if path == staged
            ));
            // looked at under the lock, as `install` does: the other one may be writing `.used` in there
            let _lock = ringo_cli::state_file::lock(&install.join(new_commit)).unwrap();
            assert!(cached_prebuilt(&install.join(new_commit), asset));
        };
        std::thread::scope(|scope| {
            scope.spawn(repair);
            scope.spawn(repair);
        });
        assert_eq!(fs::read(&staged.path).unwrap(), fs::read(&exe).unwrap());

        // 5. The release's own build, its runtime folder holding the binary alone (as Ringo before #126 staged it),
        // gets the runtime back in a background check, and says it is current: the binary is the same.
        let release_home = install.join(new_commit);
        for file in ["ringo.py", PREBUILT] {
            fs::remove_file(release_home.join(file)).unwrap();
        }
        for folder in ["prompts", "plans", "local_worker"] {
            fs::remove_dir_all(release_home.join(folder)).unwrap();
        }
        let check = |home: &Path| {
            update_to_release(
                new_commit,
                home,
                &install,
                &base_url,
                Some(target),
                OsStr::new("cargo"),
                false,
                None,
                fetch_release_manifest,
            )
        };
        assert_eq!(check(&release_home), Outcome::Current);
        assert!(cached_prebuilt(&release_home, asset), "runtime restored");
        // a folder that has a runtime (a version built from source has no PREBUILT) is left as it is
        fs::remove_file(release_home.join(PREBUILT)).unwrap();
        assert_eq!(check(&release_home), Outcome::Current);
        assert!(!release_home.join(PREBUILT).exists());

        // 6. A binary-only managed install dir whose target has no prebuilt asset in the manifest must fail
        // rather than silently claiming Current.
        fs::remove_file(release_home.join("ringo.py")).unwrap();
        let empty_assets_manifest = ReleaseManifest {
            tag: "latest".into(),
            commit: new_commit.into(),
            first_parents: vec![],
            recent_changes: vec![],
            verified_history: false,
            assets: HashMap::new(),
        };
        fs::write(
            release_dir.join("manifest.json"),
            serde_json::to_vec(&empty_assets_manifest).unwrap(),
        )
        .unwrap();
        let missing_asset = check(&release_home);
        assert!(
            matches!(
                missing_asset,
                Outcome::Failed(ref line)
                    if line.contains("runtime files are missing")
                        && line.contains(target)
                        && line.contains("install.sh")
            ),
            "{missing_asset:?}"
        );

        fs::remove_file(release_dir.join("manifest.json")).unwrap();
        assert!(matches!(
            update_to_release(
                new_commit,
                &dir,
                &install,
                &base_url,
                Some(target),
                OsStr::new("cargo"),
                true,
                None,
                fetch_release_manifest,
            ),
            Outcome::Failed(_)
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_release_native_handles_missing_and_null_active_pointer() {
        let dir = std::env::temp_dir().join(format!("ringo-rel-check-empty-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();

        // No active.json -> active: null, behind: false
        let res = check_release_native(&dir, repo_root).unwrap();
        assert_eq!(
            res,
            serde_json::json!({"active": serde_json::Value::Null, "behind": false})
        );

        // Explicit active: null -> active: null, behind: false
        fs::write(
            dir.join("active.json"),
            serde_json::json!({"version": 1, "active": serde_json::Value::Null, "previous": serde_json::Value::Null})
                .to_string(),
        )
        .unwrap();
        let res = check_release_native(&dir, repo_root).unwrap();
        assert_eq!(
            res,
            serde_json::json!({"active": serde_json::Value::Null, "behind": false})
        );

        // Invalid active.json -> error
        fs::write(
            dir.join("active.json"),
            r#"{"version": 2, "active": null, "previous": null}"#,
        )
        .unwrap();
        assert!(check_release_native(&dir, repo_root).is_err());

        fs::write(
            dir.join("active.json"),
            r#"{"version": 2, "version": 1, "active": null, "previous": null}"#,
        )
        .unwrap();
        assert!(
            check_release_native(&dir, repo_root)
                .unwrap_err()
                .contains("duplicate JSON key")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn check_release_native_matches_python_release_update_check() {
        let dir = std::env::temp_dir().join(format!("ringo-rel-check-parity-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let python = ringo_cli::python();

        // Build a real staged & active release bundle using Python's own src/releases.py
        let setup_script = r#"
import json
import sys
from pathlib import Path
repo = Path(sys.argv[1])
root = Path(sys.argv[2])
sys.path.insert(0, str(repo / "src"))
import releases
inv = releases.inventory(repo)
manifest = {
    "version": 1,
    "files": inv,
    "quality": {"passed": 10, "rate": 1.0, "small": 1e-05, "claim": "\x7f 🐈"},
    "default_review_sha256": inv["prompts/review.md"],
    "python_cache_tag": "cpython-314",
}
if sys.argv[3:] == ["deep"]:  # nested past the native parser's limit, which Python reads
    manifest["quality"]["deep"] = json.loads("[" * 200 + "]" * 200)
rid = releases.sha(manifest)
bundle = root / "bundles" / rid
bundle.mkdir(parents=True, exist_ok=True)
for rel in inv:
    dst = bundle / rel
    dst.parent.mkdir(parents=True, exist_ok=True)
    dst.write_bytes((repo / rel).read_bytes())
(bundle / "release.json").write_bytes(releases.canonical(manifest))
(root / "active.json").write_bytes(releases.canonical({
    "version": 1,
    "active": {"release": rid, "approval": "a" * 64},
    "previous": None,
}))
print(rid)
"#;
        let out = Command::new(&python)
            .args(["-c", setup_script])
            .arg(repo_root)
            .arg(&dir)
            .output()
            .expect("python setup");
        assert!(
            out.status.success(),
            "setup failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let rid = String::from_utf8_lossy(&out.stdout).trim().to_string();
        assert_eq!(rid.len(), 64);

        // 1. Up-to-date: exact JSON parity with `ringo.py release --state <dir> update --check`
        let py_out = Command::new(&python)
            .arg(repo_root.join("ringo.py"))
            .args(["release", "--state"])
            .arg(&dir)
            .args(["update", "--check"])
            .output()
            .expect("python check");
        assert!(
            py_out.status.success(),
            "py check failed: {}",
            String::from_utf8_lossy(&py_out.stderr)
        );
        let py_json: serde_json::Value = serde_json::from_slice(&py_out.stdout).unwrap();
        let rs_json = check_release_native(&dir, repo_root).unwrap();
        assert_eq!(rs_json, py_json);
        assert_eq!(rs_json, serde_json::json!({"active": rid, "behind": false}));

        let state_link = dir.join("state_link");
        std::os::unix::fs::symlink(&dir, &state_link).unwrap();
        for path in [&state_link, &state_link.join(""), &state_link.join(".")] {
            assert_eq!(
                check_release_native(path, repo_root).unwrap_err(),
                "release state cannot be a symlink",
                "path: {path:?}"
            );
        }
        fs::remove_file(&state_link).unwrap();

        // 2. Behind: copy source into temp dir and modify ringo.py -> exact parity (`behind: true`)
        let src_copy = dir.join("src_copy");
        for rel in RELEASE_RUNTIME {
            let dst = src_copy.join(rel);
            fs::create_dir_all(dst.parent().unwrap()).unwrap();
            fs::copy(repo_root.join(rel), &dst).unwrap();
        }
        for sub in ["prompts", "plans"] {
            let dst_dir = src_copy.join(sub);
            fs::create_dir_all(&dst_dir).unwrap();
            for entry in fs::read_dir(repo_root.join(sub)).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_file() {
                    fs::copy(entry.path(), dst_dir.join(entry.file_name())).unwrap();
                }
            }
        }
        let mut modified = fs::read_to_string(src_copy.join("ringo.py")).unwrap();
        modified.push_str("\n# modified for parity test\n");
        fs::write(src_copy.join("ringo.py"), modified).unwrap();
        let py_behind = Command::new(&python)
            .arg(src_copy.join("ringo.py"))
            .args(["release", "--state"])
            .arg(&dir)
            .args(["update", "--check"])
            .output()
            .expect("python behind check");
        assert!(py_behind.status.success());
        let py_behind_json: serde_json::Value = serde_json::from_slice(&py_behind.stdout).unwrap();
        let rs_behind_json = check_release_native(&dir, &src_copy).unwrap();
        assert_eq!(rs_behind_json, py_behind_json);
        assert_eq!(rs_behind_json, serde_json::json!({"active": rid, "behind": true}));

        // 3. Tampered bundle file -> both Rust and Python reject
        let bundle_ringo = dir.join("bundles").join(&rid).join("ringo.py");
        let orig_bytes = fs::read(&bundle_ringo).unwrap();
        fs::write(&bundle_ringo, b"# tampered").unwrap();
        assert!(check_release_native(&dir, repo_root).is_err());
        let py_tampered = Command::new(&python)
            .arg(repo_root.join("ringo.py"))
            .args(["release", "--state"])
            .arg(&dir)
            .args(["update", "--check"])
            .output()
            .unwrap();
        assert!(!py_tampered.status.success());
        fs::write(&bundle_ringo, orig_bytes).unwrap();

        // 4. Symlink in bundle -> rejected
        let link_path = dir.join("bundles").join(&rid).join("evil_link");
        std::os::unix::fs::symlink(repo_root.join("ringo.py"), &link_path).unwrap();
        assert!(check_release_native(&dir, repo_root).is_err());
        let _ = fs::remove_file(&link_path);

        // 5. A release the native check refuses and Python accepts: the shell's check gives Python's answer
        let deep = dir.join("deep");
        let out = Command::new(&python)
            .args(["-c", setup_script])
            .arg(repo_root)
            .arg(&deep)
            .arg("deep")
            .output()
            .expect("python setup");
        assert!(
            out.status.success(),
            "setup failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let deep_rid = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let python_check = || {
            let out = Command::new(&python)
                .arg(repo_root.join("ringo.py"))
                .args(["release", "--state"])
                .arg(&deep)
                .args(["update", "--check"])
                .output()
                .map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err(String::from_utf8_lossy(&out.stderr).into_owned());
            }
            serde_json::from_slice::<serde_json::Value>(&out.stdout).map_err(|e| e.to_string())
        };
        assert!(check_release_native(&deep, repo_root).is_err());
        assert_eq!(
            python_check(),
            Ok(serde_json::json!({"active": deep_rid, "behind": false}))
        );
        assert_eq!(quick_release_check(&deep, repo_root, python_check), python_check());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_opening_release_check_falls_back_to_python_when_the_native_check_fails() {
        let dir = std::env::temp_dir().join(format!("ringo-rel-check-fallback-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let python_said = serde_json::json!({"active": "a".repeat(64), "behind": true});

        // A pointer the native check refuses (a duplicate key): Python's answer, or Python's reason, stands.
        fs::write(
            dir.join("active.json"),
            r#"{"version": 1, "version": 1, "active": null, "previous": null}"#,
        )
        .unwrap();
        assert!(check_release_native(&dir, repo_root).is_err());
        assert_eq!(
            quick_release_check(&dir, repo_root, || Ok(python_said.clone())),
            Ok(python_said.clone())
        );
        assert_eq!(
            quick_release_check(&dir, repo_root, || Err("python refused it".into())),
            Err("python refused it".to_string())
        );

        // The native check answers: Python runs only where there is no native check.
        fs::remove_file(dir.join("active.json")).unwrap();
        let ran = std::cell::Cell::new(false);
        let answer = quick_release_check(&dir, repo_root, || {
            ran.set(true);
            Ok(python_said.clone())
        })
        .unwrap();
        assert_eq!(ran.get(), !cfg!(unix));
        if cfg!(unix) {
            assert_eq!(
                answer,
                serde_json::json!({"active": serde_json::Value::Null, "behind": false})
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pipelines_status_says_when_the_release_check_failed() {
        assert_eq!(
            pipelines_status(String::new(), None),
            "  pipelines  up to date with this Ringo"
        );
        assert_eq!(
            pipelines_status("  the pipelines run an older release".into(), None),
            "  the pipelines run an older release"
        );
        assert_eq!(
            pipelines_status(String::new(), Some("bundle file was changed".into())),
            "  pipelines  not checked: bundle file was changed"
        );
    }

    #[test]
    fn cli_staged_line_strips_tui_restart_suffix() {
        assert_eq!(
            cli_staged_line("  Ringo updated to 1170c7a (prebuilt, SHA-256 verified) · /restart to apply"),
            "  Ringo updated to 1170c7a (prebuilt, SHA-256 verified)"
        );
        assert_eq!(cli_staged_line("  plain line"), "  plain line");
    }

    #[cfg(unix)]
    #[test]
    fn shadowed_binaries_detects_earlier_ringo_on_path() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ringo-shadow-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (first, second) = (dir.join("first"), dir.join("second"));
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        let (bin1, bin2) = (first.join("ringo"), second.join("ringo"));
        for b in [&bin1, &bin2] {
            fs::write(b, "#!/bin/sh\necho hi\n").unwrap();
            fs::set_permissions(b, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path_env = std::env::join_paths([&first, &second]).unwrap();
        assert_eq!(shadowed_binaries(&bin2, Some(&path_env)), vec![bin1.clone()]);
        assert!(shadowed_binaries(&bin1, Some(&path_env)).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wait_for_release_polls_until_target_commit_publishes() {
        let dir = std::env::temp_dir().join(format!("ringo-wait-rel-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let old_sha = "a".repeat(40);
        let new_sha = "b".repeat(40);
        let manifest_path = dir.join("manifest.json");
        fs::write(
            &manifest_path,
            serde_json::json!({"tag": "latest", "commit": old_sha, "assets": {}}).to_string(),
        )
        .unwrap();
        let writer_path = manifest_path.clone();
        let writer_sha = new_sha.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            let tmp = writer_path.with_extension("tmp");
            fs::write(
                &tmp,
                serde_json::json!({"tag": "latest", "commit": writer_sha, "assets": {}}).to_string(),
            )
            .unwrap();
            fs::rename(&tmp, &writer_path).unwrap();
        });
        let base_url = format!("file://{}", dir.display());
        let got = wait_for_release(
            &base_url,
            &old_sha,
            Some(&new_sha[..7]),
            Duration::from_secs(3),
            Duration::from_millis(20),
        )
        .unwrap();
        handle.join().unwrap();
        assert_eq!(got.commit, new_sha);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_removes_old_versions_sibling_locks_and_stale_temp_entries() {
        let dir = std::env::temp_dir().join(format!(
            "ringo-prune-test-{}-{}",
            std::process::id(),
            ringo_cli::task::request_id()
        ));
        fs::create_dir_all(&dir).unwrap();

        // Create 6 fake unpacked commit dirs with distinct mtimes + sibling .lock files;
        // the oldest dir holds an active lock and must be spared.
        let held_old_sha = "0".repeat(40);
        let held_old_dir = dir.join(&held_old_sha);
        fs::create_dir_all(&held_old_dir).unwrap();
        let _held_old_lock = ringo_cli::state_file::lock(&held_old_dir).unwrap();
        std::thread::sleep(Duration::from_millis(20));

        let shas: Vec<String> = ['1', '2', '3', '4', '5']
            .iter()
            .map(|c| c.to_string().repeat(40))
            .collect();
        for (idx, sha) in shas.iter().enumerate() {
            let vdir = dir.join(sha);
            fs::create_dir_all(&vdir).unwrap();
            fs::write(lock_sibling(&vdir), b"").unwrap();
            // Sleep briefly so filesystem mtimes are strictly ordered (oldest = 111..., newest = 555...).
            if idx < shas.len() - 1 {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        // Orphaned commit lock (no matching dir), actively locked orphan, unrelated .old- dir, and stale unpack / .old leftovers.
        let orphan_sha = "a".repeat(40);
        let orphan_lock = dir.join(format!("{orphan_sha}.lock"));
        fs::write(&orphan_lock, b"").unwrap();
        let held_orphan_sha = "c".repeat(40);
        let held_orphan_lock_path = dir.join(format!("{held_orphan_sha}.lock"));
        let _held_orphan_lock = ringo_cli::state_file::lock(&dir.join(&held_orphan_sha)).unwrap();
        let unrelated_old = dir.join("notes.old-backup");
        fs::create_dir_all(&unrelated_old).unwrap();
        let stale_unpack = dir.join("unpack-deadbee-123");
        fs::create_dir_all(&stale_unpack).unwrap();
        let stale_old = dir.join(format!("{}.old-456", "b".repeat(40)));
        fs::create_dir_all(&stale_old).unwrap();

        // With a high max_orphan_age (BUILD_LIMIT), the 2 oldest unlocked versions and their sibling locks are pruned,
        // while the locked version, brand-new orphan locks, unrelated dirs, and fresh temp dirs are spared.
        prune_with_orphan_age(None, &dir, BUILD_LIMIT);
        assert!(held_old_dir.exists(), "locked old version must remain");
        assert!(
            lock_sibling(&held_old_dir).exists(),
            "locked old version's lock must remain"
        );
        assert!(!dir.join(&shas[0]).exists(), "oldest version should be pruned");
        assert!(
            !lock_sibling(&dir.join(&shas[0])).exists(),
            "pruned version's lock should be removed"
        );
        assert!(!dir.join(&shas[1]).exists(), "second oldest version should be pruned");
        assert!(
            !lock_sibling(&dir.join(&shas[1])).exists(),
            "second pruned version's lock should be removed"
        );
        for kept in &shas[2..] {
            assert!(dir.join(kept).exists(), "3 newest versions must remain");
            assert!(
                lock_sibling(&dir.join(kept)).exists(),
                "kept version's lock must remain"
            );
        }
        assert!(orphan_lock.exists(), "fresh orphan lock should wait until BUILD_LIMIT");
        assert!(stale_unpack.exists(), "fresh unpack dir should wait until BUILD_LIMIT");
        assert!(stale_old.exists(), "fresh .old dir should wait until BUILD_LIMIT");
        assert!(unrelated_old.exists(), "unrelated .old dir must remain");

        // Once past max_orphan_age, unlocked orphaned commit locks and temp leftovers are swept cleanly,
        // while actively locked files and unrelated dirs remain untouched.
        prune_with_orphan_age(None, &dir, Duration::ZERO);
        assert!(!orphan_lock.exists(), "aged orphan lock should be swept");
        assert!(held_orphan_lock_path.exists(), "held orphan lock must remain");
        assert!(unrelated_old.exists(), "unrelated .old dir must remain");
        assert!(!stale_unpack.exists(), "aged unpack dir should be swept");
        assert!(!stale_old.exists(), "aged .old dir should be swept");
        assert!(held_old_dir.exists(), "locked old version must still remain");
        assert!(
            lock_sibling(&held_old_dir).exists(),
            "locked old version's lock must still remain"
        );
        for kept in &shas[2..] {
            assert!(dir.join(kept).exists(), "kept versions must still remain");
            assert!(
                lock_sibling(&dir.join(kept)).exists(),
                "kept version locks must still remain"
            );
        }
        drop(_held_orphan_lock);
        drop(_held_old_lock);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetch_version_rejects_non_https_urls() {
        assert_eq!(fetch_version("http://example.com/version.json"), None);
        assert_eq!(fetch_version("file:///etc/passwd"), None);
    }
}
