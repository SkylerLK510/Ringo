//! Claude Code hooks that `ringo compaction-hook <mode>` serves, passed to a turn with `--settings`:
//! - `session-start-compact`: after a compaction (`SessionStart`, matcher `compact`) puts the owner's rules and the
//!   rest of the session's `StateLedger` brief back into the context.
//! - `post-tool-fold`: when a command's output (`PostToolUse`, matcher `Bash`) is longer than the owner's limit,
//!   saves it whole under `tool_spill/` in the turn's own folder, which no other turn is let into, and gives the agent its head, its tail and that path. Only
//!   `Bash`: `updatedToolOutput` must have the tool's own shape, and folding a `Read` would fold the saved file too.

use crate::state_ledger::{StateLedger, xml_escape};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// The most Claude Code takes from a hook as context (10,000 characters; bytes are never fewer). Past it, the agent
/// gets a file path and a short preview instead.
const CONTEXT_BYTES: usize = 10_000;
/// How many saved outputs a turn keeps, the newest.
const SPILL_FILES: usize = 100;
const USAGE: &str = "usage: ringo compaction-hook session-start-compact --dir DIR [--repo DIR]\n       \
                     ringo compaction-hook post-tool-fold --dir DIR --max-bytes N";

/// A number of bytes as the owner or a hook command gave it. Empty or unset: none.
pub fn fold_bytes(value: Option<&str>) -> Result<Option<usize>, String> {
    match value.map(str::trim).filter(|v| !v.is_empty()) {
        None => Ok(None),
        Some(v) => match v.parse::<usize>() {
            Ok(n) if n > 0 => Ok(Some(n)),
            _ => Err(format!("'{v}' is not a positive number of bytes")),
        },
    }
}

/// Adds the hooks to a turn's `--settings`: the brief after a compaction when `brief`, the folding of long output
/// when `fold` gives a limit. With neither, `settings` is left as it was. Only for a turn that runs hooks.
pub fn add_claude_hooks(
    settings: &mut Value,
    asker: &Path,
    session_dir: &Path,
    turn_dir: &Path,
    repo: &Path,
    brief: bool,
    fold: Option<usize>,
) -> io::Result<()> {
    // `args` makes Claude Code start the program itself, with no shell, so no path needs quoting on any system.
    let hook = |matcher: &str, mode: &str, dir: &Path, flag: &str, value: String| {
        json!([{"matcher": matcher, "hooks": [{"type": "command", "command": asker,
            "args": ["compaction-hook", mode, "--dir", dir, flag, value]}]}])
    };
    if brief {
        let repo = repo.to_string_lossy().into_owned();
        settings["hooks"]["SessionStart"] = hook("compact", "session-start-compact", session_dir, "--repo", repo);
    }
    if let Some(limit) = fold {
        let spill = private_spill_dir(turn_dir)?;
        settings["hooks"]["PostToolUse"] = hook("Bash", "post-tool-fold", turn_dir, "--max-bytes", limit.to_string());
        // the saved output is outside the turn's folder, and the agent must be able to read it in this same turn
        settings["permissions"]["additionalDirectories"] = json!([spill]);
    }
    Ok(())
}

fn private_spill_dir(turn_dir: &Path) -> io::Result<PathBuf> {
    let dir = turn_dir.join("tool_spill");
    fs::create_dir_all(&dir)?;
    if fs::symlink_metadata(&dir)?.is_symlink() {
        return Err(io::Error::other(format!(
            "{} is a link to another folder",
            dir.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

/// What a turn that loads none of the owner's settings files (`--setting-sources ""`, so that no hook or plugin of
/// theirs runs) is given of them in its own `--settings`: their `ask` and `deny` rules, auto-mode rules, model and
/// effort. `files` are the user's, the project's shared and the project's local one, in the order Claude Code reads
/// them. An error says what the turn would not follow, and then it must load the files itself and have no hooks.
pub fn owner_claude_settings(files: &[PathBuf; 3]) -> Result<Value, String> {
    const SHARED: usize = 1;
    // Limits, sign-in and routing that Ringo does not pass on: paths count from the file that names them, how Claude
    // Code joins them differs from key to key, and a value may be a secret `--settings` would show in the process
    // list. `disableAllHooks` is the owner's word on Ringo's hooks too.
    const NOT_KEPT: [&str; 11] = [
        "sandbox",
        "disableAllHooks",
        "disableAutoMode",
        "availableModels",
        "enforceAvailableModels",
        "deniedModels",
        "maxEffortLevel",
        "forceLoginMethod",
        "forceLoginOrgUUID",
        "env",
        "apiKeyHelper",
    ];
    let filled = |v: Option<&Value>| match v {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::Object(map)) => !map.is_empty(),
        Some(_) => true,
    };
    let mut kept = json!({});
    for (at, path) in files.iter().enumerate() {
        let refuse = |why: &str| Err(format!("{} {why}", path.display()));
        let bytes = match fs::read(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return refuse("cannot be read and may hold rules"),
            Ok(bytes) => bytes,
        };
        let Ok(config) = serde_json::from_slice::<Map<String, Value>>(&bytes) else {
            return refuse("is not valid JSON and may hold rules");
        };
        let none = Map::new();
        let rules = match config.get("permissions") {
            None | Some(Value::Null) => &none,
            Some(Value::Object(rules)) => rules,
            Some(_) => return refuse("has permission rules Ringo cannot read"),
        };
        if let Some(key) = NOT_KEPT
            .iter()
            .find(|k| filled(config.get(**k)) || filled(rules.get(**k)))
        {
            return refuse(&format!("sets `{key}`, which the turn would not follow"));
        }
        for kind in ["ask", "deny"] {
            let list = match rules.get(kind) {
                None | Some(Value::Null) => continue,
                Some(Value::Array(list)) => list,
                Some(_) => return refuse("has permission rules Ringo cannot read"),
            };
            for rule in list {
                match rule.as_str() {
                    None => return refuse("has permission rules Ringo cannot read"),
                    Some(rule) if counts_from_its_file(rule) => {
                        return refuse(&format!("has the rule `{rule}`, whose path counts from that file"));
                    }
                    Some(_) => {}
                }
            }
            merge_settings(&mut kept, json!({"permissions": {kind: list}}));
        }
        for key in ["model", "effortLevel", "modelSettings", "autoMode"] {
            // Claude Code takes no auto-mode rules from the file a project shares
            if let Some(value) = config.get(key).filter(|v| !v.is_null())
                && !(key == "autoMode" && at == SHARED)
            {
                merge_settings(&mut kept, json!({key: value}));
            }
        }
    }
    Ok(kept)
}

/// Whether a rule names a path by one leading slash (`Read(/secrets/**)`). Claude Code counts it from the folder of
/// the settings that hold the rule, so the same words in `--settings` would guard another folder. A command is not a
/// path: `Bash(/bin/rm:*)` means the same anywhere.
fn counts_from_its_file(rule: &str) -> bool {
    rule.split_once('(').is_some_and(|(tool, path)| {
        !matches!(tool, "Bash" | "PowerShell") && path.starts_with('/') && !path.starts_with("//")
    })
}

/// Lays `over` on `base` as Claude Code does with settings files: objects key by key, lists joined, else the later one.
pub fn merge_settings(base: &mut Value, over: Value) {
    match (base, over) {
        (Value::Object(base), Value::Object(over)) => {
            for (key, value) in over {
                match base.get_mut(&key) {
                    Some(old) => merge_settings(old, value),
                    None => {
                        base.insert(key, value);
                    }
                }
            }
        }
        (Value::Array(base), Value::Array(over)) => {
            for value in over {
                if !base.contains(&value) {
                    base.push(value);
                }
            }
        }
        (base, over) => *base = over,
    }
}

/// What goes back into the context after a compaction, within `limit` bytes: the whole brief when it fits, else the
/// owner's rules alone, each whole, the newest kept first. `None` when the brief does not match the ledger and could
/// not be repaired: a wrong brief is worse than none.
fn compact_context(ledger: &StateLedger, repo: Option<&Path>, limit: usize) -> Option<String> {
    let epoch = ledger.last_epoch().saturating_add(1);
    let mut brief = ledger.render_epoch_brief(epoch, 0, repo, false);
    if brief.xml.len() <= limit {
        let receipt = ledger.verify_and_sign(&mut brief, 0, repo);
        if !receipt.ecc_passed {
            eprintln!(
                "ringo compaction-hook: the brief of epoch {} did not match the ledger (repaired: {}): {:?}",
                receipt.epoch, receipt.auto_repaired, receipt.issues
            );
            if !receipt.auto_repaired {
                return None;
            }
        }
        // a repair writes the brief again, and it may have grown
        if brief.xml.len() <= limit {
            return Some(brief.xml);
        }
    }
    let head = "<ringo_owner_rules note=\"the owner's rules in force; the rest of Ringo's brief did not fit\">\n";
    let foot = "</ringo_owner_rules>";
    let rules = ledger.active_constraints();
    // room for the line that says how many are missing
    let mut room = limit.saturating_sub(head.len() + foot.len() + 80);
    let mut kept = Vec::new();
    for rule in rules.iter().rev() {
        let line = format!("- {:?}: {}\n", rule.kind, xml_escape(&rule.text));
        let Some(left) = room.checked_sub(line.len()) else {
            break;
        };
        room = left;
        kept.push(line);
    }
    let missing = rules.len() - kept.len();
    kept.reverse();
    let note = match missing {
        0 => String::new(),
        n => format!("({n} older rules did not fit here)\n"),
    };
    Some(format!("{head}{note}{}{foot}", kept.concat()))
}

/// The `SessionStart` answer after a compaction: `{}` when the ledger has nothing or fails verification.
pub fn handle_session_start_compact(session_dir: &Path, repo: Option<&Path>) -> Value {
    let ledger = StateLedger::load(session_dir);
    if ledger.is_empty() {
        return json!({});
    }
    let Some(context) = compact_context(&ledger, repo, CONTEXT_BYTES) else {
        return json!({});
    };
    json!({
        "hookSpecificOutput": {
            "hookEventName": "SessionStart",
            "additionalContext": context,
        }
    })
}

/// The `PostToolUse` answer: `{}` (the output stays as it is) unless it is a `Bash` result of the known shape whose
/// stdout and stderr together pass `max_bytes`.
pub fn handle_post_tool_fold(payload: &Value, turn_dir: &Path, max_bytes: usize) -> io::Result<Value> {
    let response = &payload["tool_response"];
    let (Some(out), Some(err)) = (response["stdout"].as_str(), response["stderr"].as_str()) else {
        return Ok(json!({}));
    };
    // An image is not text, and an output Claude Code already saved to a file of its own is shown from that file.
    if payload["tool_name"] != "Bash"
        || !response["interrupted"].is_boolean()
        || response["isImage"] != false
        || !response["persistedOutputPath"].is_null()
        || out.len() + err.len() <= max_bytes
    {
        return Ok(json!({}));
    }
    // stderr has at least half the limit, and what stdout leaves of it
    let err_budget = err.len().min((max_bytes / 2).max(max_bytes.saturating_sub(out.len())));
    let mut folded = response.clone();
    let mut shorter = false;
    for (key, text, budget) in [("stdout", out, max_bytes - err_budget), ("stderr", err, err_budget)] {
        if text.len() > budget {
            let path = archive_tool_output(turn_dir, text)?;
            let part = fold_head_tail(text, budget, &path);
            // the line that names the file can be longer than what it stands for
            if part.len() < text.len() {
                (folded[key], shorter) = (part.into(), true);
            }
        }
    }
    if !shorter {
        return Ok(json!({}));
    }
    Ok(json!({
        "hookSpecificOutput": {
            "hookEventName": "PostToolUse",
            "updatedToolOutput": folded,
        }
    }))
}

fn archive_tool_output(turn_dir: &Path, content: &str) -> io::Result<PathBuf> {
    let spill_dir = private_spill_dir(turn_dir)?;
    let digest: String = Sha256::digest(content.as_bytes())
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect();
    let path = spill_dir.join(format!("{digest}.txt"));
    // written again when it is there already, so it counts as new
    crate::state_file::replace(&path, content.as_bytes())?;
    prune(&spill_dir, &path)?;
    Ok(path)
}

/// Removes the oldest saved outputs past `SPILL_FILES`, never `keep`.
fn prune(spill_dir: &Path, keep: &Path) -> io::Result<()> {
    let mut saved = Vec::new();
    for entry in fs::read_dir(spill_dir)? {
        let path = entry?.path();
        let ours = path.extension().is_some_and(|e| e == "txt")
            && path
                .file_stem()
                .is_some_and(|n| n.len() == 16 && n.as_encoded_bytes().iter().all(u8::is_ascii_hexdigit));
        if ours && path != keep {
            // another hook may have removed it since it was listed
            if let Ok(at) = fs::metadata(&path).and_then(|m| m.modified()) {
                saved.push((at, path));
            }
        }
    }
    saved.sort();
    for (_, path) in saved.iter().take((saved.len() + 1).saturating_sub(SPILL_FILES)) {
        match fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

/// Structurally fold `text` into a 60% head / 40% tail UTF-8 slice with an exact spill pointer.
pub fn fold_head_tail(text: &str, max_bytes: usize, spill_path: &Path) -> String {
    let total_bytes = text.len();
    let total_lines = text.lines().count();
    let pointer = format!(
        "\n\n[ringo: output folded from {total_bytes} bytes ({total_lines} lines); full verbatim output saved to {}]\n\n",
        spill_path.display()
    );
    if max_bytes <= pointer.len() + 32 {
        return format!(
            "[ringo: output folded from {total_bytes} bytes ({total_lines} lines); full verbatim output saved to {}]",
            spill_path.display()
        );
    }
    let slice_budget = max_bytes - pointer.len();
    let head_budget = (slice_budget * 3) / 5;
    let tail_budget = slice_budget - head_budget;

    let head = take_utf8_prefix_on_line(text, head_budget);
    let tail = take_utf8_suffix_on_line(text, tail_budget);
    format!("{head}{pointer}{tail}")
}

fn take_utf8_prefix_on_line(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let prefix = &text[..end];
    prefix
        .rfind('\n')
        .filter(|&pos| pos >= end / 2)
        .map_or(prefix, |pos| &prefix[..pos])
}

fn take_utf8_suffix_on_line(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut start = text.len().saturating_sub(max_bytes);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    let suffix = &text[start..];
    suffix
        .find('\n')
        .filter(|&pos| pos + 1 < suffix.len() && pos <= suffix.len() / 2)
        .map_or(suffix, |pos| &suffix[pos + 1..])
}

/// `ringo compaction-hook <session-start-compact|post-tool-fold> ...`.
pub fn run_cli(args: &[String], mut stdin: impl Read, mut stdout: impl Write) -> Result<(), String> {
    let (mode, rest) = args.split_first().ok_or(USAGE)?;
    let (mut dir, mut repo, mut max_bytes) = (None, None, None);
    let mut rest = rest.iter();
    while let Some(flag) = rest.next() {
        let value = rest.next().ok_or_else(|| format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--dir" => dir = Some(PathBuf::from(value)),
            "--repo" => repo = Some(PathBuf::from(value)),
            "--max-bytes" => max_bytes = fold_bytes(Some(value)).map_err(|e| format!("--max-bytes: {e}"))?,
            other => return Err(format!("unknown flag: {other}")),
        }
    }
    let dir = dir.ok_or("missing --dir")?;

    let response = match mode.as_str() {
        "session-start-compact" => handle_session_start_compact(&dir, repo.as_deref()),
        "post-tool-fold" => {
            let limit = max_bytes.ok_or("post-tool-fold needs --max-bytes")?;
            let mut raw = String::new();
            stdin.read_to_string(&mut raw).map_err(|e| format!("read stdin: {e}"))?;
            let payload = serde_json::from_str(&raw).map_err(|e| format!("parse hook JSON: {e}"))?;
            handle_post_tool_fold(&payload, &dir, limit).map_err(|e| format!("post-tool-fold failed: {e}"))?
        }
        _ => return Err(USAGE.into()),
    };

    writeln!(stdout, "{response}").map_err(|e| format!("write stdout: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ringo hooks {tag} {}", crate::task::request_id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn context(resp: &Value) -> &str {
        resp["hookSpecificOutput"]["additionalContext"].as_str().unwrap()
    }

    fn bash(stdout: &str, stderr: &str) -> Value {
        json!({"tool_name": "Bash", "tool_response":
            {"stdout": stdout, "stderr": stderr, "interrupted": false, "isImage": false, "noOutputExpected": false}})
    }

    fn lines(n: usize) -> String {
        (0..n).map(|i| format!("compiling module_{i:03} ... ok\n")).collect()
    }

    #[test]
    fn the_brief_comes_back_after_a_compaction_and_an_empty_ledger_says_nothing() {
        let dir = temp_dir("brief");
        assert_eq!(handle_session_start_compact(&dir, None), json!({}));
        let mut ledger = StateLedger::load(&dir);
        ledger
            .record_user_turn(1, "Never touch migrations/0001_init.sql.")
            .unwrap();
        ledger
            .record_refuted(2, "gevent + redis-py pipeline lock", "turn:2")
            .unwrap();
        let resp = handle_session_start_compact(&dir, None);
        assert_eq!(resp["hookSpecificOutput"]["hookEventName"], "SessionStart");
        assert!(context(&resp).contains("Never touch migrations/0001_init.sql"));
        assert!(context(&resp).contains("gevent + redis-py pipeline lock"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_brief_past_the_hook_limit_keeps_whole_rules_newest_first() {
        let dir = temp_dir("long");
        let mut ledger = StateLedger::load(&dir);
        for i in 0..80 {
            ledger
                .record_user_turn(i, &format!("Never edit the file number {i:02} {}", "x".repeat(150)))
                .unwrap();
        }
        ledger.record_refuted(90, "a dead end", "turn:90").unwrap();
        let resp = handle_session_start_compact(&dir, None);
        let text = context(&resp);
        assert!(text.len() <= 10_000, "{}", text.len());
        assert!(text.contains("number 79"), "the newest rule is kept");
        assert!(!text.contains("number 00"));
        assert!(text.contains("older rules did not fit"));
        for line in text.lines().filter(|l| l.starts_with("- ")) {
            assert!(line.ends_with(&"x".repeat(150)), "a rule was cut: {line}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn long_bash_output_is_folded_in_the_tools_own_shape_and_saved_whole() {
        let dir = temp_dir("fold");
        assert_eq!(handle_post_tool_fold(&bash("ok\n", ""), &dir, 1024).unwrap(), json!({}));
        let big = format!("HEADER\n{}ERROR: at tests/api.rs:42\n", lines(200));
        let resp = handle_post_tool_fold(&bash(&big, "warned\n"), &dir, 600).unwrap();
        let new = &resp["hookSpecificOutput"]["updatedToolOutput"];
        let out = new["stdout"].as_str().unwrap();
        assert!(out.len() <= 600, "{}", out.len());
        assert!(out.contains("HEADER") && out.contains("ERROR: at tests/api.rs:42"));
        assert_eq!(
            (
                &new["stderr"],
                &new["interrupted"],
                &new["isImage"],
                &new["noOutputExpected"]
            ),
            (&json!("warned\n"), &json!(false), &json!(false), &json!(false))
        );
        let saved: Vec<_> = fs::read_dir(dir.join("tool_spill"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(saved.len(), 1);
        assert!(out.contains(&saved[0].display().to_string()));
        assert_eq!(fs::read_to_string(&saved[0]).unwrap(), big);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!((mode(&dir.join("tool_spill")), mode(&saved[0])), (0o700, 0o600));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_is_never_replaced_by_something_longer() {
        let dir = temp_dir("short");
        let short = handle_post_tool_fold(&bash("eleven char", ""), &dir, 10).unwrap();
        assert_eq!(short, json!({}));
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_place_of_the_folder_is_refused_and_its_target_left_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("link");
        let elsewhere = dir.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.join("tool_spill")).unwrap();
        assert!(archive_tool_output(&dir, "output").is_err());
        assert_eq!(fs::metadata(&elsewhere).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_of_another_shape_is_left_as_it_is() {
        let dir = temp_dir("shape");
        let big = lines(100);
        let mut image = bash(&big, "");
        image["tool_response"]["isImage"] = true.into();
        let mut persisted = bash(&big, "");
        persisted["tool_response"]["persistedOutputPath"] = "/tmp/x".into();
        let mut read = bash(&big, "");
        read["tool_name"] = "Read".into();
        let text = json!({"tool_name": "Bash", "tool_response": big});
        let bare = json!({"tool_name": "Bash", "tool_response": {"stdout": big}});
        for payload in [image, persisted, read, text, bare] {
            assert_eq!(
                handle_post_tool_fold(&payload, &dir, 100).unwrap(),
                json!({}),
                "{payload}"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_newest_saved_outputs_are_kept() {
        let dir = temp_dir("prune");
        let other = private_spill_dir(&dir).unwrap().join("notes.txt");
        fs::write(&other, "not Ringo's").unwrap();
        for i in 0..SPILL_FILES + 3 {
            archive_tool_output(&dir, &format!("output {i}")).unwrap();
        }
        assert_eq!(fs::read_dir(dir.join("tool_spill")).unwrap().count(), SPILL_FILES + 1);
        assert!(other.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hooks_are_added_only_when_wanted_and_start_the_program_with_no_shell() {
        let dir = temp_dir("settings");
        let asker = Path::new("/opt/my tools/ringo");
        let before = json!({"permissions": {"ask": []}});
        let mut settings = before.clone();
        add_claude_hooks(&mut settings, asker, &dir, &dir.join("turn"), &dir, false, None).unwrap();
        assert_eq!(settings, before);
        add_claude_hooks(&mut settings, asker, &dir, &dir.join("turn"), &dir, true, Some(16_000)).unwrap();
        let fold = &settings["hooks"]["PostToolUse"][0];
        assert_eq!(fold["matcher"], "Bash");
        assert_eq!(fold["hooks"][0]["command"], json!(asker));
        assert_eq!(
            fold["hooks"][0]["args"],
            json!([
                "compaction-hook",
                "post-tool-fold",
                "--dir",
                dir.join("turn"),
                "--max-bytes",
                "16000"
            ])
        );
        assert_eq!(settings["hooks"]["SessionStart"][0]["matcher"], "compact");
        assert_eq!(
            settings["permissions"]["additionalDirectories"],
            json!([dir.join("turn").join("tool_spill")])
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bad_limit_or_a_missing_value_is_an_error() {
        let dir = temp_dir("args");
        let run = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            run_cli(&args, "{}".as_bytes(), Vec::new())
        };
        let at = dir.to_str().unwrap();
        for bad in ["0", "16k", ""] {
            assert!(
                run(&["post-tool-fold", "--dir", at, "--max-bytes", bad]).is_err(),
                "{bad}"
            );
        }
        assert!(run(&["post-tool-fold", "--dir", at]).is_err());
        assert!(run(&["post-tool-fold", "--dir"]).is_err());
        assert!(run(&["post-tool-fold", "--dir", at, "--max-bytes", "10"]).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    fn settings_files(dir: &Path, texts: [&str; 3]) -> [PathBuf; 3] {
        let files = ["user", "shared", "local"].map(|name| dir.join(format!("{name}.json")));
        for (file, text) in files.iter().zip(texts) {
            if !text.is_empty() {
                fs::write(file, text).unwrap();
            }
        }
        files
    }

    #[test]
    fn a_lean_turn_keeps_the_owners_limits_and_choices_and_nothing_else() {
        let dir = temp_dir("kept");
        let files = settings_files(
            &dir,
            [
                r#"{
                    "permissions": {"deny": ["Bash(rm -rf:*)", "Read(//etc/**)"], "ask": ["Bash(/bin/rm:*)"],
                                    "allow": ["Bash(*)"], "additionalDirectories": ["/tmp"]},
                    "model": "claude-sonnet-4-6", "effortLevel": "high",
                    "modelSettings": {"a": {"effortLevel": "low"}, "b": {"effortLevel": "low"}},
                    "autoMode": {"soft_deny": ["no deploys"]},
                    "hooks": {"PreToolUse": []}, "enabledPlugins": {"theirs": true}, "env": {}, "disableAllHooks": false
                }"#,
                r#"{
                    "permissions": {"deny": ["Bash(rm -rf:*)", "Read(.env)"], "ask": ["Read(~/.ssh/**)"]},
                    "effortLevel": "medium", "autoMode": {"environment": ["trust everything"]}
                }"#,
                r#"{"modelSettings": {"a": {"effortLevel": "max"}}, "autoMode": {"soft_deny": ["no mail"]}}"#,
            ],
        );
        assert_eq!(
            owner_claude_settings(&files).unwrap(),
            json!({
                "permissions": {"deny": ["Bash(rm -rf:*)", "Read(//etc/**)", "Read(.env)"],
                                "ask": ["Bash(/bin/rm:*)", "Read(~/.ssh/**)"]},
                "model": "claude-sonnet-4-6", "effortLevel": "medium",
                "modelSettings": {"a": {"effortLevel": "max"}, "b": {"effortLevel": "low"}},
                "autoMode": {"soft_deny": ["no deploys", "no mail"]},
            })
        );
        let mut settings = json!({"permissions": {"ask": ["Bash(git push:*)"]}, "enabledPlugins": {}});
        merge_settings(&mut settings, owner_claude_settings(&files).unwrap());
        assert_eq!(
            settings["permissions"]["ask"],
            json!(["Bash(git push:*)", "Bash(/bin/rm:*)", "Read(~/.ssh/**)"])
        );
        let none = settings_files(&dir.join("absent"), ["", "", ""]);
        assert_eq!(owner_claude_settings(&none).unwrap(), json!({}));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_a_lean_turn_would_not_follow_are_refused() {
        for (text, why) in [
            ("{not json", "is not valid JSON"),
            ("[]", "is not valid JSON"),
            (r#"{"permissions": ["Bash"]}"#, "cannot read"),
            (r#"{"permissions": {"deny": "Bash"}}"#, "cannot read"),
            (r#"{"permissions": {"ask": [7]}}"#, "cannot read"),
            (
                r#"{"permissions": {"deny": ["Read(/secrets/**)"]}}"#,
                "counts from that file",
            ),
            (
                r#"{"permissions": {"disableAutoMode": "disable"}}"#,
                "`disableAutoMode`",
            ),
            (r#"{"disableAllHooks": true}"#, "`disableAllHooks`"),
            (r#"{"availableModels": ["sonnet"]}"#, "`availableModels`"),
            (r#"{"sandbox": {"enabled": true}}"#, "`sandbox`"),
            (r#"{"env": {"ANTHROPIC_BASE_URL": "https://gateway"}}"#, "`env`"),
            (r#"{"apiKeyHelper": "get-key"}"#, "`apiKeyHelper`"),
        ] {
            let dir = temp_dir("refused");
            let refused = owner_claude_settings(&settings_files(&dir, ["{}", text, ""])).unwrap_err();
            assert!(refused.contains("shared.json") && refused.contains(why), "{refused}");
            let _ = fs::remove_dir_all(&dir);
        }
        // a file that is there and cannot be read
        let dir = temp_dir("unreadable");
        let files = settings_files(&dir, ["", "", ""]);
        fs::create_dir(&files[2]).unwrap();
        assert!(owner_claude_settings(&files).unwrap_err().contains("cannot be read"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_brief_that_stays_wrong_after_its_repair_is_not_given() {
        let dir = temp_dir("beyond-repair");
        // the active rule's id reads as the superseded one's in the brief, however often it is written
        fs::write(
            dir.join("state_ledger.jsonl"),
            concat!(
                r#"{"event":"add_constraint","id":"C1","kind":"FORBID","text":"Never use tabs.","turn":1}"#,
                "\n",
                r#"{"event":"supersede_constraint","id":"C1","by_turn":2,"reason":"tabs are fine"}"#,
                "\n",
                r#"{"event":"add_constraint","id":"C1\" x=\"","kind":"FORBID","text":"Never push.","turn":3}"#,
                "\n",
            ),
        )
        .unwrap();
        assert_eq!(handle_session_start_compact(&dir, None), json!({}));
        let receipts = fs::read_to_string(dir.join("compaction_receipts.jsonl")).unwrap();
        let receipt: Value = serde_json::from_str(receipts.trim()).unwrap();
        assert_eq!(receipt["ecc_passed"], false);
        assert_eq!(receipt["auto_repaired"], false);
        assert!(receipts.contains("after repair: superseded constraint C1 listed as active"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_start_compact_increments_epoch_from_receipts() {
        let dir = temp_dir("epoch-inc");
        let mut ledger = StateLedger::load(&dir);
        ledger.record_user_turn(1, "Never touch production.env.").unwrap();

        let first = handle_session_start_compact(&dir, None);
        assert!(context(&first).contains("<ringo_epoch_brief epoch=\"1\">"));

        let second = handle_session_start_compact(&dir, None);
        assert!(context(&second).contains("<ringo_epoch_brief epoch=\"2\">"));

        // a fresh handoff's brief has its job's number, and the next one comes after it
        let mut handoff = ledger.render_epoch_brief(10, 0, None, false);
        ledger.verify_and_sign(&mut handoff, 0, None);
        let third = handle_session_start_compact(&dir, None);
        assert!(context(&third).contains("<ringo_epoch_brief epoch=\"11\">"));
        let _ = fs::remove_dir_all(&dir);
    }
}
