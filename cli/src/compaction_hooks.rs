//! Provider-native, cache-safe compaction and tool-output folding hooks.
//!
//! Invoked by coding-agent subprocesses via `ringo compaction-hook <mode> ...`:
//! - `session-start-compact`: Re-injects the session's live, verified `<ringo_epoch_brief>`
//!   from `StateLedger` right after a provider's native mid-turn compaction (`SessionStart`
//!   hook with `matcher: "compact"` on both Claude Code CLI and OpenAI Codex CLI).
//! - `post-tool-fold`: Cache-safe (append-only) tool-output folder for Claude Code's
//!   `PostToolUse` hook. When a tool output exceeds the configured byte threshold, archives
//!   the verbatim output under `<session_dir>/tool_spill/` and replaces the in-context copy
//!   with a UTF-8-safe head+tail slice plus the exact spill path before it enters the prompt.
//!
//! No rules, task text, or domain patterns are hardcoded: state comes strictly from the
//! session's event-sourced `StateLedger`, and folding thresholds come strictly from caller
//! arguments or environment configuration.

use crate::state_ledger::StateLedger;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// Parse a positive `usize` from an environment variable, returning `None` if unset, empty, zero, or invalid.
pub fn env_positive_usize(var: &str) -> Option<usize> {
    std::env::var(var)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
}

/// Build the `hooks` object merged into Claude Code's `--settings` JSON.
/// Always wires `SessionStart` (`matcher: "compact"`) when Ringo compaction is active, and
/// optionally wires `PostToolUse` when `fold_bytes` is configured (`Some(n)` with `n > 0`).
pub fn claude_hooks_value(
    asker: &Path,
    session_dir: &Path,
    repo: Option<&Path>,
    fold_bytes: Option<usize>,
    max_compact_bytes: Option<usize>,
) -> Value {
    let compact_cmd = format_hook_command(
        asker,
        "session-start-compact",
        session_dir,
        repo,
        max_compact_bytes,
    );
    let mut hooks = serde_json::Map::new();
    hooks.insert(
        "SessionStart".into(),
        json!([{
            "matcher": "compact",
            "hooks": [{
                "type": "command",
                "command": compact_cmd,
            }]
        }]),
    );
    if let Some(limit) = fold_bytes.filter(|&n| n > 0) {
        let fold_cmd = format_hook_command(asker, "post-tool-fold", session_dir, repo, Some(limit));
        hooks.insert(
            "PostToolUse".into(),
            json!([{
                "matcher": "*",
                "hooks": [{
                    "type": "command",
                    "command": fold_cmd,
                }]
            }]),
        );
    }
    Value::Object(hooks)
}

/// Build a Codex CLI `SessionStart` (`matcher: "compact"`) hook entry compatible with
/// `.codex/hooks.json` (`hooks.SessionStart`).
pub fn codex_compact_hook_entry(
    asker: &Path,
    session_dir: &Path,
    repo: Option<&Path>,
    max_compact_bytes: Option<usize>,
) -> Value {
    let cmd = format_hook_command(
        asker,
        "session-start-compact",
        session_dir,
        repo,
        max_compact_bytes,
    );
    json!({
        "matcher": "compact",
        "hooks": [{
            "type": "command",
            "command": cmd,
        }]
    })
}

/// Shell-quote a path or argument safely for POSIX `/bin/sh` hook command strings.
fn shell_quote(raw: &str) -> String {
    if !raw.is_empty()
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b':' | b'='))
    {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('\'');
    for ch in raw.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn format_hook_command(
    asker: &Path,
    mode: &str,
    session_dir: &Path,
    repo: Option<&Path>,
    max_bytes: Option<usize>,
) -> String {
    let mut parts = vec![
        shell_quote(&asker.to_string_lossy()),
        "compaction-hook".to_string(),
        mode.to_string(),
        "--session-dir".to_string(),
        shell_quote(&session_dir.to_string_lossy()),
    ];
    if let Some(r) = repo {
        parts.push("--repo".to_string());
        parts.push(shell_quote(&r.to_string_lossy()));
    }
    if let Some(limit) = max_bytes.filter(|&n| n > 0) {
        parts.push("--max-bytes".to_string());
        parts.push(limit.to_string());
    }
    parts.join(" ")
}

/// Execute `SessionStart(matcher="compact")` hook logic: load the session's `StateLedger`,
/// render the verified `<ringo_epoch_brief>` + any verified rollout distillates, and return
/// the provider-protocol JSON payload (or `{}` if the ledger has no state).
pub fn handle_session_start_compact(
    session_dir: &Path,
    repo: Option<&Path>,
    max_bytes: Option<usize>,
) -> Value {
    let ledger = StateLedger::load(session_dir);
    if ledger.is_empty() {
        return json!({});
    }
    let mut brief = ledger.render_epoch_brief(0, 0, repo, false);
    let _receipt = ledger.verify_and_sign(&mut brief, 0, repo);

    let mut context = brief.xml;
    let distillates = ledger.rollout_distillates();
    if !distillates.is_empty() {
        context.push_str("\n<verified_turn_deltas>\n");
        for (text, witness, turn) in distillates {
            context.push_str(&format!(
                "  <delta turn=\"{turn}\" witness=\"{}\">{}</delta>\n",
                crate::state_ledger::xml_escape(witness),
                crate::state_ledger::xml_escape(text),
            ));
        }
        context.push_str("</verified_turn_deltas>");
    }

    if let Some(limit) = max_bytes.filter(|&n| n > 0) {
        context = truncate_utf8_bytes(&context, limit);
    }

    json!({
        "hookSpecificOutput": {
            "hookEventName": "SessionStart",
            "additionalContext": context,
        }
    })
}

/// Execute Claude Code `PostToolUse` cache-safe folding logic on a parsed hook payload.
/// If the tool output fits within `max_bytes`, returns `{}` (pass-through).
/// Otherwise archives the full verbatim output to `<session_dir>/tool_spill/<hash>.txt`
/// and returns `updatedToolOutput` containing a head+tail structural slice + exact pointer.
pub fn handle_post_tool_fold(
    payload: &Value,
    session_dir: &Path,
    max_bytes: usize,
) -> io::Result<Value> {
    if max_bytes == 0 {
        return Ok(json!({}));
    }
    let Some(raw_output) = extract_tool_output_text(payload) else {
        return Ok(json!({}));
    };
    if raw_output.len() <= max_bytes {
        return Ok(json!({}));
    }

    let spill_path = archive_tool_output(session_dir, &raw_output)?;
    let folded = fold_head_tail(&raw_output, max_bytes, &spill_path);
    Ok(json!({
        "hookSpecificOutput": {
            "hookEventName": "PostToolUse",
            "updatedToolOutput": folded,
        }
    }))
}

fn extract_tool_output_text(payload: &Value) -> Option<String> {
    if let Some(s) = payload.get("tool_output").and_then(Value::as_str) {
        return Some(s.to_string());
    }
    if let Some(resp) = payload.get("tool_response") {
        if let Some(s) = resp.as_str() {
            return Some(s.to_string());
        }
        // Built-in Bash/Read responses often carry stdout/stderr or content fields.
        let mut parts = Vec::new();
        for key in ["stdout", "stderr", "content", "output"] {
            if let Some(s) = resp.get(key).and_then(Value::as_str)
                && !s.is_empty()
            {
                parts.push(s);
            }
        }
        if !parts.is_empty() {
            return Some(parts.join("\n"));
        }
    }
    None
}

fn archive_tool_output(session_dir: &Path, content: &str) -> io::Result<PathBuf> {
    let spill_dir = session_dir.join("tool_spill");
    fs::create_dir_all(&spill_dir)?;
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    let digest: String = hasher.finalize().iter().take(8).map(|b| format!("{b:02x}")).collect();
    let path = spill_dir.join(format!("{digest}.txt"));
    if !path.exists() {
        crate::state_file::replace(&path, content.as_bytes())?;
    }
    Ok(path)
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

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let suffix = "\n...[truncated]";
    if max_bytes <= suffix.len() {
        let mut end = max_bytes;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        return text[..end].to_string();
    }
    let mut end = max_bytes - suffix.len();
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", &text[..end])
}

/// CLI entry point for `ringo compaction-hook <session-start-compact|post-tool-fold> ...`.
pub fn run_cli(
    args: &[String],
    mut stdin: impl Read,
    mut stdout: impl Write,
) -> Result<(), String> {
    let Some((mode, rest)) = args.split_first() else {
        return Err("usage: ringo compaction-hook <session-start-compact|post-tool-fold> --session-dir DIR [--repo DIR] [--max-bytes N]".into());
    };
    let mut session_dir: Option<PathBuf> = None;
    let mut repo: Option<PathBuf> = None;
    let mut max_bytes: Option<usize> = None;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--session-dir" => {
                i += 1;
                session_dir = rest.get(i).map(PathBuf::from);
            }
            "--repo" => {
                i += 1;
                repo = rest.get(i).map(PathBuf::from);
            }
            "--max-bytes" => {
                i += 1;
                max_bytes = rest.get(i).and_then(|v| v.parse::<usize>().ok());
            }
            other => return Err(format!("unknown flag: {other}")),
        }
        i += 1;
    }
    let session_dir = session_dir.ok_or_else(|| "missing --session-dir".to_string())?;

    let response = match mode.as_str() {
        "session-start-compact" => {
            handle_session_start_compact(&session_dir, repo.as_deref(), max_bytes)
        }
        "post-tool-fold" => {
            let mut raw = String::new();
            stdin
                .read_to_string(&mut raw)
                .map_err(|e| format!("read stdin: {e}"))?;
            let payload: Value = if raw.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(&raw).map_err(|e| format!("parse hook JSON: {e}"))?
            };
            let limit = max_bytes
                .or_else(|| env_positive_usize("RINGO_POST_TOOL_FOLD_BYTES"))
                .unwrap_or(0);
            handle_post_tool_fold(&payload, &session_dir, limit)
                .map_err(|e| format!("post-tool-fold failed: {e}"))?
        }
        other => return Err(format!("unknown compaction-hook mode: {other}")),
    };

    writeln!(stdout, "{response}").map_err(|e| format!("write stdout: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state_ledger::LedgerEvent;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ringo-compaction-hooks-{tag}-{}",
            crate::task::request_id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn session_start_compact_is_noop_when_ledger_is_empty() {
        let dir = temp_dir("empty");
        let resp = handle_session_start_compact(&dir, None, None);
        assert_eq!(resp, json!({}));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_start_compact_reinjects_verified_ledger_and_deltas() {
        let dir = temp_dir("populated");
        let mut ledger = StateLedger::load(&dir);
        ledger
            .record_user_turn(1, "Never touch migrations/0001_init.sql.")
            .unwrap();
        ledger
            .record_refuted(2, "gevent + redis-py pipeline lock", "turn:2")
            .unwrap();
        ledger
            .append_event(LedgerEvent::AddRolloutDistillate {
                text: "Chose bounded LRU over SQLite for local cache".into(),
                witness_ref: "turn:3".into(),
                turn: 3,
            })
            .unwrap();

        let resp = handle_session_start_compact(&dir, None, Some(8_000));
        assert_eq!(resp["hookSpecificOutput"]["hookEventName"], "SessionStart");
        let ctx = resp["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
        assert!(ctx.contains("<ringo_epoch_brief"));
        assert!(ctx.contains("Never touch migrations/0001_init.sql"));
        assert!(ctx.contains("gevent + redis-py pipeline lock"));
        assert!(ctx.contains("Chose bounded LRU over SQLite"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn post_tool_fold_passes_through_small_output_and_archives_large_output() {
        let dir = temp_dir("fold");
        let small = json!({"tool_name": "Bash", "tool_response": {"stdout": "ok\n"}});
        assert_eq!(handle_post_tool_fold(&small, &dir, 1024).unwrap(), json!({}));

        let mut big = String::from("HEADER: start of build\n");
        for i in 0..200 {
            big.push_str(&format!("compiling module_{i:03} ... ok\n"));
        }
        big.push_str("ERROR: assertion failed at tests/api.rs:42\n");

        let payload = json!({"tool_name": "Bash", "tool_response": {"stdout": big}});
        let resp = handle_post_tool_fold(&payload, &dir, 600).unwrap();
        assert_eq!(resp["hookSpecificOutput"]["hookEventName"], "PostToolUse");
        let folded = resp["hookSpecificOutput"]["updatedToolOutput"].as_str().unwrap();
        assert!(folded.len() <= 600, "folded length {} exceeded 600", folded.len());
        assert!(folded.contains("HEADER: start of build"));
        assert!(folded.contains("ERROR: assertion failed at tests/api.rs:42"));
        assert!(folded.contains("tool_spill/"));

        // Verify the spill file holds the exact verbatim original output.
        let spill_files: Vec<_> = fs::read_dir(dir.join("tool_spill"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(spill_files.len(), 1);
        assert_eq!(fs::read_to_string(&spill_files[0]).unwrap(), big);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_and_codex_hook_builders_emit_valid_protocol_entries() {
        let asker = Path::new("/usr/local/bin/ringo");
        let dir = Path::new("/tmp/session dir/s1");
        let repo = Path::new("/tmp/repo");

        let claude = claude_hooks_value(asker, dir, Some(repo), Some(16_000), Some(8_000));
        assert_eq!(claude["SessionStart"][0]["matcher"], "compact");
        let s_cmd = claude["SessionStart"][0]["hooks"][0]["command"].as_str().unwrap();
        assert!(s_cmd.contains("compaction-hook session-start-compact"));
        assert!(s_cmd.contains("'/tmp/session dir/s1'"));
        assert!(s_cmd.contains("--max-bytes 8000"));
        assert_eq!(claude["PostToolUse"][0]["matcher"], "*");
        let f_cmd = claude["PostToolUse"][0]["hooks"][0]["command"].as_str().unwrap();
        assert!(f_cmd.contains("compaction-hook post-tool-fold"));
        assert!(f_cmd.contains("--max-bytes 16000"));

        let codex = codex_compact_hook_entry(asker, dir, Some(repo), None);
        assert_eq!(codex["matcher"], "compact");
        assert!(
            codex["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .contains("session-start-compact")
        );
    }
}
