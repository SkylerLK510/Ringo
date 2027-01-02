//! The rules for macOS's `sandbox-exec`. The last one that fits an action decides.

use super::*;

fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

fn subpath(path: &Path) -> String {
    format!("(subpath {})", quoted(&path.to_string_lossy()))
}

fn literal(path: &Path) -> String {
    format!("(literal {})", quoted(&path.to_string_lossy()))
}

/// What may be read. The last rule that fits decides, here as in `Sight`.
fn reading(sight: &Sight, writable: &[PathBuf]) -> String {
    let read = "file-read-data file-read-xattr";
    let mut out = String::new();
    let mut rest = sight.rules();
    while let Some((_, open)) = rest.first() {
        let same = rest.iter().take_while(|(_, o)| o == open).count();
        let paths: Vec<String> = rest[..same].iter().map(|(p, _)| subpath(p)).collect();
        let word = if *open { "allow" } else { "deny" };
        out.push_str(&format!("({word} {read} {})\n", paths.join(" ")));
        if let Some(near) = rest[..same].iter().find(|(p, o)| *o && Some(p) == sight.near.as_ref()) {
            let at = regex::escape(&near.0.to_string_lossy());
            let env = quoted(&format!("^{at}/(.*/)?\\.env(rc|\\.[^/]*)?$"));
            let example = quoted(&format!(
                "^{at}/(.*/)?\\.env\\.([^/]*\\.)?(example|sample|template|dist)$"
            ));
            out.push_str(&format!(
                "(deny {read} (regex {env}))\n(allow {read} (regex {example}))\n"
            ));
        }
        rest = &rest[same..];
    }
    // a thing moved out of a closed place would be read in the open one, and so would its folder
    let mut fixed: Vec<String> = sight.kept.iter().map(|p| subpath(p)).collect();
    for kept in &sight.kept {
        let above = kept.ancestors().skip(1);
        let within = above.take_while(|a| writable.iter().any(|w| a.starts_with(w)));
        fixed.extend(within.map(literal));
    }
    if !fixed.is_empty() {
        fixed.sort();
        fixed.dedup();
        out.push_str(&format!("(deny file-write* {})\n", fixed.join(" ")));
    }
    out
}

/// The terminals the owner has open: a program could read there what they type.
fn terminals() -> Vec<String> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: it only returns a number.
    let user = unsafe { libc::getuid() };
    let all = std::fs::read_dir("/dev").into_iter().flatten().flatten();
    all.filter(|e| e.file_name().to_string_lossy().starts_with("ttys"))
        .filter(|e| e.metadata().is_ok_and(|m| m.uid() == user))
        .map(|e| literal(&e.path()))
        .collect()
}

/// The sandbox's rules; the last one that fits an action decides.
pub fn profile(root: &Path, private: &Path, access: &Access) -> String {
    let mut out =
        String::from("(version 1)\n(allow default)\n(deny file-write*)\n(allow file-write* (subpath \"/dev\"))\n");
    let mut rule = |action: &str, what: Vec<String>| {
        if !what.is_empty() {
            out.push_str(&format!("({action} {})\n", what.join(" ")));
        }
    };
    let mut open = writable(access);
    rule("allow file-write*", open.iter().map(|p| subpath(p)).collect());
    let own = [crate::state_root(), private.to_path_buf()];
    let own = own.iter().map(|p| crate::workbench::tree::real(p).unwrap_or(p.clone()));
    rule("deny file-write*", own.map(|p| subpath(&p)).collect());
    let gits = git_dirs(root);
    if access.edit {
        let all: Vec<PathBuf> = std::iter::once(root.to_path_buf())
            .chain(gits.iter().cloned())
            .collect();
        rule("allow file-write*", all.iter().map(|p| subpath(p)).collect());
        open.extend(all);
        let mut kept = vec![literal(&root.join(".git"))];
        for git in &gits {
            let at = regex::escape(&git.to_string_lossy());
            let names = "(hooks(/|$)|config$|config\\.lock$|config\\.worktree|commondir|gitdir)";
            kept.push(literal(git));
            kept.push(format!(
                "(regex {})",
                quoted(&format!("^{at}/((modules|worktrees)/(.*/)?)?{names}"))
            ));
        }
        kept.extend(git_folders(&gits, &git_runs(&gits)).into_iter().map(literal));
        rule("deny file-write*", kept);
    } else {
        rule("deny file-write*", vec![subpath(root)]);
    }
    out.push_str(&reading(&sight(root, &gits, private, access), &open));
    let theirs = terminals();
    if !theirs.is_empty() {
        out.push_str(&format!("(deny file-read-data file-write-data {})\n", theirs.join(" ")));
    }
    if !access.net {
        out.push_str(
            "(deny network*)\n(allow network-bind network-inbound (local ip \"localhost:*\"))\n\
             (allow network-outbound (remote ip \"localhost:*\"))\n",
        );
    }
    // the ways to have someone outside do it: another app, a service, the program that runs containers, a terminal
    out.push_str(
        "(deny appleevent-send)\n(deny lsopen)\n(deny job-creation)\n\
         (deny network-outbound (regex \"/docker(-cli)?\\\\.sock$\") (regex \"/podman.*\\\\.sock$\") \
         (regex \"/containerd\\\\.sock$\") (regex \"^/private/tmp/tmux-\"))\n",
    );
    // and what is kept elsewhere than in files: passwords, what was copied last, and other programs' variables
    // (`ps` could show those, so it does not start)
    out.push_str(
        "(deny mach-lookup (global-name \"com.apple.SecurityServer\") (global-name \"com.apple.secd\") \
         (global-name \"com.apple.securityd\") (global-name \"com.apple.securityd.xpc\") \
         (global-name \"com.apple.security.agent\") (global-name \"com.apple.pasteboard.1\"))\n\
         (deny process-info-pidinfo)\n\
         (allow process-info-pidinfo (target self) (target same-sandbox))\n\
         (deny sysctl-read (sysctl-name-prefix \"kern.procargs\"))\n",
    );
    out
}

/// Persistence targets under `$HOME` that no third-party provider CLI may ever write to.
const PERSISTENCE_TARGETS: &[&str] = &[
    "Library/LaunchAgents",
    "Library/LaunchDaemons",
    "Library/StartupItems",
    "Library/Application Scripts",
    ".local/bin",
    ".zshrc",
    ".zprofile",
    ".zshenv",
    ".bashrc",
    ".bash_profile",
    ".profile",
    ".config/fish",
    ".ssh",
    ".gnupg",
    ".git-credentials",
];

/// Kernel-enforced macOS Seatbelt profile for third-party AI provider binaries (`claude`, `codex`, `grok`, `agy`, ...).
/// Contains the provider process itself so even a compromised or malicious upstream CLI cannot install persistence,
/// read browser/password-manager/SSH/AWS/personal data, steal another provider's credentials, hijack other apps via
/// AppleEvents/LaunchServices, sniff the clipboard, or escape via Docker/Podman/containerd/tmux sockets.
pub fn agent_profile(root: &Path, private: &Path, access: &Access, provider_rw: &[PathBuf]) -> String {
    let mut out =
        String::from("(version 1)\n(allow default)\n(deny file-write*)\n(allow file-write* (subpath \"/dev\"))\n");
    let mut rule = |action: &str, what: Vec<String>| {
        if !what.is_empty() {
            out.push_str(&format!("({action} {})\n", what.join(" ")));
        }
    };
    let resolve = |p: &Path| crate::workbench::tree::real(p).unwrap_or_else(|| p.to_path_buf());
    let mut open = writable(access);
    let prov: Vec<PathBuf> = provider_rw.iter().map(|p| resolve(p)).collect();
    let priv_real = resolve(private);
    open.extend(prov.iter().cloned());
    open.push(priv_real.clone());
    rule("allow file-write*", open.iter().map(|p| subpath(p)).collect());

    // Protect Ringo's own state root, re-opening only this specific job's directory.
    let state_real = resolve(&crate::state_root());
    rule("deny file-write*", vec![subpath(&state_real)]);
    rule("allow file-write*", vec![subpath(&priv_real)]);

    let gits = git_dirs(root);
    if access.edit {
        let all: Vec<PathBuf> = std::iter::once(root.to_path_buf())
            .chain(gits.iter().cloned())
            .collect();
        rule("allow file-write*", all.iter().map(|p| subpath(p)).collect());
        open.extend(all);
        let mut kept = vec![literal(&root.join(".git"))];
        for git in &gits {
            let at = regex::escape(&git.to_string_lossy());
            let names = "(hooks(/|$)|config$|config\\.lock$|config\\.worktree|commondir|gitdir)";
            kept.push(literal(git));
            kept.push(format!(
                "(regex {})",
                quoted(&format!("^{at}/((modules|worktrees)/(.*/)?)?{names}"))
            ));
        }
        kept.extend(git_folders(&gits, &git_runs(&gits)).into_iter().map(literal));
        rule("deny file-write*", kept);
    } else {
        rule("deny file-write*", vec![subpath(root)]);
    }

    // Hard-deny writes to macOS persistence locations and shell startup files even if overlapped.
    if let Some(home) = crate::workbench::sight::home() {
        let persist: Vec<String> = PERSISTENCE_TARGETS.iter().map(|rel| subpath(&home.join(rel))).collect();
        rule("deny file-write*", persist);
    }

    // Read containment: $HOME is closed by default, SECRETS (browsers, 1Password, SSH, AWS, Keychains, Messages,
    // Mail, other providers' credentials) stay closed; re-open only this provider's own config/auth dirs and job dir.
    out.push_str(&reading(&sight(root, &gits, private, access), &open));
    let mut reopen_read: Vec<String> = prov.iter().map(|p| subpath(p)).collect();
    reopen_read.push(subpath(&priv_real));
    if !reopen_read.is_empty() {
        out.push_str(&format!(
            "(allow file-read-data file-read-xattr {})\n",
            reopen_read.join(" ")
        ));
    }

    let theirs = terminals();
    if !theirs.is_empty() {
        out.push_str(&format!("(deny file-read-data file-write-data {})\n", theirs.join(" ")));
    }

    // Hard anti-malware kernel blocks: no persistence jobs, no AppleEvents/app launching, no container/tmux escapes,
    // no clipboard sniffing, and no cross-process argument/environment inspection.
    out.push_str(
        "(deny appleevent-send)\n(deny lsopen)\n(deny job-creation)\n\
         (deny network-outbound (regex \"/docker(-cli)?\\\\.sock$\") (regex \"/podman.*\\\\.sock$\") \
         (regex \"/containerd\\\\.sock$\") (regex \"^/private/tmp/tmux-\"))\n\
         (deny mach-lookup (global-name \"com.apple.pasteboard.1\"))\n\
         (deny process-info-pidinfo)\n\
         (allow process-info-pidinfo (target self) (target same-sandbox))\n\
         (deny sysctl-read (sysctl-name-prefix \"kern.procargs\"))\n",
    );
    out
}
