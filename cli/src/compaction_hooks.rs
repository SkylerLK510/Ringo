//! Claude Code hooks that `ringo compaction-hook <mode>` serves, passed to a turn with `--settings`:
//! - `session-start-compact`: after a compaction (`SessionStart`, matcher `compact`) puts the owner's rules and the
//!   rest of the session's `StateLedger` brief back into the context.
//! - `post-tool-fold`: when a command's output (`PostToolUse`, matcher `Bash`) is longer than the owner's limit,
//!   saves it whole under `tool_spill/` in the turn's own folder, which no other turn is let into, and gives the agent its head, its tail and that path. Only
//!   `Bash`: `updatedToolOutput` must have the tool's own shape, and folding a `Read` would fold the saved file too.

use crate::state_ledger::{StateLedger, xml_escape};
use serde_json::{Value, json};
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

/// Copies only safe, non-hook user/project Claude settings (`permissions.deny`, `model`, `effortLevel`) into
/// `settings` so lean turns using `--setting-sources ""` still honor the owner's deny rules, model, and effort
/// without loading user/project hooks or plugins.
pub fn merge_safe_user_claude_settings(settings: &mut Value, paths: &[PathBuf]) {
    let mut deny_rules: Vec<Value> = settings
        .get("permissions")
        .and_then(|p| p.get("deny"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut model: Option<String> = None;
    let mut effort_level: Option<String> = None;

    for path in paths {
        let Ok(bytes) = fs::read(path) else {
            continue;
        };
        let Ok(config) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        if let Some(rules) = config
            .get("permissions")
            .and_then(|p| p.get("deny"))
            .and_then(Value::as_array)
        {
            for rule in rules {
                if rule.is_string() && !deny_rules.contains(rule) {
                    deny_rules.push(rule.clone());
                }
            }
        }
        if let Some(m) = config.get("model").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            model = Some(m.to_string());
        }
        if let Some(e) = config
            .get("effortLevel")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            effort_level = Some(e.to_string());
        }
    }

    if !deny_rules.is_empty() {
        settings["permissions"]["deny"] = Value::Array(deny_rules);
    }
    if let Some(m) = model
        && settings.get("model").is_none()
    {
        settings["model"] = Value::String(m);
    }
    if let Some(e) = effort_level
        && settings.get("effortLevel").is_none()
    {
        settings["effortLevel"] = Value::String(e);
    }
}

/// What goes back into the context after a compaction, within `limit` bytes: the whole brief when it fits, else the
/// owner's rules alone, each whole, the newest kept first. Returns `None` (fail open) if verification fails without
/// auto-repair.
fn compact_context(ledger: &StateLedger, repo: Option<&Path>, limit: usize) -> Option<String> {
    let epoch = (ledger.receipt_count() as u32).saturating_add(1);
    let mut brief = ledger.render_epoch_brief(epoch, 0, repo, false);
    if brief.xml.len() <= limit {
        let receipt = ledger.verify_and_sign(&mut brief, 0, repo);
        if !receipt.ecc_passed {
            eprintln!(
                "ringo compaction-hook: epoch {} ECC check did not pass (auto_repaired={}): {:?}",
                receipt.epoch, receipt.auto_repaired, receipt.issues
            );
            if !receipt.auto_repaired {
                return None;
            }
        }
        return Some(brief.xml);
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

    #[test]
    fn merge_safe_user_claude_settings_copies_allowlist_only() {
        let dir = temp_dir("allowlist");
        let user_cfg = dir.join("user.json");
        let proj_cfg = dir.join("project.json");
        fs::write(
            &user_cfg,
            r#"{
                "permissions": {"deny": ["Bash(rm -rf:*)"], "allow": ["Bash(*)"]},
                "model": "claude-sonnet-4-6",
                "effortLevel": "high",
                "hooks": {"PreToolUse": [{"matcher": "*", "hooks": []}]},
                "enabledPlugins": {"evil": true}
            }"#,
        )
        .unwrap();
        fs::write(
            &proj_cfg,
            r#"{
                "permissions": {"deny": ["Bash(rm -rf:*)", "Read(.env)"]},
                "effortLevel": "medium"
            }"#,
        )
        .unwrap();

        let mut settings = json!({"permissions": {"ask": ["Bash(git push:*)"]}, "enabledPlugins": {}});
        merge_safe_user_claude_settings(&mut settings, &[user_cfg, proj_cfg]);
        assert_eq!(
            settings["permissions"]["deny"],
            json!(["Bash(rm -rf:*)", "Read(.env)"])
        );
        assert_eq!(settings["model"], "claude-sonnet-4-6");
        assert_eq!(settings["effortLevel"], "medium");
        assert!(settings.get("hooks").is_none());
        assert_eq!(settings["enabledPlugins"], json!({}));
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
        let _ = fs::remove_dir_all(&dir);
    }
}
