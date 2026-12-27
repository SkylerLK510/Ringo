//! Remote workspaces, containers, SSH servers, and inference endpoints (`ringo env` / `/env`).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Persisted workspace registry filename inside Ringo's state directory.
pub const STORE_FILE: &str = "workspaces.json";

/// Structured execution target kind — tagged JSON so future ADE/IDE UIs can render target buttons directly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TargetKind {
    Local {
        path: String,
    },
    Ssh {
        host: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        port: Option<u16>,
        #[serde(default = "default_remote_path")]
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preview_url: Option<String>,
    },
    Docker {
        container: String,
        #[serde(default = "default_container_path")]
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preview_url: Option<String>,
    },
    Podman {
        container: String,
        #[serde(default = "default_container_path")]
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preview_url: Option<String>,
    },
    Cloud {
        provider: String,
        endpoint: String,
        #[serde(default = "default_container_path")]
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preview_url: Option<String>,
    },
}

fn default_remote_path() -> String {
    "~".into()
}

fn default_container_path() -> String {
    "/workspace".into()
}

/// A named workspace target saved in `workspaces.json` or resolved on the fly from auto-discovery.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceTarget {
    pub name: String,
    pub kind: TargetKind,
    /// Optional local experimental URL (e.g. `http://localhost:3000`) paired for side-by-side comparison.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

impl WorkspaceTarget {
    pub fn kind_label(&self) -> &'static str {
        match self.kind {
            TargetKind::Local { .. } => "local",
            TargetKind::Ssh { .. } => "ssh",
            TargetKind::Docker { .. } => "docker",
            TargetKind::Podman { .. } => "podman",
            TargetKind::Cloud { .. } => "cloud",
        }
    }

    pub fn preview_url(&self) -> Option<&str> {
        match &self.kind {
            TargetKind::Local { .. } => self.local_url.as_deref(),
            TargetKind::Ssh { preview_url, .. }
            | TargetKind::Docker { preview_url, .. }
            | TargetKind::Podman { preview_url, .. }
            | TargetKind::Cloud { preview_url, .. } => preview_url.as_deref(),
        }
    }

    pub fn summary(&self) -> String {
        match &self.kind {
            TargetKind::Local { path } => format!("local:{path}"),
            TargetKind::Ssh {
                host, user, port, path, ..
            } => {
                let who = user.as_deref().map(|u| format!("{u}@")).unwrap_or_default();
                let p = port.map(|n| format!(":{n}")).unwrap_or_default();
                format!("ssh://{who}{host}{p}:{path}")
            }
            TargetKind::Docker { container, path, .. } => format!("docker://{container}:{path}"),
            TargetKind::Podman { container, path, .. } => format!("podman://{container}:{path}"),
            TargetKind::Cloud {
                provider,
                endpoint,
                path,
                ..
            } => format!("cloud:{provider} ({endpoint}) [{path}]"),
        }
    }

    /// Compact context block injected into agent prompts ONLY when a non-local target is attached.
    pub fn prompt_context(&self) -> String {
        if matches!(self.kind, TargetKind::Local { .. }) {
            return String::new();
        }
        let mut lines = vec![format!("[Workspace context: {} ({})]", self.name, self.summary())];
        match (self.local_url.as_deref(), self.preview_url()) {
            (Some(local), Some(remote)) => {
                lines.push(format!("Site comparison pair: local={local} vs remote={remote}"));
            }
            (None, Some(remote)) => lines.push(format!("Remote URL: {remote}")),
            (Some(local), None) => lines.push(format!("Local preview URL: {local}")),
            (None, None) => {}
        }
        if let Some(notes) = self.notes.as_deref().filter(|n| !n.trim().is_empty()) {
            lines.push(format!("Notes: {}", notes.trim()));
        }
        format!("\n\n{}", lines.join("\n"))
    }
}

/// Validates a workspace name slug (letters, digits, `-`, `_`, `.`; max 48 chars; not reserved `local`).
pub fn valid_target_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 48 {
        return Err("workspace name must be 1..=48 characters".into());
    }
    if name.eq_ignore_ascii_case("local") {
        return Err("`local` is reserved for the local project folder".into());
    }
    if !name.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        || !name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    {
        return Err(format!(
            "invalid workspace name `{name}`: use letters, digits, `-`, `_`, or `.`"
        ));
    }
    Ok(())
}

/// Persistent workspace store (`<state_root>/workspaces.json`).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WorkspaceStore {
    #[serde(default)]
    pub default_target: Option<String>,
    #[serde(default)]
    pub targets: BTreeMap<String, WorkspaceTarget>,
}

impl WorkspaceStore {
    pub fn path(state_root: &Path) -> PathBuf {
        state_root.join(STORE_FILE)
    }

    pub fn load(state_root: &Path) -> Result<Self, String> {
        let p = Self::path(state_root);
        let bytes = match fs::read(&p) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(format!("{}: {e}", p.display())),
        };
        serde_json::from_slice(&bytes).map_err(|e| format!("{}: invalid JSON: {e}", p.display()))
    }

    pub fn save(&self, state_root: &Path) -> Result<(), String> {
        let path = Self::path(state_root);
        let json = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        crate::state_file::replace(&path, &json).map_err(|e| format!("{}: {e}", path.display()))
    }

    fn change(state_root: &Path, apply: impl FnOnce(&mut Self) -> Result<(), String>) -> Result<(), String> {
        let path = Self::path(state_root);
        let _lock = crate::state_file::lock(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut store = Self::load(state_root)?;
        apply(&mut store)?;
        store.save(state_root)
    }

    pub fn upsert(&mut self, target: WorkspaceTarget) -> Result<(), String> {
        valid_target_name(&target.name)?;
        self.targets.insert(target.name.clone(), target);
        Ok(())
    }

    pub fn remove(&mut self, name: &str) -> bool {
        if self.default_target.as_deref() == Some(name) {
            self.default_target = None;
        }
        self.targets.remove(name).is_some()
    }

    pub fn get(&self, name: &str) -> Option<&WorkspaceTarget> {
        self.targets.get(name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DiscoveredSsh {
    pub alias: String,
    pub hostname: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DiscoveredContainer {
    pub runtime: String,
    pub name: String,
    pub image: String,
    pub status: String,
    pub ports: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct DiscoveryReport {
    pub inside_ssh: Option<String>,
    pub ssh_hosts: Vec<DiscoveredSsh>,
    pub containers: Vec<DiscoveredContainer>,
}

/// Parses an SSH host config text into concrete (non-wildcard) host entries.
pub fn parse_ssh_config(text: &str) -> Vec<DiscoveredSsh> {
    let mut out = Vec::new();
    let mut current: Vec<DiscoveredSsh> = Vec::new();
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else { continue };
        let rest: Vec<&str> = parts.collect();
        if rest.is_empty() {
            continue;
        }
        let k = key.to_ascii_lowercase();
        if k == "host" {
            out.append(&mut current);
            for alias in rest {
                if !alias.contains('*') && !alias.contains('?') && !alias.starts_with('!') {
                    current.push(DiscoveredSsh {
                        alias: alias.to_string(),
                        hostname: None,
                        user: None,
                        port: None,
                    });
                }
            }
            continue;
        }
        if current.is_empty() {
            continue;
        }
        let val = rest.join(" ");
        for entry in &mut current {
            match k.as_str() {
                "hostname" if entry.hostname.is_none() => entry.hostname = Some(val.clone()),
                "user" if entry.user.is_none() => entry.user = Some(val.clone()),
                "port" if entry.port.is_none() => entry.port = val.parse::<u16>().ok(),
                _ => {}
            }
        }
    }
    out.append(&mut current);
    out
}

fn discover_containers(runtime: &str) -> Vec<DiscoveredContainer> {
    use std::process::{Command, Stdio};
    let out = Command::new(runtime)
        .args(["ps", "--format", "{{.Names}}\t{{.Image}}\t{{.Status}}\t{{.Ports}}"])
        .stdin(Stdio::null())
        .output();
    let Ok(o) = out else { return Vec::new() };
    if !o.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&o.stdout)
        .lines()
        .filter_map(|line| {
            let mut cols = line.split('\t');
            let name = cols.next()?.trim();
            if name.is_empty() {
                return None;
            }
            Some(DiscoveredContainer {
                runtime: runtime.to_string(),
                name: name.to_string(),
                image: cols.next().unwrap_or("").trim().to_string(),
                status: cols.next().unwrap_or("").trim().to_string(),
                ports: cols.next().unwrap_or("").trim().to_string(),
            })
        })
        .collect()
}

/// Fast read-only discovery of running Docker/Podman containers, active SSH session, and optional SSH host config.
pub fn discover() -> DiscoveryReport {
    let inside_ssh = std::env::var("SSH_CONNECTION")
        .or_else(|_| std::env::var("SSH_CLIENT"))
        .ok()
        .filter(|s| !s.trim().is_empty());
    let ssh_config_path = std::env::var_os("RINGO_SSH_CONFIG").map(PathBuf::from).or_else(|| {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(|h| PathBuf::from(h).join(".ssh").join("config"))
    });
    let ssh_hosts = ssh_config_path
        .and_then(|p| fs::read_to_string(p).ok())
        .map(|text| parse_ssh_config(&text))
        .unwrap_or_default();
    let mut containers = discover_containers("docker");
    containers.extend(discover_containers("podman"));
    DiscoveryReport {
        inside_ssh,
        ssh_hosts,
        containers,
    }
}

/// Resolves a target name from saved workspaces first, then auto-discovered containers or SSH hosts.
pub fn resolve_target(name: &str, store: &WorkspaceStore, discovered: &DiscoveryReport) -> Option<WorkspaceTarget> {
    if let Some(saved) = store.get(name) {
        return Some(saved.clone());
    }
    if let Some(c) = discovered.containers.iter().find(|c| c.name == name) {
        let kind = if c.runtime == "podman" {
            TargetKind::Podman {
                container: c.name.clone(),
                path: default_container_path(),
                user: None,
                preview_url: None,
            }
        } else {
            TargetKind::Docker {
                container: c.name.clone(),
                path: default_container_path(),
                user: None,
                preview_url: None,
            }
        };
        return Some(WorkspaceTarget {
            name: c.name.clone(),
            kind,
            local_url: None,
            notes: Some(format!("auto-discovered {}", c.image)),
        });
    }
    if let Some(s) = discovered.ssh_hosts.iter().find(|s| s.alias == name) {
        return Some(WorkspaceTarget {
            name: s.alias.clone(),
            kind: TargetKind::Ssh {
                host: s.alias.clone(),
                user: s.user.clone(),
                port: s.port,
                path: default_remote_path(),
                preview_url: None,
            },
            local_url: None,
            notes: s
                .hostname
                .as_ref()
                .map(|h| format!("auto-discovered from SSH config ({h})")),
        });
    }
    None
}

/// Parses `add` arguments for SSH, Docker/Podman, or Cloud targets.
pub fn parse_add_args(words: &[&str]) -> Result<WorkspaceTarget, String> {
    if words.len() < 3 {
        return Err(
            "usage: /env add <name> ssh <user@host[:path]> | docker <container[:path]> | cloud <provider> <endpoint>"
                .into(),
        );
    }
    let name = words[0].to_string();
    valid_target_name(&name)?;
    let kind_word = words[1].to_ascii_lowercase();
    let mut local_url = None;
    let mut preview_url = None;
    let mut port: Option<u16> = None;
    let mut user_opt: Option<String> = None;
    let mut path_opt: Option<String> = None;
    let mut pos: Vec<&str> = Vec::new();
    let mut i = 2;
    while i < words.len() {
        match words[i] {
            "--url" | "--preview-url" => {
                preview_url = words.get(i + 1).map(|s| (*s).to_string());
                i += 2;
            }
            "--local-url" => {
                local_url = words.get(i + 1).map(|s| (*s).to_string());
                i += 2;
            }
            "--port" | "-p" => {
                port = words.get(i + 1).and_then(|s| s.parse::<u16>().ok());
                i += 2;
            }
            "--user" | "-u" => {
                user_opt = words.get(i + 1).map(|s| (*s).to_string());
                i += 2;
            }
            "--path" => {
                path_opt = words.get(i + 1).map(|s| (*s).to_string());
                i += 2;
            }
            other => {
                pos.push(other);
                i += 1;
            }
        }
    }
    let kind = match kind_word.as_str() {
        "ssh" => {
            let spec = pos
                .first()
                .copied()
                .ok_or("ssh target needs <host> or <user@host[:path]>")?;
            let (host_part, colon_path) = match spec.split_once(':') {
                Some((h, p)) => (h, Some(p.to_string())),
                None => (spec, None),
            };
            let (u, host) = match host_part.split_once('@') {
                Some((u, h)) => (Some(u.to_string()), h.to_string()),
                None => (None, host_part.to_string()),
            };
            valid_remote_token(&host, "SSH host")?;
            let user = user_opt.or(u);
            if let Some(u) = user.as_deref() {
                valid_remote_token(u, "SSH user")?;
            }
            TargetKind::Ssh {
                host,
                user,
                port,
                path: path_opt.or(colon_path).unwrap_or_else(default_remote_path),
                preview_url,
            }
        }
        "docker" | "podman" => {
            let spec = pos
                .first()
                .copied()
                .ok_or("container target needs <container[:path]>")?;
            let (container, colon_path) = match spec.split_once(':') {
                Some((c, p)) => (c.to_string(), Some(p.to_string())),
                None => (spec.to_string(), None),
            };
            valid_remote_token(&container, "container name")?;
            if let Some(u) = user_opt.as_deref() {
                valid_remote_token(u, "container user")?;
            }
            let path = path_opt.or(colon_path).unwrap_or_else(default_container_path);
            if kind_word == "podman" {
                TargetKind::Podman {
                    container,
                    path,
                    user: user_opt,
                    preview_url,
                }
            } else {
                TargetKind::Docker {
                    container,
                    path,
                    user: user_opt,
                    preview_url,
                }
            }
        }
        "cloud" => {
            let provider = pos
                .first()
                .copied()
                .ok_or("cloud target needs <provider> <endpoint>")?
                .to_string();
            let endpoint = pos
                .get(1)
                .copied()
                .ok_or("cloud target needs <provider> <endpoint>")?
                .to_string();
            let p_url = preview_url.or_else(|| Some(endpoint.clone()));
            TargetKind::Cloud {
                provider,
                endpoint,
                path: path_opt.unwrap_or_else(default_container_path),
                preview_url: p_url,
            }
        }
        other => {
            return Err(format!(
                "unknown target type `{other}` (use ssh, docker, podman, or cloud)"
            ));
        }
    };
    Ok(WorkspaceTarget {
        name,
        kind,
        local_url,
        notes: None,
    })
}

#[derive(Clone, Debug, Serialize)]
pub struct ProbeResult {
    pub reachable: Option<bool>,
    pub detail: String,
}

/// Checks local directory existence or Docker/Podman container running state (zero model calls).
pub fn probe_target(target: &WorkspaceTarget) -> ProbeResult {
    use std::process::{Command, Stdio};
    match &target.kind {
        TargetKind::Local { path } => {
            let ok = Path::new(path).is_dir();
            ProbeResult {
                reachable: Some(ok),
                detail: if ok {
                    format!("local directory ready: {path}")
                } else {
                    format!("path not found: {path}")
                },
            }
        }
        TargetKind::Docker { container, .. } | TargetKind::Podman { container, .. } => {
            if let Err(reason) = valid_remote_token(container, "container name") {
                return ProbeResult {
                    reachable: Some(false),
                    detail: reason,
                };
            }
            let runtime = if matches!(target.kind, TargetKind::Podman { .. }) {
                "podman"
            } else {
                "docker"
            };
            let out = Command::new(runtime)
                .args(["inspect", "-f", "{{.State.Status}}", "--", container])
                .stdin(Stdio::null())
                .output();
            match out {
                Ok(o) if o.status.success() => {
                    let state = String::from_utf8_lossy(&o.stdout).trim().to_string();
                    ProbeResult {
                        reachable: Some(state == "running"),
                        detail: format!("{runtime} container `{container}` state: {state}"),
                    }
                }
                Ok(o) => ProbeResult {
                    reachable: Some(false),
                    detail: String::from_utf8_lossy(&o.stderr).trim().to_string(),
                },
                Err(e) => ProbeResult {
                    reachable: Some(false),
                    detail: format!("{runtime} not runnable: {e}"),
                },
            }
        }
        TargetKind::Ssh {
            host, user, port, path, ..
        } => {
            let res = crate::runner::probe_ssh(&target.name, host, user.as_deref(), *port, path);
            ProbeResult {
                reachable: Some(res.reached && res.folder_found),
                detail: res.detail,
            }
        }
        TargetKind::Cloud { provider, endpoint, .. } => ProbeResult {
            reachable: None,
            detail: format!("cloud target configured: {provider} ({endpoint}); reachability unknown"),
        },
    }
}

/// Extracts the `<title>` element text from an HTML response, if present.
pub fn extract_html_title(body: &str) -> Option<String> {
    let lower = body.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let open_end = lower[start..].find('>')? + start + 1;
    let close = lower[open_end..].find("</title>")? + open_end;
    let title = body[open_end..close].split_whitespace().collect::<Vec<_>>().join(" ");
    (!title.is_empty()).then_some(title)
}

/// Computes a compact line-by-line diff preview (up to `max_lines` differences) between two response bodies.
pub fn diff_body_preview(local_body: &str, remote_body: &str, max_lines: usize) -> Vec<String> {
    let l: Vec<&str> = local_body.lines().collect();
    let r: Vec<&str> = remote_body.lines().collect();
    let len = l.len().max(r.len());
    let mut out = Vec::new();
    for i in 0..len {
        if out.len() >= max_lines {
            break;
        }
        let a = l.get(i).copied().unwrap_or("");
        let b = r.get(i).copied().unwrap_or("");
        if a != b {
            let trim = |s: &str| {
                let s = s.trim();
                if s.len() > 100 {
                    let mut cut = 100;
                    while cut > 0 && !s.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    format!("{}...", &s[..cut])
                } else {
                    s.to_string()
                }
            };
            out.push(format!("L{}: local=`{}` | remote=`{}`", i + 1, trim(a), trim(b)));
        }
    }
    out
}

/// Rejects empty values, leading `-` (CLI option injection), whitespace, and ASCII control characters.
pub(crate) fn valid_remote_token(value: &str, label: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{label} cannot be empty"));
    }
    if value.starts_with('-') {
        return Err(format!("{label} `{value}` cannot start with `-`"));
    }
    if value.bytes().any(|b| b <= b' ' || b == 0x7f) {
        return Err(format!(
            "{label} `{value}` cannot contain whitespace or control characters"
        ));
    }
    Ok(())
}

/// One-time ownership notice when attaching to a container without an explicit `-u` user.
pub fn container_ownership_notice(target: &WorkspaceTarget) -> Option<String> {
    match &target.kind {
        TargetKind::Docker {
            container, user: None, ..
        } => Some(format!(
            "note: container `{container}` has no explicit user set; files edited by agents inside it will be owned by the container's default user (set `user` on the target to match your host UID if needed)"
        )),
        TargetKind::Podman {
            container, user: None, ..
        } => Some(format!(
            "note: podman container `{container}` has no explicit user set; files edited by agents inside it will be owned by the container's default user"
        )),
        _ => None,
    }
}

/// Formatted dashboard for `/env` and `ringo env`.
pub fn format_dashboard(
    active: Option<&WorkspaceTarget>,
    repo: &Path,
    store: &WorkspaceStore,
    discovered: &DiscoveryReport,
) -> String {
    let mut lines = Vec::new();
    match active {
        Some(t) => lines.push(format!("  Workspace prompt context: {} ({})", t.name, t.summary())),
        None => lines.push(format!("  Workspace prompt context: local ({})", repo.display())),
    }
    if let Some(ssh) = &discovered.inside_ssh {
        lines.push(format!("  Current shell:    running inside SSH ({ssh})"));
    }
    lines.push(String::new());
    if store.targets.is_empty() {
        lines.push("  Saved workspaces: none (add with `/env add <name> ssh|docker|cloud ...`)".into());
    } else {
        lines.push("  Saved workspaces:".into());
        for t in store.targets.values() {
            let mark = if active.is_some_and(|a| a.name == t.name) {
                "●"
            } else {
                "·"
            };
            let urls = match (t.local_url.as_deref(), t.preview_url()) {
                (Some(l), Some(r)) => format!(" · compare {l} <-> {r}"),
                (None, Some(r)) => format!(" · url {r}"),
                (Some(l), None) => format!(" · local {l}"),
                (None, None) => String::new(),
            };
            lines.push(format!(
                "    {mark} {:<14} {:<7} {}{urls}",
                t.name,
                t.kind_label(),
                t.summary()
            ));
        }
    }
    if !discovered.containers.is_empty() {
        lines.push(String::new());
        lines.push("  Running containers (auto-discovered):".into());
        for c in discovered.containers.iter().take(10) {
            let ports = if c.ports.is_empty() {
                String::new()
            } else {
                format!(" · {}", c.ports)
            };
            lines.push(format!(
                "    · {:<16} [{}] {} ({}){ports}",
                c.name, c.runtime, c.image, c.status
            ));
        }
    }
    if !discovered.ssh_hosts.is_empty() {
        lines.push(String::new());
        lines.push("  SSH hosts (RINGO_SSH_CONFIG):".into());
        for s in discovered.ssh_hosts.iter().take(12) {
            let host = s.hostname.as_deref().unwrap_or(&s.alias);
            let user = s.user.as_deref().map(|u| format!("{u}@")).unwrap_or_default();
            lines.push(format!("    · {:<16} {user}{host}", s.alias));
        }
    }
    lines.push("\n  Agents run in their local folder or worktree.".into());
    lines.push("  Commands: /env use NAME · /env local · /env add ... · /env remove NAME · /env probe [NAME]".into());
    lines.join("\n")
}

/// Shared `/env` command handler used by both the interactive TUI shell and `ringo env`.
pub fn handle_command(
    args: &str,
    state_root: &Path,
    repo: &Path,
    active: &mut Option<WorkspaceTarget>,
) -> Result<String, String> {
    let words: Vec<&str> = args.split_whitespace().collect();
    if words.is_empty() || words[0].eq_ignore_ascii_case("list") {
        let discovered = discover();
        return Ok(format_dashboard(
            active.as_ref(),
            repo,
            &WorkspaceStore::load(state_root)?,
            &discovered,
        ));
    }
    match words[0].to_ascii_lowercase().as_str() {
        "local" => {
            *active = None;
            Ok(format!("  Using local workspace prompt context ({})", repo.display()))
        }
        "use" | "open" | "connect" => {
            let name = words
                .get(1)
                .copied()
                .ok_or("usage: /env use <name> (or `/env local`)")?;
            if name.eq_ignore_ascii_case("local") {
                *active = None;
                return Ok(format!("  Using local workspace prompt context ({})", repo.display()));
            }
            let discovered = discover();
            let target = resolve_target(name, &WorkspaceStore::load(state_root)?, &discovered).ok_or_else(|| {
                format!("workspace `{name}` not found in saved targets or running containers; run `/env` to list")
            })?;
            let msg = format!("  Workspace prompt context: {} ({})", target.name, target.summary());
            *active = Some(target);
            Ok(msg)
        }
        "add" => {
            let target = parse_add_args(&words[1..])?;
            let msg = format!(
                "  Saved workspace `{}` ({}) — switch to it with `/env use {}`",
                target.name,
                target.summary(),
                target.name
            );
            WorkspaceStore::change(state_root, |store| store.upsert(target))?;
            Ok(msg)
        }
        "remove" | "rm" | "delete" => {
            let name = words.get(1).copied().ok_or("usage: /env remove <name>")?;
            WorkspaceStore::change(state_root, |store| {
                if store.remove(name) {
                    Ok(())
                } else {
                    Err(format!("no saved workspace named `{name}`"))
                }
            })?;
            if active.as_ref().is_some_and(|a| a.name == name) {
                *active = None;
            }
            Ok(format!("  Removed saved workspace `{name}`"))
        }
        "probe" | "ping" | "check" => {
            let target = if let Some(name) = words.get(1).copied() {
                if name.eq_ignore_ascii_case("local") {
                    WorkspaceTarget {
                        name: "local".into(),
                        kind: TargetKind::Local {
                            path: repo.display().to_string(),
                        },
                        local_url: None,
                        notes: None,
                    }
                } else {
                    let discovered = discover();
                    resolve_target(name, &WorkspaceStore::load(state_root)?, &discovered)
                        .ok_or_else(|| format!("workspace `{name}` not found"))?
                }
            } else if let Some(cur) = active.clone() {
                cur
            } else {
                WorkspaceTarget {
                    name: "local".into(),
                    kind: TargetKind::Local {
                        path: repo.display().to_string(),
                    },
                    local_url: None,
                    notes: None,
                }
            };
            let res = probe_target(&target);
            let icon = match res.reachable {
                Some(true) => "✓",
                Some(false) => "✗",
                None => "?",
            };
            Ok(format!(
                "  {icon} {} ({}) — {}",
                target.name,
                target.summary(),
                res.detail
            ))
        }
        other => Err(format!(
            "unknown /env subcommand `{other}`; try `/env`, `/env use NAME`, `/env local`, `/env add ...`, or `/env probe`"
        )),
    }
}

/// Machine-readable JSON payload for `ringo env --json` and future ADE/IDE target pickers.
pub fn json_snapshot(
    active: Option<&WorkspaceTarget>,
    repo: &Path,
    state_root: &Path,
) -> Result<serde_json::Value, String> {
    let store = WorkspaceStore::load(state_root)?;
    let discovered = discover();
    Ok(serde_json::json!({
        "active": active.map(|t| serde_json::to_value(t).unwrap_or_default())
            .unwrap_or_else(|| serde_json::json!({"name": "local", "type": "local", "path": repo})),
        "default_target": store.default_target,
        "saved": store.targets.values().collect::<Vec<_>>(),
        "discovered": discovered,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ssh_config_skipping_wildcards() {
        let cfg = "\
# global defaults
Host *
    ServerAliveInterval 60

Host prod-web
    HostName prod.example.com
    User deploy
    Port 2222

Host gpu-box-1 gpu-box-2
    User ml
    HostName gpu.example.com
";
        let hosts = parse_ssh_config(cfg);
        assert_eq!(hosts.len(), 3);
        assert_eq!(hosts[0].alias, "prod-web");
        assert_eq!(hosts[0].hostname.as_deref(), Some("prod.example.com"));
        assert_eq!(hosts[0].user.as_deref(), Some("deploy"));
        assert_eq!(hosts[0].port, Some(2222));
        assert_eq!(hosts[1].alias, "gpu-box-1");
        assert_eq!(hosts[2].alias, "gpu-box-2");
    }

    #[test]
    fn parses_add_args_and_round_trips_store_json() {
        let ssh = parse_add_args(&[
            "staging",
            "ssh",
            "deploy@staging.example.com:/srv/web",
            "--port",
            "2200",
            "--url",
            "https://staging.example.com",
            "--local-url",
            "http://localhost:3000",
        ])
        .unwrap();
        assert_eq!(ssh.name, "staging");
        assert_eq!(ssh.local_url.as_deref(), Some("http://localhost:3000"));
        assert_eq!(ssh.preview_url(), Some("https://staging.example.com"));
        assert!(
            ssh.prompt_context()
                .contains("local=http://localhost:3000 vs remote=https://staging.example.com")
        );

        let docker = parse_add_args(&["api-dev", "docker", "my_api:/app", "--url", "http://localhost:8000"]).unwrap();
        assert_eq!(docker.summary(), "docker://my_api:/app");

        let cloud = parse_add_args(&["vllm-prod", "cloud", "runpod", "https://vllm.example.com/v1"]).unwrap();
        assert_eq!(cloud.kind_label(), "cloud");

        let dir = std::env::temp_dir().join(format!("ringo-ws-store-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut store = WorkspaceStore::default();
        store.upsert(ssh.clone()).unwrap();
        store.upsert(docker.clone()).unwrap();
        store.upsert(cloud).unwrap();
        store.save(&dir).unwrap();
        let loaded = WorkspaceStore::load(&dir).unwrap();
        assert_eq!(loaded.targets.len(), 3);
        assert_eq!(loaded.get("staging"), Some(&ssh));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_body_preview_and_title_extraction_work_cleanly() {
        assert_eq!(
            extract_html_title("<html><head><title>  Staging App </title></head></html>").as_deref(),
            Some("Staging App")
        );
        let diff = diff_body_preview("line1\nlocal-banner\nline3", "line1\nprod-banner\nline3", 5);
        assert_eq!(diff.len(), 1);
        assert!(diff[0].contains("L2:"));
        assert!(diff[0].contains("local-banner"));
        assert!(diff[0].contains("prod-banner"));
    }

    #[test]
    fn resolves_saved_before_discovered_and_rejects_reserved_local() {
        assert!(valid_target_name("local").is_err());
        assert!(valid_target_name("bad name!").is_err());
        assert!(valid_target_name("gpu-box_1").is_ok());

        let discovered = DiscoveryReport {
            inside_ssh: None,
            ssh_hosts: vec![DiscoveredSsh {
                alias: "devbox".into(),
                hostname: Some("devbox.example.com".into()),
                user: Some("skyler".into()),
                port: None,
            }],
            containers: vec![DiscoveredContainer {
                runtime: "docker".into(),
                name: "web-ctr".into(),
                image: "node:22".into(),
                status: "Up 2 hours".into(),
                ports: "3000->3000/tcp".into(),
            }],
        };
        let store = WorkspaceStore::default();
        let ctr = resolve_target("web-ctr", &store, &discovered).unwrap();
        assert_eq!(ctr.kind_label(), "docker");
        let ssh = resolve_target("devbox", &store, &discovered).unwrap();
        assert_eq!(ssh.kind_label(), "ssh");
    }

    #[test]
    fn rejects_leading_dash_tokens_and_handles_multibyte_diff_preview() {
        assert!(parse_add_args(&["bad-ctr", "docker", "--format={{.Config}}"]).is_err());
        assert!(parse_add_args(&["bad-ssh", "ssh", "-oProxyCommand=id"]).is_err());
        let probe = probe_target(&WorkspaceTarget {
            name: "bad-ctr".into(),
            kind: TargetKind::Docker {
                container: "--help".into(),
                path: "/workspace".into(),
                user: None,
                preview_url: None,
            },
            local_url: None,
            notes: None,
        });
        assert_eq!(probe.reachable, Some(false));
        assert!(probe.detail.contains("cannot start with `-`"));

        let multi_a = "é".repeat(60); // 120 bytes; byte 100 is mid-char if offset by 1
        let multi_b = format!("a{}", "é".repeat(60));
        let diff = diff_body_preview(&multi_a, &multi_b, 5);
        assert_eq!(diff.len(), 1);
        assert!(diff[0].contains("..."));
    }
}
