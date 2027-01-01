//! What may hold a credential: a variable's name, a line of text, a command.
use crate::escapes::plain;
use crate::places::is_secret_rel;
use regex::Regex;
use std::path::Path;
use std::sync::LazyLock;

/// What stands for a line of a command that may hold a credential.
pub const HIDDEN: &str = "[a line that may hold a credential was left out]";

/// Whether a variable looks like a secret, by its name or because it holds an address with a password in it.
pub fn looks_secret(name: &str, value: &str) -> bool {
    let name = name.to_ascii_uppercase();
    ["KEY", "SECRET", "TOKEN", "PASS", "_PWD", "CREDENTIAL"]
        .iter()
        .any(|s| name.contains(s))
        || value
            .split_once("://")
            .and_then(|(_, rest)| rest.split('/').next()?.rsplit_once('@'))
            .is_some_and(|(user, _)| user.contains(':'))
}

fn is_secret_name(name: &str) -> bool {
    let small = name.to_ascii_lowercase();
    // counters and loop variables are called these; with a prefix they are not
    if matches!(small.as_str(), "pass" | "pwd" | "oldpwd" | "pat") || matches!(name, "key" | "k") {
        return false;
    }
    [
        "password",
        "passwd",
        "passphrase",
        "secret",
        "credential",
        "apikey",
        "authtoken",
        "accesstoken",
        "refreshtoken",
        "idtoken",
        "csrftoken",
        "bearer",
        "authorization",
        "privkey",
    ]
    .iter()
    .any(|s| small.contains(s))
        || small.split('_').any(|s| {
            matches!(
                s,
                "token" | "pass" | "pwd" | "pw" | "key" | "creds" | "auth" | "pat" | "dsn"
            )
        })
}

/// What the keys of well-known services start with.
const KEYS: &[&str] = &[
    "AIza",
    "AKIA",
    "ASIA",
    "dop_v1_",
    "ghp_",
    "gho_",
    "ghr_",
    "ghs_",
    "ghu_",
    "github_pat_",
    "glpat-",
    "lin_api_",
    "npm_",
    "ntn_",
    "rk_live_",
    "rk_test_",
    "shpat_",
    "sk-",
    "sk_live_",
    "sk_test_",
    "whsec_",
    "xapp-",
    "xoxa-",
    "xoxb-",
    "xoxp-",
    "xoxr-",
    "xoxs-",
];

/// Whether a word is a key of a well-known service: how it starts, and enough after that.
pub fn is_known_key(word: &str) -> bool {
    let after = |start: &str| word.strip_prefix(start);
    KEYS.iter()
        .filter_map(|k| after(k))
        .any(|rest| rest.len() >= 12 && rest.bytes().any(|b| b.is_ascii_digit()))
        || ["hf_", "gsk_"]
            .iter()
            .filter_map(|k| after(k))
            .any(|rest| rest.len() >= 20 && rest.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// Whether a line has a word that looks like a key, or gives one a short name of a secret (`DB_PASS=`).
fn looks_like_key(line: &str) -> bool {
    static KEY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r#"_KEY"|_(?:KEY|PASS|PWD|PW|PAT|DSN|CREDS|AUTH)["']?\s*[:=]"#,
            r#"|_(?:pass|pwd|pw|pat|dsn)["']?\s*[:=]|(?i-u:;\s*pwd\s*=)"#,
            r"|\bglpat-|\bgh[usr]_[A-Za-z0-9]+|\b[rs]k_(?:live|test)_|\bwhsec_|\bdop_v1_|\bshpat_",
            r"|\bnpm_[A-Za-z0-9]{20,}|\bhf_[A-Za-z0-9]{20,}|\bAIza[0-9A-Za-z_-]{20,}|\bASIA[0-9A-Z]{16}\b",
            r"|\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}"
        ))
        .expect("a regex")
    });
    KEY.is_match(line)
        || line
            .split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-'))
            .any(is_known_key)
        || line
            .to_lowercase()
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
            .any(|word| word.starts_with("sk-"))
        || line
            .split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-' | '+' | '='))
            .any(|word| {
                let has = |of: fn(&u8) -> bool| word.as_bytes().iter().any(of);
                word.len() >= 32
                    && has(u8::is_ascii_uppercase)
                    && has(u8::is_ascii_lowercase)
                    && has(u8::is_ascii_digit)
            })
}

/// Whether a line may hold a credential: it names one, or has a word that looks like a key. For commands and for what
/// they print alike.
pub fn may_hold_secret(line: &str) -> bool {
    let lower = line.to_lowercase();
    let after = |name: &str, bad: fn(char) -> bool| {
        let next = |(at, _): (usize, &str)| lower[at + name.len()..].chars().next();
        lower.match_indices(name).any(|m| !next(m).is_some_and(bad))
    };
    let names = [
        "secret",
        "passw",
        "api_key",
        "apikey",
        "api-key",
        "authorization",
        "bearer",
        "private_key",
        "private key",
        "credential",
        "ghp_",
        "gho_",
        "github_pat_",
        "xox",
        "akia",
    ];
    names.iter().any(|name| lower.contains(name))
        || lower.split_whitespace().any(|w| matches!(w, "-u" | "--user" | "--proxy-user" | "--pass"))
            && lower.contains("curl ")
        || lower.contains("--user=")
        || after("token", |c| c == 's') // "max_tokens" counts tokens
        || lower.split("://").skip(1).any(|url| url.split(['/', ' ', '"', '\'']).next().is_some_and(|h| h.contains('@')))
        || looks_like_key(line)
}

/// A command without the lines that may hold a credential; empty when that leaves nothing. A turn's steps already told
/// the start of some commands; this is the whole of every one, so it does not start with those.
pub fn without_secrets(command: &str) -> String {
    // The body of a key or a continued assignment need not look sensitive on its own.
    if command.contains("PRIVATE KEY-----") {
        return String::new();
    }
    if !command.lines().any(may_hold_secret) {
        return command.to_string();
    }
    let mut continued = false;
    let lines: Vec<&str> = command
        .lines()
        .map(|l| {
            let hide = continued || may_hold_secret(l);
            continued = hide && l.ends_with('\\');
            if hide { HIDDEN } else { l }
        })
        .collect();
    match lines.iter().all(|l| *l == HIDDEN || l.trim().is_empty()) {
        true => String::new(),
        false => lines.join("\n"),
    }
}

/// A text without the lines that may hold a credential, and without colours, which can split a name; empty when that
/// leaves nothing. A value on the lines after its name goes too.
pub fn text_without_secrets(text: &str) -> String {
    let text = plain(text);
    // the body of a key need not look like one
    if text.contains("PRIVATE KEY-----") || text.contains("PRIVATE KEY BLOCK-----") {
        return String::new();
    }
    let mut continued = false;
    let mut block_indent: Option<usize> = None;
    let lines: Vec<&str> = text
        .lines()
        .map(|line| {
            let named = may_hold_secret(line);
            let blank = line.trim().is_empty();
            let indent = indent_of(line);
            let in_block = block_indent.is_some_and(|base| blank || indent > base);
            let hide = continued || in_block || named;
            if !in_block {
                block_indent = None;
            }
            // a value may be on the line(s) after its name
            let end = line.trim_end();
            let opens = opens_value(end);
            if named && opens {
                block_indent = Some(block_indent.map_or(indent, |b| b.min(indent)));
            }
            continued = hide && end.ends_with('\\') || named && opens;
            if hide { HIDDEN } else { line }
        })
        .collect();
    match lines.iter().all(|l| *l == HIDDEN || l.trim().is_empty()) {
        true => String::new(),
        false => lines.join("\n"),
    }
}

/// The same for what a person or an agent wrote. A line that only speaks of a token or a password stays: here a line
/// goes for a value it seems to hold, not for a name in it.
pub fn words_without_secrets(text: &str) -> String {
    static GIVEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r#"(?i-u:\b[a-z0-9_-]*(?:passw(?:or)?d|passphrase|passcode|secret|token|api[ _-]?key|credentials?|private[ _-]?key)"#,
            r#"["'`*]*\s*(?:[:=]+|\bis\b:?)\s*["'`*]*)[^\s"'`*]{4,}"#,
            r"|(?i-u:\b(?:bearer|basic)\s+[a-z0-9._~+/=-]{12,})|://[^/\s:@]+:[^/\s@]+@"
        ))
        .expect("a regex")
    });
    // the name at the end of a line, and its value on the next
    static OPENS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r#"(?i-u:\b[a-z0-9_-]*(?:passw(?:or)?ds?|passphrase|passcode|secrets?|token|api[ _-]?keys?|credentials?|private[ _-]?key)"#,
            r#"["'`*]*\s*(?:[:=]+|\bis\b:?)\s*["'`*]*(?:[|>][-+0-9]*)?)\s*$"#,
        ))
        .expect("a regex")
    });
    let text = plain(text);
    if text.contains("PRIVATE KEY-----") || text.contains("PRIVATE KEY BLOCK-----") {
        return HIDDEN.into();
    }
    let mut awaited = false;
    let mut block: Option<usize> = None;
    let lines: Vec<&str> = text
        .lines()
        .map(|line| {
            // an empty line or the fence of a block of code can stand between a name and its value
            let between = line.trim().is_empty() || line.trim_start().starts_with("```");
            let indent = indent_of(line);
            let in_block = block.is_some_and(|base| between || indent > base);
            if !in_block && !between {
                block = None;
            }
            let given = looks_like_key(line) || GIVEN.is_match(line);
            let hide = given || !between && (awaited || in_block);
            awaited = awaited && between || hide && line.trim_end().ends_with('\\');
            if OPENS.is_match(line) {
                awaited = true;
                block = Some(block.map_or(indent, |base| base.min(indent)));
            }
            if hide { HIDDEN } else { line }
        })
        .collect();
    lines.join("\n")
}

/// Whether `line` (already trimmed on the right) opens a value continued on following lines.
fn opens_value(end: &str) -> bool {
    if end.ends_with([':', '=']) {
        return true;
    }
    // YAML block scalars: `: |`, `: |-`, `: |+`, `: |2-`, `: >`, `: >-`, `: >+`, etc.
    end.rsplit_once(':').is_some_and(|(_, tail)| {
        let tail = tail.trim();
        let mut chars = tail.chars();
        matches!(chars.next(), Some('|' | '>')) && chars.all(|c| matches!(c, '-' | '+' | '0'..='9'))
    })
}

/// Leading whitespace width of a line (tabs count as 4 spaces for relative indentation).
fn indent_of(line: &str) -> usize {
    line.chars()
        .take_while(|c| matches!(*c, ' ' | '\t'))
        .map(|c| if c == '\t' { 4 } else { 1 })
        .sum()
}

/// Commands that print a credential as such, whatever they print it as: parts of them, in small letters.
const PRINTERS: &[&str] = &[
    "aws configure export-credentials",
    "aws configure get aws_secret",
    "assume-role",
    "auth token",
    "az keyvault secret show",
    "config view --raw",
    "credential fill",
    "dump-keychain",
    "env::vars",
    "dumps(dict(os.environ",
    "dumps(os.environ",
    "find-generic-password",
    "find-internet-password",
    "get-access-token",
    "get-login-password",
    "get-secret-value",
    "get-session-token",
    "log(process.env)",
    "op item get",
    "op read",
    "pass show",
    "print(dict(os.environ",
    "print(os.environ)",
    "print-access-token",
    "print-identity-token",
    "process.env))",
    "secret-tool lookup",
    "show-token",
    "sops --decrypt",
    "sops -d",
    "sops decrypt",
    "stringify(process.env",
    "vault kv get",
    "vault read",
    "with-decryption",
];

/// Whether a command shows the environment or a variable that by its name is a secret, names a file that holds secrets,
/// or is one of the `PRINTERS`: what those print need not look like it.
pub fn may_print_secrets(command: &str, home: Option<&Path>) -> bool {
    // `.env(` is a call in a program, and `\` (or PowerShell `` ` ``) at the end of a line goes on with the command
    let command = command
        .replace("\\\r\n", " ")
        .replace("\\\n", " ")
        .replace("`\r\n", " ")
        .replace("`\n", " ")
        .replace(".env(", ".call(");
    let small = command.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ");
    PRINTERS.iter().any(|p| small.contains(p))
        || command
            .split([';', '|', '&', '\n'])
            .any(|part| shows_env(part) || shows_secret_variable(part))
        || command
            .split(|c: char| c.is_whitespace() || "'\"`=;|&()<>{}[],@:".contains(c))
            .any(|word| names_secret_file(word, home))
}

/// The last name of a path, on whichever system.
fn base(word: &str) -> &str {
    word.rsplit(['/', '\\']).next().unwrap_or(word)
}

/// Whether one command shows the environment, also behind another one (`sudo env`, `docker exec box env`).
fn shows_env(part: &str) -> bool {
    let words: Vec<&str> = part
        .split(|c: char| c.is_whitespace() || "()`{}'\"".contains(c))
        .filter(|w| !w.is_empty() && !matches!(*w, "$" | "@"))
        .take_while(|w| !w.starts_with('#'))
        .collect();
    let opens = |i: usize| {
        let leads = [
            "!", "then", "do", "else", "if", "while", "command", "builtin", "-c", "-lc", "/c", "/k",
        ];
        i == 0 || leads.contains(&words[i - 1])
    };
    words.iter().enumerate().any(|(i, word)| {
        let rest = &words[i + 1..];
        match base(word).to_ascii_lowercase().as_str() {
            "env" | "env.exe" => runs_nothing(rest),
            "set" => {
                // `cmd /c set PREFIX` dumps every variable starting with PREFIX on Windows
                let cmd_prefix = i >= 2
                    && matches!(base(words[i - 2]).to_ascii_lowercase().as_str(), "cmd" | "cmd.exe")
                    && matches!(words[i - 1].to_ascii_lowercase().as_str(), "/c" | "/k")
                    && rest.len() == 1
                    && !rest[0].contains('=');
                opens(i)
                    && !rest.iter().any(|w| w.starts_with(['-', '+']) || w.contains('='))
                    && (runs_nothing(rest) || cmd_prefix)
            }
            "export" | "declare" | "typeset" | "readonly" => {
                // `-p NAME` shows that one
                let shows = rest.iter().any(|w| w.starts_with('-') && w.contains('p'));
                opens(i) && !rest.iter().any(|w| w.contains('=')) && (shows || runs_nothing(rest))
            }
            // PowerShell's drive of variables
            "gci" | "get-childitem" | "dir" | "ls" | "gi" | "get-item" | "gc" | "get-content" | "cat" | "type" => {
                rest.iter().any(|w| w.to_ascii_lowercase().starts_with("env:"))
            }
            _ => false,
        }
    })
}

/// Whether nothing but options, variables and redirections, with what belongs to them, is in these words.
fn runs_nothing(words: &[&str]) -> bool {
    let mut words = words.iter();
    while let Some(word) = words.next() {
        let short = word.starts_with('-') && !word.starts_with("--");
        if matches!(*word, "--unset" | "--chdir") || short && word.ends_with(['u', 'C']) || word.ends_with(['<', '>']) {
            words.next();
        } else if !(word.starts_with('-') || word.contains(['=', '<', '>'])) {
            return false;
        }
    }
    true
}

/// Whether one command prints a variable whose name says that it is a secret: `echo $DB_PASS`. Not one that only asks
/// whether it is set (`${DB_PASS:+yes}`) or how long it is.
fn shows_secret_variable(part: &str) -> bool {
    static VARIABLE: LazyLock<Regex> = LazyLock::new(|| {
        // Presence checks (`:+` / `+`) only suppress output inside braces (`${VAR:+yes}`), never `$VAR+suffix`.
        Regex::new(
            r"(?i-u)(?:\$\{!?(?:env:)?([a-z_][a-z0-9_]*)(:?\+)?|\$(?:env:)?([a-z_][a-z0-9_]*)|%([a-z_][a-z0-9_]*)[%:])",
        )
        .expect("a regex")
    });
    static ENV_ACCESS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?i-u)(?:process\.env(?:\.([a-z_][a-z0-9_]*)|\[["']([a-z_][a-z0-9_]*)["']\])|os\.environ(?:\.get\(\s*|\[\s*)["']([a-z_][a-z0-9_]*)["']|os\.getenv\(\s*["']([a-z_][a-z0-9_]*)["']|env::var\(\s*["']([a-z_][a-z0-9_]*)["']|\benv\[\s*["']([a-z_][a-z0-9_]*)["']\s*\]|\benv\.([a-z_][a-z0-9_]*))"#,
        )
        .expect("a regex")
    });
    let words: Vec<&str> = part
        .split(|c: char| c.is_whitespace() || "()`{}'\"".contains(c))
        .collect();
    let prints = |w: &&str| {
        let name = base(w).to_ascii_lowercase();
        matches!(
            name.as_str(),
            "echo"
                | "printf"
                | "print"
                | "puts"
                | "write-output"
                | "write-host"
                | "console.log"
                | "console.error"
                | "console.warn"
                | "process.stdout.write"
        )
    };
    let trimmed = part.trim().trim_matches(['"', '\'']);
    let bare = trimmed.to_ascii_lowercase().starts_with("$env:") && !part.contains('=');
    let here_string = part.contains("<<<");
    let prints_part = bare || here_string || words.iter().any(prints);
    let has_jq = words.iter().any(|w| base(w).eq_ignore_ascii_case("jq"));
    let prints_env_access = ENV_ACCESS.captures_iter(part).any(|c| {
        (1..=7).any(|i| {
            c.get(i).is_some_and(|m| {
                let name = m.as_str();
                (if i == 7 { has_jq } else { prints_part }) && is_secret_name(name)
            })
        })
    });
    prints_env_access
        || prints_part
            && VARIABLE.captures_iter(part).any(|c| {
                let name = c
                    .get(1)
                    .or_else(|| c.get(3))
                    .or_else(|| c.get(4))
                    .map_or("", |m| m.as_str());
                let presence = c.get(1).is_some() && c.get(2).is_some();
                !presence && is_secret_name(name)
            })
}

/// Whether a word of a command is the name of a file that holds secrets, however its folder is spelled: by `~`, `..`,
/// a variable, a drive, or another home than this one.
fn names_secret_file(word: &str, home: Option<&Path>) -> bool {
    let word = word.replace('\\', "/");
    let name = base(&word).to_ascii_lowercase();
    let trimmed = [".bak", ".old", ".orig", ".backup"]
        .iter()
        .find_map(|s| name.strip_suffix(s))
        .unwrap_or(&name);
    let settings = [
        "",
        "json",
        "yaml",
        "yml",
        "toml",
        "ini",
        "txt",
        "conf",
        "cfg",
        "properties",
        "tfvars",
    ];
    let is_secret_settings = |candidate: &str| {
        let parts: Vec<&str> = candidate.split('.').collect();
        let named = matches!(
            parts[0],
            "secret" | "secrets" | "credential" | "credentials" | "passwords"
        );
        named
            && match parts.as_slice() {
                [_] => true,
                [_, ext] => settings.contains(ext),
                [_, env, ext] => {
                    matches!(
                        *env,
                        "local" | "dev" | "prod" | "production" | "staging" | "stage" | "test"
                    ) && settings.contains(ext)
                }
                _ => false,
            }
    };
    if matches!(
        name.as_str(),
        "printenv" | "printenv.exe" | "environ" | ".npmrc" | ".htpasswd"
    ) || name.starts_with(".env")
        || name.ends_with(".env") && !matches!(name.as_str(), "process.env" | "import.meta.env")
        || is_secret_settings(trimmed)
        || {
            let lower = word.to_ascii_lowercase();
            lower.ends_with("/etc/shadow") || lower.ends_with("/etc/gshadow")
        }
    {
        return true;
    }
    // every place the list has below a home starts with one of these (case-insensitively on macOS/Windows)
    let mut starts = word
        .char_indices()
        .filter(|(i, _)| *i == 0 || word.as_bytes()[i - 1] == b'/')
        .map(|(i, _)| &word[i..])
        .filter(|below| {
            below.starts_with(['.', '_']) || below.get(..8).is_some_and(|b| b.eq_ignore_ascii_case("library/"))
        });
    starts.any(|below| is_secret_rel(below, home))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Keys are put together here so that no scanner takes this file for a leak.
    fn keys() -> Vec<String> {
        [
            ("glpat", "-hunter2value1234"),
            ("ghu", "_hunter2value1234"),
            ("npm", "_hunter2value1234"),
            ("lin", "_api_hunter2value1234"),
            ("whsec", "_hunter2value1234"),
            ("xapp", "-1-hunter2value1234"),
            ("sk", "_test_hunter2value1234"),
            ("ASIA", "IOSFODNN7EXAMPLE"),
            ("gsk", "_hunter2value12345678901"),
        ]
        .map(|(start, rest)| format!("{start}{rest}"))
        .to_vec()
    }

    #[test]
    fn commands_output_and_connectors_know_the_same_keys() {
        for key in keys() {
            assert!(is_known_key(&key), "{key}");
            for line in [
                format!("deploy {key} now"),
                format!("deploy --with={key}"),
                format!("X='{key}'"),
            ] {
                assert_eq!(without_secrets(&format!("cd app\n{line}")), format!("cd app\n{HIDDEN}"));
                assert_eq!(
                    text_without_secrets(&format!("a\n{line}\nb")),
                    format!("a\n{HIDDEN}\nb")
                );
            }
        }
        for word in [
            "npm_config_cache",
            "sk-learn",
            "ASIAN",
            "ntn_",
            "whsec_test",
            "hf_hub_download",
        ] {
            assert!(!is_known_key(word), "{word}");
        }
    }

    #[test]
    fn a_command_that_sets_a_secret_by_its_short_name_is_left_out() {
        for line in [
            "DB_PASS=hunter2 make",
            "export X_AUTH=hunter2",
            "PGPASS=1 MY_PAT=hunter2 run",
        ] {
            assert_eq!(without_secrets(line), "", "{line}");
        }
        for line in ["PWD=/work make", "sort_key=name run", "npm_config_cache=/tmp/x npm ci"] {
            assert_eq!(without_secrets(line), line);
        }
    }

    #[test]
    fn a_value_on_the_lines_after_its_name_goes_too() {
        for (text, want) in [
            ("password:\n  hunter2\nthanks", format!("password:\n{HIDDEN}\nthanks")),
            (
                "The API key is\n\nhunter2\nok",
                format!("The API key is\n\n{HIDDEN}\nok"),
            ),
            (
                "token:\n```\nhunter2\n```\nok",
                format!("token:\n```\n{HIDDEN}\n```\nok"),
            ),
            (
                "secret: |\n  hunter\n  2\nport: 1",
                format!("secret: |\n{HIDDEN}\n{HIDDEN}\nport: 1"),
            ),
        ] {
            assert_eq!(words_without_secrets(text), want);
        }
    }

    #[test]
    fn words_that_only_speak_of_a_secret_stay() {
        for line in [
            "How many tokens did the token budget take?",
            "Rotate the password and the API key tomorrow.",
            "The secret is in the vault.\nIs the token OK?",
        ] {
            assert_eq!(words_without_secrets(line), line);
        }
        for line in [
            "my password is hunter2",
            "Passwort? password: hunter2",
            "api key = hunter2",
            "use `token`: hunter2",
            "it is at postgres://bob:hunter2@db/x",
            "send Authorization: Bearer hunter2hunter2",
        ] {
            assert_eq!(
                words_without_secrets(&format!("a\n{line}\nb")),
                format!("a\n{HIDDEN}\nb"),
                "{line}"
            );
        }
        for key in keys() {
            assert_eq!(words_without_secrets(&format!("take {key}, please")), HIDDEN);
        }
    }

    #[test]
    fn an_unfinished_escape_code_does_not_hide_the_lines_after_it() {
        assert_eq!(text_without_secrets("a\x1b]0;x\n1 failed"), "a0;x\n1 failed");
        assert_eq!(
            text_without_secrets("pass\x1b]0;x\x07word: y\n1 failed"),
            format!("{HIDDEN}\n1 failed")
        );
    }

    #[test]
    fn commands_that_print_secrets_are_known_without_a_home_folder() {
        for command in [
            "env",
            "cat .env",
            "cat ~/.aws/credentials",
            "echo $DB_PASS",
            "gh auth token",
        ] {
            assert!(may_print_secrets(command, None), "{command}");
        }
        for command in [
            "env FOO=1 make",
            "cat src/env.rs",
            "cat ~/.ssh/id_ed25519.pub",
            "echo $HOME",
        ] {
            assert!(!may_print_secrets(command, None), "{command}");
        }
    }
}
