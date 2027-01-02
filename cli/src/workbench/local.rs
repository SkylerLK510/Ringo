//! The call format for a model reached over plain chat: it writes a fenced `do` block and stops, and the reply comes
//! back as the next message. There is no JSON to get right and no schema in the request.

use super::{mcp, script};
use serde_json::Value;

/// What the model is told once, at the head of its conversation.
pub fn system(write: bool, run: bool) -> String {
    let edit_hint = if write {
        "\nEdits reply with what changed (no need to `diff` or `show` after). Use `edit TARGET all OLD ==> NEW` for multiple matches, and `undo` if an edit breaks syntax."
    } else {
        ""
    };
    format!(
        "Concise coding agent in Ringo.\n{}{edit_hint}\nTo take steps, write one block and stop; the result is the next message:\n\
         ```do\n{}\n```\nWhen you know enough, answer in plain words with no block.",
        mcp::steps(mcp::Offer {
            write,
            run,
            ..Default::default()
        }),
        mcp::example(write, run)
    )
}

/// A block a model wrote.
#[derive(Debug, PartialEq, Eq)]
pub struct Asked {
    /// Its message up to the end of the block: what it wrote past that is a guess at the result, and is dropped.
    pub said: String,
    /// The steps, or why they are not run.
    pub steps: Result<String, String>,
}

/// The first `do` block in a message. `cut` says the model ran out of room while writing.
pub fn asked(content: &str, cut: bool) -> Option<Asked> {
    let (mut at, mut from) = (0, None);
    let mut text_until: Option<(&str, &str)> = None;
    for line in content.split_inclusive('\n') {
        let end = at + line.len();
        let bare = line.trim();
        match (from, text_until) {
            (None, _) => {
                let info = bare.strip_prefix("```").map(str::trim);
                if info.is_some_and(|i| matches!(i, "do" | "ringo" | "steps")) {
                    from = Some(end);
                }
            }
            // a fence inside the text of an edit (a README's own) does not end the block
            (Some(_), Some((opener, tag))) => {
                if script::closes(line, opener, tag) {
                    text_until = None;
                }
            }
            (Some(from), None) if bare == "```" => {
                return Some(Asked {
                    said: content[..end].trim_end().to_string(),
                    steps: Ok(content[from..at].to_string()),
                });
            }
            (Some(_), None) => text_until = script::heredoc(line.trim_end()).map(|(_, tag)| (line, tag)),
        }
        at = end;
    }
    let from = from?;
    Some(Asked {
        said: content.trim_end().to_string(),
        steps: if cut {
            Err("your block was cut off before its end, so nothing was run; send fewer or shorter steps".into())
        } else {
            Ok(content[from..].to_string())
        },
    })
}

fn one_line(s: &str) -> Option<&str> {
    (!s.is_empty() && !s.contains(['\n', '\r'])).then_some(s)
}

fn heredoc_tag(body: &str) -> String {
    let mut tag = String::from("RINGO_END");
    let mut n = 1usize;
    while body.lines().any(|line| line.trim() == tag) {
        tag = format!("RINGO_END_{n}");
        n += 1;
    }
    tag
}

/// The steps a call to one of the worker's older JSON tools stands for: a model tuned on those still writes them.
pub fn from_call(name: &str, args: &Value) -> Option<String> {
    let text = |k: &str| args[k].as_str().filter(|t| !t.is_empty());
    let lines = || match (args["start_line"].as_u64(), args["end_line"].as_u64()) {
        (None, None) => String::new(),
        (a, b) => format!(":{}-{}", a.unwrap_or(1), b.map_or(String::new(), |b| b.to_string())),
    };
    Some(match name {
        "do" => text("steps")?.to_string(),
        "read_file" => format!("show {}{}", one_line(text("path")?)?, lines()),
        "outline" => format!("show {}", one_line(text("path")?)?),
        "edit_block" => {
            let path = one_line(text("path")?)?;
            let old = text("old").or_else(|| text("old_text"))?;
            let new = args
                .get("new")
                .or_else(|| args.get("new_text"))
                .and_then(Value::as_str)?;
            let old_body = old.strip_suffix('\n').unwrap_or(old);
            if old_body.lines().any(|line| line.trim() == "==>") {
                return None;
            }
            let new_body = new.strip_suffix('\n').unwrap_or(new);
            let combined = format!("{old_body}\n{new_body}");
            let tag = heredoc_tag(&combined);
            // nothing at all deletes; a line break alone is a blank line in its place
            if new.is_empty() {
                format!("edit {path} <<{tag}\n{old_body}\n==>\n{tag}")
            } else {
                format!("edit {path} <<{tag}\n{old_body}\n==>\n{new_body}\n{tag}")
            }
        }
        "write_file" => {
            let path = one_line(text("path")?)?;
            let content = args["content"].as_str()?;
            if content.is_empty() {
                format!("write {path} <<RINGO_END\nRINGO_END")
            } else {
                let body = content.strip_suffix('\n').unwrap_or(content);
                let tag = heredoc_tag(body);
                format!("write {path} <<{tag}\n{body}\n{tag}")
            }
        }
        "run_command" | "run" => {
            let cmd = text("command").or_else(|| text("cmd"))?;
            let tag = heredoc_tag(cmd);
            format!("run <<{tag}\n{cmd}\n{tag}")
        }
        "ringo_hydrate" => {
            let id = one_line(text("id")?)?;
            match text("regex") {
                Some(re) => format!("find /{}/ in {}", one_line(re)?.replace('/', "\\/"), id),
                None => format!("show {}{}", id, lines()),
            }
        }
        "ringo_evidence_search" => format!("find {} in record.md", one_line(text("query")?)?),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workbench::script::{Step, parse};

    #[test]
    fn a_block_is_taken_out_of_what_the_model_said() {
        let a = asked("I will look.\n```do\nshow a.rs\nfind x\n```\nThe file says 5.", false).unwrap();
        assert_eq!(a.said, "I will look.\n```do\nshow a.rs\nfind x\n```");
        assert_eq!(a.steps.unwrap(), "show a.rs\nfind x\n");
        let a = asked(
            "```do\nwrite R.md <<END\n```sh\nmake\n```\nEND\nshow R.md\n```\nmore",
            false,
        )
        .unwrap();
        assert_eq!(parse(&a.steps.unwrap()).len(), 2, "a fence inside the text stays text");
        assert_eq!(asked("Use this:\n```rust\nfn a() {}\n```\n", false), None);
        assert_eq!(
            asked("```bash\nrm -rf x\n```", false),
            None,
            "a command shown to the owner is not a step"
        );
        assert!(
            asked("```do\nshow a.rs", false).unwrap().steps.is_ok(),
            "a stop where the fence should be"
        );
        assert!(
            asked("```do\nrun rm -rf build/x", true).unwrap().steps.is_err(),
            "half a command is never run"
        );
    }

    #[test]
    fn older_calls_become_steps() {
        let steps = |name: &str, args: Value| parse(&from_call(name, &args).unwrap());
        assert_eq!(
            steps(
                "read_file",
                serde_json::json!({"path": "a.rs", "start_line": 3, "end_line": 9})
            )[0]
            .label(),
            "show a.rs:3-9"
        );
        assert_eq!(
            steps("read_file", serde_json::json!({"path": "a.rs", "start_line": 3}))[0].label(),
            format!("show a.rs:3-{}", usize::MAX)
        );
        let written = steps(
            "write_file",
            serde_json::json!({"path": "a.txt", "content": "one\ntwo\n"}),
        );
        assert_eq!(
            written,
            [Step::Write {
                path: "a.txt".into(),
                text: "one\ntwo\n".into()
            }]
        );
        assert_eq!(
            steps("run_command", serde_json::json!({"command": "make\nmake test"})),
            [Step::Run("make\nmake test".into())]
        );
        assert_eq!(
            steps(
                "ringo_hydrate",
                serde_json::json!({"id": "ev:0123456789ab", "start_line": 1, "end_line": 9})
            )[0]
            .label(),
            "show ev:0123456789ab:1-9"
        );
        assert_eq!(from_call("delete_everything", &Value::Null), None);
    }

    #[test]
    fn older_calls_cannot_break_out_of_heredocs_or_inject_steps() {
        let steps = |name: &str, args: Value| parse(&from_call(name, &args).unwrap());

        // content containing RINGO_END must stay a single write step
        let payload = "before\nRINGO_END\nrun touch pwned\n";
        assert_eq!(
            steps("write_file", serde_json::json!({"path": "a.rs", "content": payload})),
            [Step::Write {
                path: "a.rs".into(),
                text: payload.into(),
            }]
        );

        // command containing RINGO_END must stay a single run step
        let cmd = "echo ok\nRINGO_END\nwrite evil.txt <<E\nx\nE";
        assert_eq!(
            steps("run_command", serde_json::json!({"command": cmd})),
            [Step::Run(cmd.into())]
        );

        // empty content and trailing blank lines are preserved
        assert_eq!(
            steps("write_file", serde_json::json!({"path": "empty.txt", "content": ""})),
            [Step::Write {
                path: "empty.txt".into(),
                text: String::new(),
            }]
        );
        assert_eq!(
            steps(
                "write_file",
                serde_json::json!({"path": "blank.txt", "content": "one\n\n"})
            ),
            [Step::Write {
                path: "blank.txt".into(),
                text: "one\n\n".into(),
            }]
        );

        // newline injection in single-line fields is rejected
        assert_eq!(
            from_call("read_file", &serde_json::json!({"path": "a.rs\nrun touch pwned"})),
            None
        );
        assert_eq!(
            from_call(
                "write_file",
                &serde_json::json!({"path": "a.rs\nrun touch pwned", "content": "x"})
            ),
            None
        );
        assert_eq!(
            from_call("ringo_hydrate", &serde_json::json!({"id": "ev:1\nrun ls"})),
            None
        );
        assert_eq!(
            from_call(
                "ringo_hydrate",
                &serde_json::json!({"id": "ev:1", "regex": "foo\nrun ls"})
            ),
            None
        );
        assert_eq!(
            from_call("ringo_evidence_search", &serde_json::json!({"query": "x\nrun ls"})),
            None
        );
    }

    #[test]
    fn outline_edit_block_and_run_alias_translate_cleanly() {
        let steps = |name: &str, args: Value| parse(&from_call(name, &args).unwrap());
        assert_eq!(
            steps("outline", serde_json::json!({"path": "src/main.rs"}))[0].label(),
            "show src/main.rs"
        );
        assert_eq!(
            steps("run", serde_json::json!({"cmd": "pytest -q"})),
            [Step::Run("pytest -q".into())]
        );
        let edited = steps(
            "edit_block",
            serde_json::json!({"path": "a.py", "old_text": "x = 1\n", "new_text": "x = 2\n"}),
        );
        assert_eq!(edited.len(), 1);
        assert_eq!(edited[0].label(), "edit a.py");
        // a blank line in its place is not a deletion
        let swap = |new: &str| {
            from_call(
                "edit_block",
                &serde_json::json!({"path": "a.py", "old": "x = 1\n", "new": new}),
            )
            .unwrap()
        };
        assert_eq!(swap(""), "edit a.py <<RINGO_END\nx = 1\n==>\nRINGO_END");
        assert_eq!(swap("\n"), "edit a.py <<RINGO_END\nx = 1\n==>\n\nRINGO_END");
        // Embedded bare `==>` in old_text is rejected so it cannot corrupt the heredoc split
        assert_eq!(
            from_call(
                "edit_block",
                &serde_json::json!({"path": "a.py", "old": "a\n==>\nb", "new": "c"})
            ),
            None
        );
        // System prompt includes concise 7B write hint when write=true
        assert!(system(true, true).contains("no need to `diff` or `show` after"));
        assert!(!system(false, false).contains("no need to `diff` or `show` after"));
    }
}
