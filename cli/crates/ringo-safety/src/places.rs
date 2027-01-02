//! Where people keep keys, passwords and histories, below a home folder.
use regex::Regex;
use std::path::Path;
use std::sync::LazyLock;

/// Keys, passwords, histories and conversations. Closed also inside a folder that is open, unless they are what was
/// opened: a yes to a folder is not a yes to these.
pub const SECRETS: &[&str] = &[
    ".age",
    ".android/adbkey",
    ".authinfo",
    ".authinfo.gpg",
    ".aws",
    ".azure",
    ".bash_history",
    ".boto",
    ".cache/BraveSoftware",
    ".cache/chromium",
    ".cache/google-chrome",
    ".cache/huggingface/stored_tokens",
    ".cache/huggingface/token",
    ".cache/mozilla",
    ".cache/thunderbird",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".claude.json",
    ".claude/.credentials.json",
    ".claude/history.jsonl",
    ".claude/projects",
    ".codex/auth.json",
    ".codex/history.jsonl",
    ".codex/sessions",
    ".composer/auth.json",
    ".config/1Password",
    ".config/Bitwarden",
    ".config/BraveSoftware",
    ".config/age",
    ".config/chromium",
    ".config/claude",
    ".config/codex",
    ".config/gcloud",
    ".config/gemini",
    ".config/gh",
    ".config/git/credentials",
    ".config/google-chrome",
    ".config/grok",
    ".config/hub",
    ".config/microsoft-edge",
    ".config/op",
    ".config/rclone",
    ".config/sops",
    ".config/vivaldi",
    ".docker",
    ".electrum",
    ".gem/credentials",
    ".gemini/oauth_creds.json",
    ".git-credentials",
    ".gnupg",
    ".grok",
    ".kube",
    ".local/share/gem/credentials",
    ".local/share/keyrings",
    ".mozilla",
    ".my.cnf",
    ".mysql_history",
    ".netrc",
    ".node_repl_history",
    ".password-store",
    ".pgpass",
    ".psql_history",
    ".pypirc",
    ".python_history",
    ".s3cfg",
    ".ssh",
    ".terraform.d/credentials.tfrc.json",
    ".vault-token",
    ".zsh_history",
    ".zsh_sessions",
    "Library/Accounts",
    "Library/Application Scripts",
    "Library/Application Support/1Password",
    "Library/Application Support/AddressBook",
    "Library/Application Support/Arc",
    "Library/Application Support/Bitwarden",
    "Library/Application Support/BraveSoftware",
    "Library/Application Support/CallHistoryDB",
    "Library/Application Support/Chromium",
    "Library/Application Support/Electrum",
    "Library/Application Support/Exodus",
    "Library/Application Support/Firefox",
    "Library/Application Support/Google/Chrome",
    "Library/Application Support/KeePassXC",
    "Library/Application Support/Microsoft Edge",
    "Library/Application Support/MobileSync",
    "Library/Application Support/Vivaldi",
    "Library/Application Support/com.operasoftware.Opera",
    "Library/Caches/Arc",
    "Library/Caches/BraveSoftware",
    "Library/Caches/Firefox",
    "Library/Caches/Google/Chrome",
    "Library/Caches/Mozilla",
    "Library/Caches/Vivaldi",
    "Library/Caches/com.apple.Safari",
    "Library/Caches/com.operasoftware.Opera",
    "Library/Calendars",
    "Library/Contacts",
    "Library/Cookies",
    "Library/Keychains",
    "Library/LaunchAgents",
    "Library/LaunchDaemons",
    "Library/Mail",
    "Library/Messages",
    "Library/Photos",
    "Library/Safari",
    "_netrc",
];

/// Settings of tools in which some people keep a password. Such a one is closed when it has one in it.
pub const SETTINGS: &[&str] = &[
    ".bundle/config",
    ".cargo/config",
    ".cargo/config.toml",
    ".condarc",
    ".config/npm/npmrc",
    ".config/pip/pip.conf",
    ".config/uv/uv.toml",
    ".curlrc",
    ".gemrc",
    ".gradle/gradle.properties",
    ".gradle/init.gradle",
    ".gradle/init.gradle.kts",
    ".m2/settings.xml",
    ".npmrc",
    ".nuget/NuGet/NuGet.Config",
    ".pip/pip.conf",
    ".wgetrc",
    ".yarnrc",
    ".yarnrc.yml",
    "Library/Application Support/pip/pip.conf",
];

/// Whether a path written relative to a home folder (from a command line, where `HOME` may be unset and case may vary)
/// names a secret location. Collapses `.` and `..` before matching so `a/../gh` still matches `.config/gh`.
pub fn is_secret_rel(rel: &str, home: Option<&Path>) -> bool {
    let mut parts: Vec<String> = Vec::new();
    for seg in rel.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s.to_ascii_lowercase()),
        }
    }
    if parts.is_empty() {
        return false;
    }
    let normalized = parts.join("/");
    let path = Path::new(&normalized);
    if SECRETS.iter().any(|s| path.starts_with(s.to_ascii_lowercase())) && !is_public_key(path) {
        return true;
    }
    home.is_some_and(|home| {
        let joined = home.join(rel);
        SETTINGS
            .iter()
            .any(|name| normalized.eq_ignore_ascii_case(name) && holds_a_secret(&joined))
    })
}

/// Whether a path is a key, a password or a history below this home folder, or lies among them.
pub fn is_secret_below(home: &Path, path: &Path) -> bool {
    path.strip_prefix(home).is_ok_and(|p| {
        is_listed(p, SECRETS) && !is_public_key(path)
            || SETTINGS.iter().any(|name| p == Path::new(name)) && holds_a_secret(path)
    })
}

/// Whether a path below the home folder is on the list, or in a folder that is.
pub fn is_listed(path: &Path, list: &[&str]) -> bool {
    list.iter().any(|s| path.starts_with(s))
}

/// Whether it is the half of an SSH key that is no secret.
pub fn is_public_key(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "pub") && path.parent().is_some_and(|d| d.ends_with(".ssh"))
}

/// Whether a settings file has something in it that looks like a password or a token.
pub fn holds_a_secret(path: &Path) -> bool {
    static SIGNS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"_auth|passw|token|secret|credential|api[_-]?key|://[^/\s:@]+:[^/\s@]+@").expect("a regex")
    });
    // what cannot be read here is no use to a tool either
    std::fs::read(path).is_ok_and(|b| SIGNS.is_match(&String::from_utf8_lossy(&b).to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_place_is_known_by_its_real_path_and_by_how_it_is_written() {
        let home = Path::new("/home/me");
        assert!(is_secret_below(home, Path::new("/home/me/.ssh/id_ed25519")));
        assert!(!is_secret_below(home, Path::new("/home/me/.ssh/id_ed25519.pub")));
        assert!(!is_secret_below(home, Path::new("/home/me/work/.ssh.md")));
        assert!(is_secret_rel(".config/foo/../gh/hosts.yml", None));
        assert!(is_secret_rel(".AWS\\credentials", None));
        assert!(is_secret_rel(
            "Library/Application Support/Google/Chrome/Default/Cookies",
            None
        ));
        assert!(is_secret_rel("Library/Application Support/1Password/data.sqlite", None));
        assert!(is_secret_rel("Library/LaunchAgents/com.evil.plist", None));
        assert!(is_secret_rel("Library/Messages/chat.db", None));
        assert!(!is_secret_rel(".config/fish/config.fish", None));
        assert!(!is_secret_rel("", None));
    }

    #[test]
    fn a_settings_file_counts_only_with_a_secret_in_it() {
        let home = std::env::temp_dir().join(format!("ringo-safety-places-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        for (text, secret) in [("registry=https://x.test\n", false), ("//x.test/:_authToken=y\n", true)] {
            std::fs::write(home.join(".npmrc"), text).unwrap();
            assert_eq!(is_secret_rel(".npmrc", Some(&home)), secret);
            assert_eq!(is_secret_below(&home, &home.join(".npmrc")), secret);
        }
        assert!(!is_secret_rel(".npmrc", None));
        std::fs::remove_dir_all(home).unwrap();
    }
}
