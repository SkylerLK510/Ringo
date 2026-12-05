//! Engine updates. When the shell opens, a background check says which set-up agents changed version since the last
//! session and (each feed at most once a day) which have a newer release out. `/update` runs the update for you in
//! this terminal; with `/update auto on` the shell runs package-manager updates (Homebrew, npm, `claude update`) by
//! itself when it opens. No model call is made. RINGO_NO_UPDATE_CHECK=1 turns the release lookup off.
//!
//! Ringo updates itself too (`update_ringo`): the newest `main` is built in the background and put where this
//! binary is, and the shell says `/restart` applies it.

use ringo_cli::Agent;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DAY_S: u64 = 24 * 3600;

/// An update Ringo can run: the agent, the shell command, and whether it is a package-manager update (the only
/// kind run unattended; an installer script waits for `/update`).
#[derive(Clone, Debug, PartialEq)]
pub struct Update {
    pub agent: Agent,
    pub command: String,
    pub unattended: bool,
    /// The version installed when the check ran.
    pub have: String,
}

/// The first x.y.z in a line such as `codex-cli 0.165.0` or `2.1.314 (Claude Code)`.
fn version(text: &str) -> Option<String> {
    regex::Regex::new(r"\d+\.\d+\.\d+").ok()?.find(text).map(|m| m.as_str().to_string())
}

fn newer(latest: &str, installed: &str) -> bool {
    let parts = |v: &str| v.split('.').map(|n| n.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    parts(latest) > parts(installed)
}

fn runnable(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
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
    let brew = |dir: &str| real.split(dir).nth(1).and_then(|rest| rest.split('/').next())
        .filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || "-_.@+".contains(c)))
        .map(str::to_string);
    let npm_feed = format!("https://registry.npmjs.org/{package}/latest");
    let (feed, command, unattended) = if let Some(cask) = brew("/Caskroom/") {
        (format!("https://formulae.brew.sh/api/cask/{cask}.json"), format!("brew upgrade --cask {cask}"), true)
    } else if let Some(formula) = brew("/Cellar/") {
        (format!("https://formulae.brew.sh/api/formula/{formula}.json"), format!("brew upgrade {formula}"), true)
    } else if real.contains("/node_modules/") || real.ends_with(".cmd") {
        (npm_feed, format!("npm install -g {package}@latest"), true) // a .cmd is npm's Windows shim
    } else if let Some(own) = &spec.self_update {
        (npm_feed, own.clone(), true)
    } else {
        (npm_feed, spec.installer.clone()?, false)
    };
    Some((feed, Update { agent, command, unattended, have: String::new() }))
}

/// Runs `cmd` with stdin closed and its output in `log`; kills it past `limit`. Returns whether it exited 0.
// ceiling: kills the direct child only; a package manager's own children can outlive a timeout.
fn bounded(mut cmd: Command, log: &Path, limit: Duration) -> Option<bool> {
    // A fresh file, never one already there: create_new does not follow a planted symlink.
    let _ = fs::remove_file(log);
    let out = fs::OpenOptions::new().write(true).create_new(true).open(log).ok()?;
    let mut child = cmd.stdin(Stdio::null()).stdout(out.try_clone().ok()?).stderr(out).spawn().ok()?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().ok()? {
            return Some(status.success());
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn fetch_version(url: &str) -> Option<String> {
    let out = Command::new("curl").args(["-fsSL", "-m", "5", url]).stdin(Stdio::null()).stderr(Stdio::null())
        .output().ok().filter(|o| o.status.success())?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    v.get("version").or_else(|| v.get("versions")?.get("stable"))?.as_str().and_then(version)
}

/// `PROGRAM --version`, given 10 seconds: an agent that hangs is stopped and skipped, not waited on.
fn installed_version(path: &Path) -> Option<String> {
    let log = ringo_cli::state_root().join(format!("version-probe-{}-{:?}.txt", std::process::id(),
                                                    std::thread::current().id()));
    let mut cmd = Command::new(path);
    cmd.arg("--version");
    let ok = bounded(cmd, &log, Duration::from_secs(10)).is_some();
    let text = fs::read_to_string(&log).unwrap_or_default();
    let _ = fs::remove_file(&log);
    version(&text).filter(|_| ok)
}

fn now_s() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn load(state: &Path) -> serde_json::Value {
    let mut memo: serde_json::Value = fs::read(state).ok().and_then(|b| serde_json::from_slice(&b).ok())
        .filter(serde_json::Value::is_object).unwrap_or_else(|| serde_json::json!({}));
    for key in ["installed", "latest", "stamp"] {
        if !memo[key].is_object() {
            memo[key] = serde_json::json!({}); // a damaged file starts over instead of failing
        }
    }
    memo
}

/// Written whole and renamed into place, so two shells opening at once cannot leave half a file.
fn save(state: &Path, memo: &serde_json::Value) {
    let tmp = state.with_extension(format!("tmp{}", std::process::id()));
    if serde_json::to_vec_pretty(memo).ok().is_some_and(|text| fs::write(&tmp, text).is_ok()) {
        let _ = fs::rename(&tmp, state);
    }
}

/// The program's version, from `--version` only when the program changed since the last check: a new path
/// (Homebrew and Claude keep each version in a folder of its own) or a new modification time (an install over it).
/// Otherwise the last answer in `memo` stands, and no process starts.
fn version_of(memo: &mut serde_json::Value, name: &str, path: &Path) -> Option<String> {
    let stamp = fs::metadata(path).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|t| format!("{}\t{}", path.display(), t.as_nanos()));
    let known = memo["installed"][name].as_str().filter(|_| stamp.is_some() && memo["stamp"][name].as_str() == stamp.as_deref());
    let have = known.map(str::to_string).or_else(|| installed_version(path))?;
    memo["stamp"][name] = stamp.into();
    memo["installed"][name] = have.clone().into();
    Some(have)
}

/// Installed version of `agent` on PATH, or None if not installed or `--version` did not answer.
pub fn agent_version(agent: Agent) -> Option<String> {
    locate(&agent.spec().program).and_then(|p| installed_version(&p))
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
    let now = now_s();
    let mut memo = load(state);
    let releases = std::env::var_os("RINGO_NO_UPDATE_CHECK").is_none();
    let (mut lines, mut pending) = (Vec::new(), Vec::new());
    for &agent in agents {
        let name = agent.name();
        let Some(path) = locate(&agent.spec().program) else { continue };
        let before = memo["installed"][name].as_str().map(str::to_string);
        let Some(have) = version_of(&mut memo, name, &path) else { continue };
        if let Some(before) = before.filter(|b| *b != have) {
            lines.push(format!("  {name} changed {before} -> {have} since the last session; answers and token use \
                                can change with it"));
        }
        let Some((feed, update)) = source(agent, &path).filter(|_| releases) else { continue };
        if force || memo["latest"][&feed]["checked"].as_u64().is_none_or(|t| now.saturating_sub(t) >= DAY_S) {
            match fetch_version(&feed) {
                Some(out) => memo["latest"][&feed] = serde_json::json!({"version": out, "checked": now}),
                None => continue, // offline or the feed moved: say nothing, ask this feed again next time
            }
        }
        if let Some(out) = memo["latest"][&feed]["version"].as_str().filter(|out| newer(out, &have)) {
            lines.push(format!("  {name} {out} is out (you have {have}); /update installs it ({})", update.command));
            pending.push(Update { have: have.clone(), ..update });
        }
    }
    save(state, &memo);
    (lines, pending)
}

/// Detailed per-agent update status for `/update status` and `ringo update --check`.
pub fn agent_statuses(agents: &[Agent], state: &Path, force: bool) -> Vec<AgentUpdateStatus> {
    let now = now_s();
    let mut memo = load(state);
    let releases = std::env::var_os("RINGO_NO_UPDATE_CHECK").is_none();
    let mut out = Vec::new();
    for &agent in agents {
        let name = agent.name().to_string();
        let Some(path) = locate(&agent.spec().program) else {
            out.push(AgentUpdateStatus {
                name, installed: false, path: None, current: None, latest: None,
                update_available: false, method: "not installed".into(), command: None,
            });
            continue;
        };
        let current = version_of(&mut memo, &name, &path);
        let method = install_method(agent, &path).to_string();
        let (mut latest, mut command) = (None, None);
        if let Some((feed, update)) = source(agent, &path) {
            command = Some(update.command);
            if releases && (force || memo["latest"][&feed]["checked"].as_u64().is_none_or(|t| now.saturating_sub(t) >= DAY_S)) {
                if let Some(v) = fetch_version(&feed) {
                    memo["latest"][&feed] = serde_json::json!({"version": v, "checked": now});
                }
            }
            latest = memo["latest"][&feed]["version"].as_str().map(str::to_string);
        }
        let update_available = match (&latest, &current) {
            (Some(l), Some(c)) => newer(l, c),
            _ => false,
        };
        out.push(AgentUpdateStatus {
            name, installed: true, path: Some(path.display().to_string()), current, latest,
            update_available, method, command,
        });
    }
    save(state, &memo);
    out
}

fn shell(command: &str) -> Command {
    let mut cmd = Command::new(if cfg!(windows) { "cmd" } else { "sh" });
    cmd.args([if cfg!(windows) { "/C" } else { "-c" }, command]);
    cmd
}

/// What an agent reports after its update ran, and whether it is now newer than when the check ran.
fn after(update: &Update, ran: Option<bool>, log: Option<&Path>) -> (String, bool) {
    let name = update.agent.name();
    let now = locate(&update.agent.spec().program).and_then(|p| installed_version(&p));
    let output = log.map_or("its output is above the shell".into(), |l| format!("its output is in {}", l.display()));
    let line = match (ran, &now) {
        (Some(true), Some(v)) if newer(v, &update.have) => format!("  {name} updated: {} -> {v}", update.have),
        (Some(true), Some(v)) => format!("  {name}: `{}` ran, but {name} is still {v} (the release may not have \
                                          reached that installer yet)", update.command),
        (Some(false), _) => format!("  {name}: `{}` failed; {output}", update.command),
        (None, _) => format!("  {name}: `{}` was stopped after 10 minutes; {output}", update.command),
        (Some(true), None) => {
            format!("  {name}: `{}` finished, but `{name} --version` no longer answers", update.command)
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
        if !update.unattended {
            left.push(update);
            continue;
        }
        let log = state.with_file_name(format!("engine-update-{}.log", update.agent.name()));
        let (line, done) = after(&update, bounded(shell(&update.command), &log, Duration::from_secs(600)), Some(&log));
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
    cmd.arg("-C").arg(dir).env("GIT_TERMINAL_PROMPT", "0").stdin(Stdio::null());
    if std::env::var_os("GIT_SSH_COMMAND").is_none() {
        cmd.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }
    cmd
}

/// A local git question's answer, or None when git says no.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = git_cmd(dir).args(args).stderr(Stdio::null()).output().ok().filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

const DEFAULT_RELEASE_REPO: &str = "SkylerLK510/Ringo";

/// Prebuilt GitHub Release manifest published by `.github/workflows/release.yml`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct ReleaseManifest {
    pub tag: String,
    pub commit: String,
    pub assets: HashMap<String, ReleaseAsset>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub sha256: String,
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
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Cryptographic verification of downloaded release bytes against an expected 64-char hex SHA-256.
pub fn verify_sha256(bytes: &[u8], expected_hex: &str) -> bool {
    let expected = expected_hex.trim();
    expected.len() == 64
        && expected.bytes().all(|b| b.is_ascii_hexdigit())
        && sha256_hex(bytes).eq_ignore_ascii_case(expected)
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
        return Ok(format!("https://github.com/{}/releases/download/latest", release_repo()));
    };
    let url = url.trim().trim_end_matches('/').to_string();
    if url.starts_with("https://") || url.starts_with("file://") {
        Ok(url)
    } else {
        Err(format!("RINGO_RELEASE_URL must start with https:// or file:// (it is {url})"))
    }
}

/// The GitHub token for `url`, only when it is GitHub's own over HTTPS: a token is never sent to a host
/// RINGO_RELEASE_URL names. curl does not carry a header given this way on to a redirect's other host (GitHub
/// serves the release files from one), so the token stays with GitHub.
fn token_for(url: &str) -> Option<String> {
    let authority = url.strip_prefix("https://")?.split(['/', '?', '#']).next()?.to_ascii_lowercase();
    if !matches!(authority.as_str(), "github.com" | "api.github.com") {
        return None;
    }
    std::env::var("GITHUB_TOKEN").ok().or_else(|| std::env::var("GH_TOKEN").ok()).filter(|t| !t.trim().is_empty())
}

/// curl's configuration for a token, given on its standard input so the token is in no program's arguments
/// (which other users of the computer can list).
fn curl_token_config(token: &str) -> String {
    let quoted: String = token.trim().chars().filter(|c| !c.is_control()).flat_map(|c| match c {
        '"' | '\\' => vec!['\\', c],
        c => vec![c],
    }).collect();
    format!("header = \"Authorization: Bearer {quoted}\"\n")
}

/// Reads raw bytes from a `file://` URL (for hermetic offline tests) or an HTTPS URL via `curl`, which is held to
/// HTTPS through every redirect.
fn fetch_url_bytes(url: &str, timeout_secs: u64) -> Option<Vec<u8>> {
    if let Some(path) = url.strip_prefix("file://") {
        return fs::read(path).ok();
    }
    if !url.starts_with("https://") {
        return None;
    }
    let mut cmd = Command::new("curl");
    cmd.args(["-fsSL", "--proto", "=https", "--proto-redir", "=https", "-m", &timeout_secs.to_string()]);
    let token = token_for(url);
    if token.is_some() {
        cmd.args(["--config", "-"]);
    }
    let mut child = cmd.arg(url).stdin(if token.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    if let (Some(token), Some(mut stdin)) = (token, child.stdin.take()) {
        use std::io::Write;
        let _ = stdin.write_all(curl_token_config(&token).as_bytes()); // dropped here: curl reads to its end
    }
    let out = child.wait_with_output().ok()?;
    out.status.success().then_some(out.stdout)
}

fn fetch_release_manifest(base_url: &str) -> Option<ReleaseManifest> {
    if let Some(bytes) = fetch_url_bytes(&format!("{base_url}/manifest.json"), 10) {
        if let Ok(m) = serde_json::from_slice::<ReleaseManifest>(&bytes) {
            return Some(m);
        }
    }
    if base_url.starts_with("https://github.com/") {
        let out = Command::new("gh")
            .args(["release", "download", "latest", "-R", &release_repo(), "-p", "manifest.json", "-O", "-"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if out.status.success() {
            return serde_json::from_slice::<ReleaseManifest>(&out.stdout).ok();
        }
    }
    None
}

fn fetch_release_asset(base_url: &str, asset_name: &str, dest: &Path) -> Result<Vec<u8>, String> {
    if let Some(bytes) = fetch_url_bytes(&format!("{base_url}/{asset_name}"), 120) {
        fs::write(dest, &bytes).map_err(|e| format!("{}: {e}", dest.display()))?;
        return Ok(bytes);
    }
    if base_url.starts_with("https://github.com/") {
        if let Some(parent) = dest.parent() {
            let ok = Command::new("gh")
                .args(["release", "download", "latest", "-R", &release_repo(), "-p", asset_name, "-D"])
                .arg(parent)
                .arg("--clobber")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if ok {
                let downloaded = parent.join(asset_name);
                if downloaded != dest {
                    let _ = fs::rename(&downloaded, dest);
                }
                if let Ok(bytes) = fs::read(dest) {
                    return Ok(bytes);
                }
            }
        }
    }
    Err(format!("could not download {asset_name} from {base_url}"))
}

/// Downloads, SHA-256 verifies, and stages the prebuilt Ringo binary from GitHub Releases.
/// Returns `None` when already up to date, offline, or when no prebuilt asset exists for `target`
/// (allowing the caller to fall back cleanly to source-based updates).
fn update_from_release(
    commit: &str,
    home: &Path,
    install: &Path,
    base_url: &str,
    target: &str,
    explicit: bool,
    yours: Option<&str>,
) -> Option<(String, PathBuf)> {
    let manifest = fetch_release_manifest(base_url)?;
    let asset = manifest.assets.get(target)?;
    if manifest.commit.is_empty() {
        return None;
    }
    let head = git(home, &["rev-parse", "HEAD"]);
    let effective_commit = if commit.is_empty() { head.as_deref().unwrap_or("") } else { commit };
    if !effective_commit.is_empty() && manifest.commit == effective_commit {
        return None; // already running this exact release commit
    }
    let short = &manifest.commit[..manifest.commit.len().min(7)];
    if !explicit {
        let changed = git(home, &["status", "--porcelain", "--untracked-files=no"]).is_some_and(|s| !s.is_empty());
        let dev_reason = yours.or_else(|| {
            if commit.is_empty() {
                Some("built with local changes")
            } else if head.as_deref().is_some_and(|h| h != commit) {
                Some("checkout moved on since build")
            } else if changed {
                Some("checkout has local changes")
            } else {
                None
            }
        });
        if let Some(why) = dev_reason {
            return Some((
                format!("  Ringo {short} is out (prebuilt binary available). Run /update to install it ({why})"),
                PathBuf::new(),
            ));
        }
    }
    let dir = install.join(&manifest.commit);
    let bin_name = if cfg!(windows) { "ringo.exe" } else { "ringo" };
    let bin = dir.join(bin_name);
    if bin.is_file() {
        return Some((
            format!("  Ringo updated to {short} (prebuilt binary, SHA-256 verified) · /restart to apply"),
            bin,
        ));
    }
    fs::create_dir_all(&dir).ok()?;
    let archive = dir.join(format!("{}.{}.part", asset.name, std::process::id()));
    let bytes = match fetch_release_asset(base_url, &asset.name, &archive) {
        Ok(b) => b,
        Err(why) => {
            let _ = fs::remove_file(&archive);
            return Some((format!("  Ringo {short} is out, but download failed: {why}"), PathBuf::new()));
        }
    };
    if !verify_sha256(&bytes, &asset.sha256) {
        let _ = fs::remove_file(&archive);
        return Some((
            format!("  Ringo {short} update rejected: SHA-256 checksum mismatch for {}", asset.name),
            PathBuf::new(),
        ));
    }
    let unpack = dir.join(format!("unpack-{}", std::process::id()));
    let _ = fs::remove_dir_all(&unpack);
    if fs::create_dir_all(&unpack).is_err() {
        let _ = fs::remove_file(&archive);
        return None;
    }
    let mut tar = Command::new("tar");
    if asset.name.ends_with(".tar.gz") || asset.name.ends_with(".tgz") {
        tar.args(["-xzf"]);
    } else {
        tar.args(["-xf"]);
    }
    let extracted = tar.arg(&archive).arg("-C").arg(&unpack).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .status().is_ok_and(|s| s.success());
    let _ = fs::remove_file(&archive);
    let staged_src = unpack.join(bin_name);
    if !extracted || !staged_src.is_file() {
        let _ = fs::remove_dir_all(&unpack);
        return Some((format!("  Ringo {short} is out, but archive {} could not be extracted", asset.name), PathBuf::new()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&staged_src, fs::Permissions::from_mode(0o755));
    }
    let part = bin.with_extension(format!("part{}", std::process::id()));
    let moved = fs::rename(&staged_src, &part).or_else(|_| fs::copy(&staged_src, &part).map(|_| ()));
    let _ = fs::remove_dir_all(&unpack);
    if moved.and_then(|_| fs::rename(&part, &bin)).is_err() {
        let _ = fs::remove_file(&part);
        return Some((format!("  Ringo {short} is out, but the binary could not be staged in {}", dir.display()), PathBuf::new()));
    }
    Some((
        format!("  Ringo updated to {short} (prebuilt binary, SHA-256 verified) · /restart to apply"),
        bin,
    ))
}

/// Ringo's own background update: prefers checksum-verified prebuilt GitHub Release binaries (instant, zero
/// Rust toolchain required) and falls back to building `main` in an isolated worktree. Background checks never
/// silently overwrite a local dev/branch build; use `update_ringo_explicit` (via `/update` or `ringo update`)
/// to explicitly switch any build to latest `main`.
pub fn update_ringo(exe: &Path) -> Option<(String, PathBuf)> {
    update_ringo_mode(exe, false)
}

/// Explicit Ringo self-update invoked by `/update` or `ringo update`: downloads and verifies the latest prebuilt
/// GitHub Release binary (falling back to an isolated worktree build if no prebuilt asset exists yet), even if
/// the current binary came from a feature branch or dirty checkout.
pub fn update_ringo_explicit(exe: &Path) -> Option<(String, PathBuf)> {
    update_ringo_mode(exe, true)
}

fn update_ringo_mode(exe: &Path, explicit: bool) -> Option<(String, PathBuf)> {
    let (home, install) = (ringo_cli::ringo_home(), ringo_cli::state_root().join("install"));
    if home.starts_with(&install) {
        let _ = fs::write(home.join(".used"), ""); // this version is open: pruning leaves it (see prune)
    }
    if (!explicit && std::env::var_os("RINGO_NO_UPDATE_CHECK").is_some()) || exe.as_os_str().is_empty() {
        return None;
    }
    if cfg!(windows) {
        let _ = fs::remove_file(exe.with_extension("old")); // the one the last install moved aside
    }
    let yours = std::env::var_os("RINGO_HOME").map(|_| "RINGO_HOME is set");
    if let Some(target) = current_target() {
        let Ok(base_url) = release_base_url() else { return None };
        if let Some(result) = update_from_release(ringo_cli::COMMIT, &home, &install, &base_url, target, explicit, yours) {
            return Some(result);
        }
    }
    update_from(ringo_cli::COMMIT, &home, &install, OsStr::new("cargo"), yours, explicit)
}

/// The binary a shell's pipelines run: its version's own copy when the updater built it (never replaced), so they
/// stay its version after an update is installed; else the installed one.
pub fn own_binary(exe: &Path) -> PathBuf {
    let own = ringo_cli::ringo_home().join(exe.file_name().unwrap_or_default());
    if ringo_cli::ringo_home().starts_with(ringo_cli::state_root().join("install")) && own.is_file() { own } else { exe.to_path_buf() }
}

/// `yours`: why this build is the owner's to update whatever its commit (RINGO_HOME is set).
/// When `force` is true (explicit `/update` or `ringo update`), builds latest `main` in the isolated `install/`
/// worktree even if the current binary is from a branch or dirty checkout, never touching `home`.
fn update_from(commit: &str, home: &Path, install: &Path, cargo: &OsStr, yours: Option<&str>, force: bool) -> Option<(String, PathBuf)> {
    let head = git(home, &["rev-parse", "HEAD"])?;
    let changed = !git(home, &["status", "--porcelain", "--untracked-files=no"])?.is_empty();
    let yours = yours.or(match () {
        _ if commit.is_empty() => Some("it was built with changes of its own"),
        _ if head != commit => Some("its checkout has moved on since it was built"),
        _ if changed => Some("its checkout has changes of its own"),
        _ => None,
    });
    // what main is compared with: the commit this binary is, or where its checkout is when it has none
    let commit = if commit.is_empty() { head.as_str() } else { commit };
    fs::create_dir_all(install).ok()?;
    let (repo, log) = (install.join("repo.git"), install.join("update.log"));
    if !repo.join("HEAD").is_file() {
        // Ringo's own copy of the history, so no checkout of the owner's is ever written to
        let url = git(home, &["remote", "get-url", "origin"])?;
        let tmp = install.join(format!("repo-{}.tmp", std::process::id()));
        let mut clone = git_cmd(install);
        clone.args(["clone", "--bare", "--quiet", &url]).arg(&tmp);
        if bounded(clone, &log, Duration::from_secs(120)) != Some(true) || fs::rename(&tmp, &repo).is_err() {
            let _ = fs::remove_dir_all(&tmp); // offline, or another shell made it first
        }
    }
    let mut fetch = git_cmd(&repo);
    fetch.args(["fetch", "--quiet", "origin", "+refs/heads/main:refs/heads/main"]);
    if bounded(fetch, &log, Duration::from_secs(60)) != Some(true) {
        return None; // offline: say nothing, ask again next time
    }
    let new = git(&repo, &["rev-parse", "main"])?;
    if new == commit {
        return None; // up to date
    }
    let short = &new[..new.len().min(7)];
    let on_main = git(&repo, &["merge-base", "--is-ancestor", commit, &new]).is_some();
    // a branch that already holds main's newest lacks nothing (asked of the checkout, which has the branch)
    if !on_main && git(home, &["merge-base", "--is-ancestor", &new, commit]).is_some() {
        return None;
    }
    // how many of main's changes it lacks; not known for a commit main's history does not have
    let changes = git(&repo, &["rev-list", "--count", &format!("{commit}..{new}")]).unwrap_or_default();
    if !force && let Some(why) = yours.or((!on_main).then_some("it is from a commit that is not on main")) {
        let lacks = match changes.as_str() {
            "" | "0" => String::new(),
            "1" => " (1 new change)".into(),
            n => format!(" ({n} new changes)"),
        };
        return Some((format!("  Ringo {short} is out{lacks}. This build does not update itself ({why}): run /update to switch to latest main, or git pull in {}, then \
                              cargo install --path cli there", home.display()), PathBuf::new()));
    }
    let dir = install.join(&new);
    let bin = dir.join(if cfg!(windows) { "ringo.exe" } else { "ringo" });
    if !bin.is_file() {
        // One build at a time, every version's: they share one build folder. A shell that finds one under way leaves
        // it be (a lock older than the build's limit is from a shell that ended mid-build).
        let lock = install.join("build.lock");
        if fs::create_dir(&lock).is_err() {
            let age = fs::metadata(&lock).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
            if age.is_none_or(|a| a < BUILD_LIMIT) {
                return None;
            }
            let _ = fs::remove_dir(&lock);
            fs::create_dir(&lock).ok()?;
        }
        let built = build(&repo, &new, &dir, &bin, install, cargo);
        let _ = fs::remove_dir(&lock);
        if let Err(why) = built {
            return Some((format!("  Ringo {short} is out, but it did not build: {why}"), PathBuf::new()));
        }
    }
    prune(&repo, install);
    let s = if changes == "1" { "" } else { "s" };
    Some((format!("  Ringo updated to {short} ({changes} new change{s}) · /restart to apply"), bin))
}

const BUILD_LIMIT: Duration = Duration::from_secs(1800);

/// The version's own files (a worktree of Ringo's copy of the history) and its binary, built at low priority with
/// the build folder every version shares, so only Ringo itself compiles again.
fn build(repo: &Path, new: &str, dir: &Path, bin: &Path, install: &Path, cargo: &OsStr) -> Result<(), String> {
    let _ = git(repo, &["worktree", "remove", "--force", &dir.to_string_lossy()]); // a failed try's
    let _ = fs::remove_dir_all(dir);
    let _ = git(repo, &["worktree", "prune"]);
    git(repo, &["worktree", "add", "--detach", "--force", "--quiet", &dir.to_string_lossy(), new])
        .ok_or("git could not check it out")?;
    let mut cmd = if cfg!(unix) { Command::new("nice") } else { Command::new(cargo) };
    if cfg!(unix) {
        cmd.args(["-n", "10"]).arg(cargo);
    }
    let target = install.join("target");
    cmd.args(["build", "--release", "--locked", "--quiet", "--manifest-path"]).arg(dir.join("cli").join("Cargo.toml"))
        .env("RINGO_COMMIT", new).env("RINGO_BUILD_HOME", dir).env("CARGO_TARGET_DIR", &target);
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
pub fn install(exe: &Path, new: &Path) -> Result<(), String> {
    if fs::read(exe).ok() == fs::read(new).ok() {
        return Ok(());
    }
    let say = |e: std::io::Error| format!("{} could not be replaced ({e}); {} is the new one", exe.display(), new.display());
    let tmp = exe.with_extension(format!("new{}", std::process::id()));
    fs::copy(new, &tmp).map_err(say)?; // the permissions come with it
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
/// (`.used`) when it opens and at every hourly check.
fn prune(repo: &Path, install: &Path) {
    let age = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
    let mut versions: Vec<(SystemTime, PathBuf)> = fs::read_dir(install).into_iter().flatten().flatten()
        .filter(|e| e.file_name().len() >= 40 && e.file_name().to_string_lossy().bytes().all(|b| b.is_ascii_hexdigit()))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path()))).collect();
    versions.sort_by_key(|v| std::cmp::Reverse(v.0));
    for (_, dir) in versions.into_iter().skip(3) {
        if age(&dir.join(".used")).is_none_or(|a| a > Duration::from_secs(3 * DAY_S)) {
            let _ = git(repo, &["worktree", "remove", "--force", &dir.to_string_lossy()]);
        }
    }
}

// The pipelines' release. Once a release is active, /review, /design, /research and /work run it rather than
// this Ringo's own files (docs/RELEASES.md), so an update to Ringo leaves them where they were until the owner moves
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

/// `ringo.py release ARGS` from this Ringo's checkout: its JSON answer, or what it said went wrong.
fn release(args: &[&str]) -> Result<serde_json::Value, String> {
    let out = Command::new(ringo_cli::python()).arg(ringo_cli::ringo_home().join("ringo.py")).arg("release").args(args)
        .stdin(Stdio::null()).output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr);
        return Err(said.lines().last().unwrap_or("it gave no reason").trim_start_matches("release: ").to_string());
    }
    serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())
}

/// The pipelines' release, run in the background. `full` is what `/update` runs: this Ringo staged and measured
/// against the active release, a few minutes of local work and no model call. Otherwise it is the shell's opening
/// check, which only says whether that release is behind this Ringo. Returns the line to show (empty: nothing to
/// say) and a release to approve.
pub fn check_release(full: bool) -> (String, Option<Release>) {
    if !releases_on() {
        return (String::new(), None);
    }
    match release(if full { &["update"] } else { &["update", "--check"] }) {
        Ok(answer) => checked(&answer, full),
        Err(e) if full => (format!("  the pipelines' release was not checked: {e}"), None),
        Err(_) => (String::new(), None),
    }
}

/// What a `release update` answer means for the owner (see check_release).
fn checked(answer: &serde_json::Value, full: bool) -> (String, Option<Release>) {
    let text = |key: &str| answer[key].as_str().unwrap_or("").to_string();
    let short = |key: &str| text(key).chars().take(8).collect::<String>();
    match (answer["behind"].as_bool().unwrap_or(false), full) {
        (false, false) => (String::new(), None),
        (false, true) => ("  the pipelines run this Ringo's release already".into(), None),
        (true, false) => ("  Ringo's pipelines (/review, /design, /research, /work) run an older release than this \
                           Ringo · /update checks the new one, then asks you".into(), None),
        (true, true) if answer["slower"].as_u64() != Some(0) => (format!(
            "  the pipelines stay on {}: release {} was slower ({}), so it cannot go in", short("active"),
            short("release"), text("reason")), None),
        (true, true) => {
            let ready = Release { id: text("release"), active: text("active"), suite: text("suite"), reason: text("reason") };
            (format!("  the pipelines' new release {} is ready: {} · /update approve switches to it", short("release"),
                     ready.reason), Some(ready))
        }
    }
}

/// `/update approve`: the checked release activated. The owner approves it, and the reason recorded for accepting
/// an uncertain check is what the shell showed them before they did.
pub fn approve(r: &Release) -> String {
    let who = std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_else(|_| "the owner".into());
    let (by, why) = (format!("{who} with /update approve in the Ringo shell"),
                     format!("Approved with /update approve in the Ringo shell after it showed: {}", r.reason));
    match release(&["activate", "--release", &r.id, "--latency-report", &r.suite, "--approved-by", &by,
                    "--expected-current", &r.active, "--accept-uncertain", &why]) {
        Ok(_) => format!("  the pipelines run release {} from their next run; to go back: ringo release rollback \
                          --expected-current {}", &r.id[..r.id.len().min(8)], r.id),
        Err(e) => format!("  the pipelines were not switched: {e}"),
    }
}

/// Most informative diagnostic line from a failed cargo build log (prefers `error[...]` / `error:`, else last line).
fn build_error_tail(log: &Path) -> Option<String> {
    let text = fs::read_to_string(log).ok()?;
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let picked = lines.iter().rev().find(|l| l.starts_with("error[") || l.starts_with("error:"))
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
        .map(|s| s.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect())
        .unwrap_or_default()
}

/// Read-only status of Ringo's own build and how it compares to `origin/main` (fetches when `fetch_remote` is true).
pub fn ringo_status(fetch_remote: bool) -> serde_json::Value {
    let home = ringo_cli::ringo_home();
    let install = ringo_cli::state_root().join("install");
    let commit = ringo_cli::COMMIT;
    let short_commit = &commit[..commit.len().min(7)];
    let head = git(&home, &["rev-parse", "HEAD"]);
    let compare_from = if commit.is_empty() { head.as_deref().unwrap_or("") } else { commit };
    let dirty = git(&home, &["status", "--porcelain", "--untracked-files=no"]).is_some_and(|s| !s.is_empty());
    let repo = install.join("repo.git");
    let mut latest = None;
    let mut behind_count: u64 = 0;
    let mut changes = Vec::new();
    if fetch_remote && std::env::var_os("RINGO_NO_UPDATE_CHECK").is_none() {
        let _ = fs::create_dir_all(&install);
        let log = install.join("update.log");
        if !repo.join("HEAD").is_file() {
            if let Some(url) = git(&home, &["remote", "get-url", "origin"]) {
                let tmp = install.join(format!("repo-{}.tmp", std::process::id()));
                let mut clone = git_cmd(&install);
                clone.args(["clone", "--bare", "--quiet", &url]).arg(&tmp);
                if bounded(clone, &log, Duration::from_secs(120)) != Some(true) || fs::rename(&tmp, &repo).is_err() {
                    let _ = fs::remove_dir_all(&tmp);
                }
            }
        }
        if repo.join("HEAD").is_file() {
            let mut fetch = git_cmd(&repo);
            fetch.args(["fetch", "--quiet", "origin", "+refs/heads/main:refs/heads/main"]);
            let _ = bounded(fetch, &log, Duration::from_secs(60));
        }
    }
    if repo.join("HEAD").is_file() {
        latest = git(&repo, &["rev-parse", "main"]);
        if let Some(new) = &latest {
            if !compare_from.is_empty() && new != compare_from {
                let on_main = git(&repo, &["merge-base", "--is-ancestor", compare_from, new]).is_some();
                let already_has = !on_main && git(&home, &["merge-base", "--is-ancestor", new, compare_from]).is_some();
                if !already_has {
                    behind_count = git(&repo, &["rev-list", "--count", &format!("{compare_from}..{new}")])
                        .and_then(|c| c.parse().ok()).unwrap_or(0);
                    changes = recent_changes(&repo, compare_from, new, 5);
                }
            }
        }
    }
    serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "commit": short_commit,
        "home": home.display().to_string(),
        "dirty_checkout": dirty,
        "latest_main": latest.as_deref().map(|s| &s[..s.len().min(7)]),
        "behind_commits": behind_count,
        "recent_changes": changes,
    })
}

/// Crisp, aligned status summary for `/update status` and `ringo update --check`.
pub fn format_status(agents: &[Agent], state: &Path, force: bool, auto_update: bool) -> String {
    let r = ringo_status(force);
    let mut out = Vec::new();
    let ver = r["version"].as_str().unwrap_or("0.1.0");
    let commit = r["commit"].as_str().unwrap_or("");
    let commit_tag = if commit.is_empty() { String::new() } else { format!(" ({commit})") };
    let behind = r["behind_commits"].as_u64().unwrap_or(0);
    let ringo_state = if behind > 0 {
        let latest = r["latest_main"].as_str().unwrap_or("main");
        format!("update available -> {latest} ({behind} new commit{})", if behind == 1 { "" } else { "s" })
    } else {
        "up to date".into()
    };
    out.push(format!("  Ringo {ver}{commit_tag} · {ringo_state} · auto agent updates: {}",
                     if auto_update { "on" } else { "off" }));
    if let Some(items) = r["recent_changes"].as_array() {
        for item in items.iter().filter_map(|v| v.as_str()) {
            out.push(format!("    · {item}"));
        }
    }
    let statuses = agent_statuses(agents, state, force);
    let pad = statuses.iter().map(|s| s.name.len()).max().unwrap_or(6).max(6);
    for s in &statuses {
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
    if releases_on() {
        let (line, _) = check_release(false);
        if line.is_empty() {
            out.push("  pipelines  up to date with this Ringo".into());
        } else {
            out.push(line);
        }
    }
    out.join("\n")
}

const UPDATE_USAGE: &str = "\
usage: ringo update [OPTIONS]

Check and apply updates for Ringo, connected agent CLIs, and local pipeline releases.

Options:
  --check           Check for updates without modifying anything
  --json            Emit machine-readable JSON (implies --check)
  --agents-only     Only check/update connected agent CLIs
  --ringo-only      Only check/update Ringo itself
  --auto on|off     Toggle automatic package-manager agent updates on shell startup
  -h, --help        Show this help message
";

/// Standalone `ringo update` subcommand.
pub fn run_cli(args: &[std::ffi::OsString]) -> std::process::ExitCode {
    let (mut check_only, mut json_out, mut agents_only, mut ringo_only) = (false, false, false, false);
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.to_str() {
            Some("--check") => check_only = true,
            Some("--json") => { check_only = true; json_out = true; }
            Some("--agents-only") => agents_only = true,
            Some("--ringo-only") => ringo_only = true,
            Some("--auto") => match iter.next().and_then(|v| v.to_str()) {
                Some("on") => {
                    match crate::theme::set_setting("auto_update", serde_json::json!(true)) {
                        Ok(()) => { println!("ringo: automatic agent updates enabled on shell startup"); return std::process::ExitCode::SUCCESS; }
                        Err(e) => { eprintln!("ringo update: could not save setting: {e}"); return std::process::ExitCode::from(2); }
                    }
                }
                Some("off") => {
                    match crate::theme::set_setting("auto_update", serde_json::json!(false)) {
                        Ok(()) => { println!("ringo: automatic agent updates disabled on shell startup"); return std::process::ExitCode::SUCCESS; }
                        Err(e) => { eprintln!("ringo update: could not save setting: {e}"); return std::process::ExitCode::from(2); }
                    }
                }
                _ => {
                    eprintln!("ringo update: --auto expects `on` or `off`");
                    return std::process::ExitCode::from(2);
                }
            }
            Some("-h" | "--help") => { print!("{UPDATE_USAGE}"); return std::process::ExitCode::SUCCESS; }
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
    let agents = ringo_cli::configured_agents().filter(|a| !a.is_empty()).unwrap_or_else(Agent::all);
    let state = ringo_cli::state_root().join("engine-versions.json");
    let auto = crate::theme::settings_all().get("auto_update").and_then(|v| v.as_bool()).unwrap_or(false);
    if check_only {
        if json_out {
            let r = if agents_only { serde_json::Value::Null } else { ringo_status(true) };
            let a = if ringo_only { Vec::new() } else { agent_statuses(&agents, &state, true) };
            let payload = serde_json::json!({"ringo": r, "auto_update": auto, "agents": a, "releases_active": releases_on()});
            println!("{}", serde_json::to_string_pretty(&payload).unwrap_or_default());
        } else {
            println!("{}", format_status(&agents, &state, true, auto));
        }
        return std::process::ExitCode::SUCCESS;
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
        let exe = std::env::current_exe().map(|e| fs::canonicalize(&e).unwrap_or(e)).unwrap_or_default();
        match update_ringo_explicit(&exe) {
            Some((line, bin)) if bin.is_file() => {
                println!("{line}");
                if let Err(e) = install(&exe, &bin) {
                    eprintln!("ringo update: {e}");
                    any_failed = true;
                } else {
                    println!("  Installed new Ringo binary at {}", exe.display());
                }
            }
            Some((line, _)) => println!("{line}"),
            None => println!("  Ringo itself is up to date."),
        }
        if releases_on() {
            let (line, _) = check_release(false);
            if !line.is_empty() {
                println!("{line}");
            }
        }
    }
    if any_failed { std::process::ExitCode::FAILURE } else { std::process::ExitCode::SUCCESS }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pipelines_release_is_offered_only_when_measured_and_not_slower() {
        use serde_json::json;
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        // the opening check speaks only when the release is behind; /update always answers
        assert_eq!(checked(&json!({"active": a, "behind": false}), false), (String::new(), None));
        assert!(checked(&json!({"active": a, "behind": false}), true).0.contains("already"));
        assert!(checked(&json!({"active": a, "behind": true}), false).0.contains("/update checks the new one"));
        let measured = json!({"active": a, "behind": true, "release": b, "suite": "/s/suite.json", "slower": 0,
                              "negligible": 3, "uncertain": 6, "reason": "0 slower, 3 negligible, 6 uncertain"});
        let (line, ready) = checked(&measured, true);
        assert!(line.contains("bbbbbbbb is ready: 0 slower, 3 negligible, 6 uncertain · /update approve"), "{line}");
        assert_eq!(ready, Some(Release { id: b.clone(), active: a.clone(), suite: "/s/suite.json".into(),
                                         reason: "0 slower, 3 negligible, 6 uncertain".into() }));
        let slower = json!({"active": a, "behind": true, "release": b, "slower": 1, "reason": "1 slower"});
        let (line, ready) = checked(&slower, true);
        assert!(line.contains("stay on aaaaaaaa") && ready.is_none(), "{line}");
        // an answer that does not say how many were slower is not offered
        assert!(checked(&json!({"active": a, "behind": true, "release": b}), true).1.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn ringo_updates_itself_from_main_and_only_from_main() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ringo-self-update-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (origin, home, install, exe) = (dir.join("origin"), dir.join("home"), dir.join("install"), dir.join("bin/ringo"));
        let run = |at: &Path, args: &[&str]| {
            let ok = Command::new("git").arg("-C").arg(at).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args)
                .stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap().success();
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
        fs::write(&cargo, format!("#!/bin/sh\necho x >> '{}/builds'\nmkdir -p \"$CARGO_TARGET_DIR/release\"\n\
            printf 'new %s %s' \"$RINGO_COMMIT\" \"$RINGO_BUILD_HOME\" > \"$CARGO_TARGET_DIR/release/ringo\"\n", dir.display())).unwrap();
        fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
        let update = |commit: &str| update_from(commit, &home, &install, cargo.as_os_str(), None, false);
        let builds = || fs::read_to_string(dir.join("builds")).map(|t| t.lines().count()).unwrap_or(0);

        let said = format!("  Ringo updated to {} (1 new change) · /restart to apply", &b[..7]);
        let (line, bin) = update(&a).unwrap();
        assert_eq!(line, said);
        assert_eq!(fs::read_to_string(&bin).unwrap(), format!("new {b} {}", install.join(&b).display()),
                   "the version's own binary, whose prompts are its own version's");
        assert_eq!(fs::read_to_string(install.join(&b).join("a.txt")).unwrap(), "two");
        assert_eq!(fs::read_to_string(&exe).unwrap(), "old", "an open shell keeps its version until it ends");
        assert_eq!(update(&a), Some((said, bin.clone())), "said again (the shell shows a line once)");
        assert_eq!(builds(), 1, "a version is built once");
        super::install(&exe, &bin).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), fs::read(&bin).unwrap(), "in place when the shell ends");
        assert_eq!(update(&b), None, "up to date");
        assert_eq!(fs::read_to_string(home.join("a.txt")).unwrap(), "one", "the owner's checkout is never written");

        fs::create_dir(install.join("build.lock")).unwrap();
        let c = commit(&origin, "three");
        assert_eq!(update(&a), None, "another shell is building: this one leaves it be");
        fs::remove_dir(install.join("build.lock")).unwrap();
        assert!(update(&a).is_some_and(|(l, _)| l.contains(&c[..7]) && l.contains("2 new changes")));

        // Background check does not silently overwrite a dev/branch build, and tells how to update
        let (built, out) = (builds(), format!("  Ringo {} is out", &c[..7]));
        let how = format!("run /update to switch to latest main, or git pull in {}, then cargo install --path cli there", home.display());
        let told = |commit: &str, yours: Option<&str>| {
            let (line, bin) = update_from(commit, &home, &install, cargo.as_os_str(), yours, false).expect("told");
            assert!(bin.as_os_str().is_empty() && line.ends_with(&how), "{line}");
            line
        };
        fs::write(home.join("a.txt"), "mine").unwrap();
        assert_eq!(told(&a, None), format!("{out} (2 new changes). This build does not update itself (its checkout has changes of its own): {how}"));
        assert!(told(&a, Some("RINGO_HOME is set")).contains("(RINGO_HOME is set)"));
        let d = commit(&home, "mine");
        assert_eq!(told(&d, None), format!("{out}. This build does not update itself (it is from a commit that is not on main): {how}"));
        assert!(told(&a, None).contains("(2 new changes). This build does not update itself (its checkout has moved on since it was built)"));
        assert!(told("", None).contains("(it was built with changes of its own)"), "a build with no commit is compared from its checkout");
        assert_eq!(builds(), built, "none of them is built on background check");
        // Explicit /update (force=true) switches even a branch build to latest main without touching home
        let (forced_line, forced_bin) = update_from(&d, &home, &install, cargo.as_os_str(), None, true).expect("explicit update");
        assert!(forced_line.contains(&c[..7]) && forced_bin.is_file(), "{forced_line}");
        // a branch that already holds main's newest lacks nothing, and neither does a build at main's newest
        run(&home, &["fetch", "-q", "origin"]);
        run(&home, &["reset", "-q", "--hard", "origin/main"]);
        assert_eq!(update(""), None, "at main's newest, with no commit of its own");
        let e = commit(&home, "ahead");
        assert_eq!((update(&e), update("")), (None, None), "ahead of main with all of main in it");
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
        assert_eq!((update.command.as_str(), update.unattended), ("brew upgrade --cask codex", true));
        let (feed, update) = at(claude, "/opt/homebrew/Caskroom/claude-code/2.1.314/claude");
        assert_eq!(feed, "https://formulae.brew.sh/api/cask/claude-code.json");
        assert_eq!(update.command, "brew upgrade --cask claude-code");
        assert_eq!(at(codex, "/opt/homebrew/Cellar/codex/0.165.0/bin/codex").1.command, "brew upgrade codex");
        assert_eq!(at(codex, "/usr/local/lib/node_modules/@openai/codex/bin/codex.js").1.command,
                   "npm install -g @openai/codex@latest");
        let shim = at(codex, r"C:\Users\u\AppData\Roaming\npm\codex.cmd");
        assert_eq!(shim.1.command, "npm install -g @openai/codex@latest");
        assert_eq!(at(claude, "/Users/u/.local/share/claude/versions/2.1.314").1.command, "claude update");
        let native = at(codex, "/Users/u/.local/bin/codex").1;
        assert!(native.command.contains("chatgpt.com/codex/install") && !native.unattended);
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
            fs::write(&bin, format!("#!/bin/sh\necho x >> '{}'\necho 'codex-cli {version}'\n", calls.display())).unwrap();
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        };
        let probes = || fs::read_to_string(&calls).map(|t| t.lines().count()).unwrap_or(0);
        fs::create_dir_all(ringo_cli::state_root()).unwrap(); // the probe's output goes there, as the shell has made it
        let mut memo = load(&dir.join("none.json"));
        write("0.165.0");
        assert_eq!(version_of(&mut memo, "codex", &bin).as_deref(), Some("0.165.0"));
        assert_eq!(version_of(&mut memo, "codex", &bin).as_deref(), Some("0.165.0"));
        assert_eq!(probes(), 1, "an unchanged program is not asked again");
        std::thread::sleep(Duration::from_millis(20));
        write("0.166.0"); // installed over it: a new modification time
        assert_eq!(version_of(&mut memo, "codex", &bin).as_deref(), Some("0.166.0"));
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
        fs::write(&log, "Compiling ringo-cli\nerror[E0425]: cannot find value `x`\nhelp: try `y`\n").unwrap();
        assert_eq!(build_error_tail(&log).as_deref(), Some("error[E0425]: cannot find value `x`"));
        fs::write(&log, "line one\nlast useful line\n").unwrap();
        assert_eq!(build_error_tail(&log).as_deref(), Some("last useful line"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_token_goes_only_to_github_over_https_and_never_in_arguments() {
        // SAFETY: tests in this module that read these variables run in this one test
        unsafe { std::env::set_var("GITHUB_TOKEN", "ghp_secret\"x") };
        assert_eq!(token_for("https://github.com/o/r/releases/download/latest/manifest.json").as_deref(), Some("ghp_secret\"x"));
        assert!(token_for("https://api.github.com/repos/o/r").is_some());
        for url in ["http://github.com/o/r", "https://evil.example/github.com/", "https://github.com@evil.example/x",
                    "https://github.com.evil.example/x", "https://github.com:8443/x", "file:///tmp/x"] {
            assert_eq!(token_for(url), None, "{url}");
        }
        assert_eq!(curl_token_config("ghp_secret\"x\n"), "header = \"Authorization: Bearer ghp_secret\\\"x\"\n");
        unsafe { std::env::remove_var("GITHUB_TOKEN") };
        assert_eq!(token_for("https://github.com/o/r"), None, "no token set");
        assert_eq!(fetch_url_bytes("http://127.0.0.1:9/manifest.json", 1), None, "plain http is never fetched");
    }

    #[test]
    fn verify_sha256_accepts_exact_match_and_rejects_tampering() {
        let data = b"ringo-release-binary-payload";
        let hash = sha256_hex(data);
        assert_eq!(hash.len(), 64);
        assert!(verify_sha256(data, &hash));
        assert!(verify_sha256(data, &hash.to_uppercase()));
        assert!(!verify_sha256(b"tampered", &hash));
        assert!(!verify_sha256(data, "not-a-valid-sha256"));
    }

    #[cfg(unix)]
    #[test]
    fn prebuilt_release_updater_verifies_sha256_extracts_and_installs_atomically() {
        let dir = std::env::temp_dir().join(format!("ringo-prebuilt-update-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (release_dir, payload_dir, install, exe) = (dir.join("rel"), dir.join("payload"), dir.join("install"), dir.join("bin/ringo"));
        fs::create_dir_all(&release_dir).unwrap();
        fs::create_dir_all(&payload_dir).unwrap();
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"old-binary").unwrap();
        fs::write(payload_dir.join("ringo"), b"#!/bin/sh\necho new-prebuilt-ringo\n").unwrap();

        let target = "aarch64-apple-darwin";
        let asset_name = format!("ringo-{target}.tar.gz");
        let archive = release_dir.join(&asset_name);
        let ok = Command::new("tar").args(["-czf"]).arg(&archive).arg("-C").arg(&payload_dir).arg("ringo")
            .status().unwrap().success();
        assert!(ok, "tar archive creation");
        let good_sha = sha256_hex(&fs::read(&archive).unwrap());
        let new_commit = "1c9c856786962e50417e9037cdc112c29b0d0f49";
        let write_manifest = |sha: &str| {
            let mut assets = HashMap::new();
            assets.insert(target.to_string(), ReleaseAsset { name: asset_name.clone(), sha256: sha.to_string() });
            let manifest = ReleaseManifest { tag: "latest".into(), commit: new_commit.into(), assets };
            fs::write(release_dir.join("manifest.json"), serde_json::to_vec(&manifest).unwrap()).unwrap();
        };
        let base_url = format!("file://{}", release_dir.display());

        // 1. Tampered / mismatched SHA-256 must be rejected before extraction.
        write_manifest(&"0".repeat(64));
        let (bad_line, bad_bin) = update_from_release("aaaaaaa", &dir, &install, &base_url, target, true, None).unwrap();
        assert!(bad_line.contains("SHA-256 checksum mismatch") && bad_bin.as_os_str().is_empty(), "{bad_line}");
        assert!(!install.join(new_commit).join("ringo").exists());

        // 2. Background check on a dev build (RINGO_HOME set) notifies without overwriting.
        write_manifest(&good_sha);
        let (dev_line, dev_bin) = update_from_release("aaaaaaa", &dir, &install, &base_url, target, false, Some("RINGO_HOME is set")).unwrap();
        assert!(dev_line.contains("Run /update to install it") && dev_bin.as_os_str().is_empty(), "{dev_line}");

        // 3. Explicit /update downloads, verifies SHA-256, extracts, and stages the binary.
        let (ok_line, staged) = update_from_release("aaaaaaa", &dir, &install, &base_url, target, true, Some("RINGO_HOME is set")).unwrap();
        assert!(ok_line.contains("1c9c856") && ok_line.contains("SHA-256 verified"), "{ok_line}");
        assert_eq!(fs::read(&staged).unwrap(), b"#!/bin/sh\necho new-prebuilt-ringo\n");

        // 4. Atomic install swaps the binary in place; subsequent check at same commit returns None.
        super::install(&exe, &staged).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"#!/bin/sh\necho new-prebuilt-ringo\n");
        assert_eq!(update_from_release(new_commit, &dir, &install, &base_url, target, true, None), None);
        let _ = fs::remove_dir_all(&dir);
    }
}
