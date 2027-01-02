use super::claude::claude_tokens;
use crate::limits::{Clock, Limit, LimitKind};
#[test]
fn malformed_stream_lines_are_bounded_escaped_and_fatal() {
    use super::{Parser, Style};
    for (style, adapter) in [(Style::Claude, "claude"), (Style::Codex, "codex"), (Style::Agy, "agy")] {
        let mut parser = Parser::new(style);
        parser.line("");
        parser.line(&format!("\x1b[31m{}", "x".repeat(1000)));
        let reason = parser.finish().unwrap_err();
        assert!(reason.starts_with(&format!("{adapter} line 2 is not a JSON event")));
        assert!(
            reason.contains(r"\u{1b}") && reason.contains('…') && reason.len() < 200,
            "{reason}"
        );
    }
}

use super::*;
use serde_json::json;

fn run(style: Style, lines: &[&str]) -> (Parser, Vec<Note>) {
    let mut p = Parser::new(style);
    let notes = lines.iter().flat_map(|l| p.line(l)).collect();
    (p, notes)
}

#[test]
fn the_gist_of_a_crash_is_its_error_line_not_its_frames_or_footer() {
    let node = "/app/cli.js:10\n    throw e;\n    ^\n\nError: connect ECONNREFUSED 127.0.0.1:443\n    at TCPConnectWrap.afterConnect (node:net:1555:16)\n\nNode.js v22.1.0\n";
    assert_eq!(
        stderr_gist(node).as_deref(),
        Some("Error: connect ECONNREFUSED 127.0.0.1:443")
    );
    let python = "Traceback (most recent call last):\n  File \"x.py\", line 1, in <module>\n    f()\n    ~^^\nValueError: bad input\n";
    assert_eq!(stderr_gist(python).as_deref(), Some("ValueError: bad input"));
    let rust = "thread 'main' panicked at src/main.rs:2:5:\nno config\nnote: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n";
    assert_eq!(stderr_gist(rust).as_deref(), Some("no config"));
    let traced = "thread 'main' panicked at src/main.rs:2:5:\nno config\nstack backtrace:\n   0: rust_begin_unwind\n             at /rustc/abc/library/std/src/panicking.rs:665:5\n   1: main::run\nnote: Some details are omitted, run with `RUST_BACKTRACE=full` for a verbose backtrace.\n";
    assert_eq!(
        stderr_gist(traced).as_deref(),
        Some("no config"),
        "the panic, not its backtrace"
    );
    let after = format!("{traced}Error: connection refused\n");
    assert_eq!(
        stderr_gist(&after).as_deref(),
        Some("Error: connection refused"),
        "a line after a backtrace counts"
    );
    assert_eq!(
        stderr_gist("404: not found\n").as_deref(),
        Some("404: not found"),
        "a number outside a backtrace is no frame"
    );
    assert_eq!(stderr_gist("  one line  \n\n").as_deref(), Some("one line"));
    assert_eq!(stderr_gist(" \n\n"), None);
}

#[test]
fn only_a_reason_the_stream_gave_counts_as_explicit() {
    let (p, _) = run(Style::Claude, &[]);
    assert!(!p.failed_explicitly() && p.finish() == Err("no result event".into()));
    let (p, _) = run(
        Style::Claude,
        &[r#"{"type":"system","subtype":"init","session_id":"s","apiKeySource":"ANTHROPIC_API_KEY"}"#],
    );
    assert!(
        p.failed_explicitly(),
        "a refused API key is a reason of its own: {:?}",
        p.finish()
    );
}

#[test]
fn claude_permission_requests() {
    // Shapes from Claude Code 2.1.316 with --permission-prompt-tool stdio.
    let bash = r#"{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","display_name":"Bash","input":{"command":"mkdir -p d && ls","description":"x"},"permission_suggestions":[{"type":"addRules","rules":[{"toolName":"Bash","ruleContent":"mkdir -p d && ls"}],"behavior":"allow","destination":"localSettings"},{"type":"setMode","mode":"acceptEdits","destination":"session"}]}}"#;
    let mcp = r#"{"type":"control_request","request_id":"r2","request":{"subtype":"can_use_tool","tool_name":"mcp__plugin_design_atlassian__getVisibleJiraProjects","display_name":"GetVisibleJiraProjects","input":{"cloudId":"c"},"permission_suggestions":[{"type":"addRules","rules":[{"toolName":"mcp__plugin_design_atlassian__getVisibleJiraProjects"}],"behavior":"allow","destination":"localSettings"}]}}"#;
    let bare = r#"{"type":"control_request","request_id":"r3","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"make"}}}"#;
    let other = r#"{"type":"control_request","request_id":"r4","request":{"subtype":"hook_callback"}}"#;
    let (_, notes) = run(Style::Claude, &[bash, mcp, bare, other]);
    let asked: Vec<&Permission> = notes
        .iter()
        .filter_map(|n| match n {
            Note::Permission(p) => Some(p),
            _ => None,
        })
        .collect();
    assert_eq!(
        (asked[0].id.as_str(), asked[0].what.as_str(), asked[0].rule.as_str()),
        ("r1", "Bash mkdir -p d && ls", "Bash(mkdir -p d && ls)")
    );
    assert_eq!(
        asked[0].input["description"], "x",
        "the input goes back exactly as sent"
    );
    assert_eq!(
        (asked[1].what.as_str(), asked[1].rule.as_str()),
        (
            "GetVisibleJiraProjects {\"cloudId\":\"c\"}",
            "mcp__plugin_design_atlassian__getVisibleJiraProjects"
        )
    );
    assert_eq!(asked[2].rule, "Bash(make)", "no suggestion: the exact command");
    assert!(notes.contains(&Note::Unserved("r4".into())));
}

// Shapes taken from real codex-cli 0.165.0 `app-server` output (ids shortened, fields trimmed).
const CODEX: &[&str] = &[
    r#"{"id":1,"result":{"userAgent":"ringo/0.165.0"}}"#,
    r#"{"method":"configWarning","params":{"summary":"Ignored unsupported project-local config keys"}}"#,
    r#"{"id":2,"result":{"thread":{"id":"01a1"},"sandbox":{"type":"workspaceWrite"}}}"#,
    r#"{"id":3,"result":{"turn":{"id":"u1","items":[],"status":"inProgress"}}}"#,
    r#"{"method":"item/started","params":{"threadId":"01a1","turnId":"u1","item":{"type":"commandExecution","id":"c1","command":"/bin/zsh -lc 'ls'","status":"inProgress","exitCode":null}}}"#,
    r#"{"method":"item/completed","params":{"threadId":"01a1","turnId":"u1","item":{"type":"commandExecution","id":"c1","command":"/bin/zsh -lc 'ls'","status":"completed","exitCode":0}}}"#,
    r#"{"method":"item/started","params":{"threadId":"01a1","turnId":"u1","item":{"type":"fileChange","id":"f1","changes":[{"path":"/w/solution.py","kind":{"type":"update"},"diff":""}],"status":"inProgress"}}}"#,
    r#"{"method":"item/completed","params":{"threadId":"01a1","turnId":"u1","item":{"type":"fileChange","id":"f1","changes":[{"path":"/w/solution.py","kind":{"type":"update"},"diff":""}],"status":"completed"}}}"#,
    r#"{"method":"item/agentMessage/delta","params":{"threadId":"01a1","turnId":"u1","itemId":"m1","delta":"Done: "}}"#,
    r#"{"method":"item/agentMessage/delta","params":{"threadId":"02b2","turnId":"u9","itemId":"m9","delta":"a subagent's words"}}"#,
    r#"{"method":"item/agentMessage/delta","params":{"threadId":"01a1","turnId":"u1","itemId":"m1","delta":"fixed it."}}"#,
    r#"{"method":"item/completed","params":{"threadId":"01a1","turnId":"u1","item":{"type":"agentMessage","id":"m1","text":"Done: fixed it.","phase":null}}}"#,
    r#"{"method":"thread/tokenUsage/updated","params":{"threadId":"01a1","turnId":"u1","tokenUsage":{"total":{"totalTokens":39523,"inputTokens":38852,"cachedInputTokens":35456,"cacheWriteInputTokens":0,"outputTokens":671,"reasoningOutputTokens":0},"last":{"totalTokens":39523,"inputTokens":38852,"cachedInputTokens":35456,"cacheWriteInputTokens":0,"outputTokens":671,"reasoningOutputTokens":0}}}}"#,
    r#"{"method":"turn/completed","params":{"threadId":"01a1","turn":{"id":"u1","items":[],"status":"completed","error":null}}}"#,
];

#[test]
fn lines_sent_while_a_turn_works() {
    // Claude Code 2.1.316 with --replay-user-messages: the turn's own message echoes first; the owner's line
    // echoes when Claude takes it in, with its next tool result or, when none comes, after the result
    let replay = r#"{"type":"user","isReplay":true,"message":{"role":"user","content":[{"type":"text","text":"x"}]},"parent_tool_use_id":null}"#;
    let call = r#"{"type":"assistant","message":{"id":"a1","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"sleep 8"}}]},"parent_tool_use_id":null}"#;
    let result = r#"{"type":"result","subtype":"success","is_error":false,"result":"first\n\nKIWI"}"#;
    let (taken, _) = run(Style::Claude, &[replay, call, replay, result]);
    assert!(
        taken.settled(1) && !taken.settled(2),
        "taken with the tool result: one result answers both"
    );
    let (mut late, _) = run(Style::Claude, &[replay, call, result]);
    assert!(
        late.settled(0) && !late.settled(1),
        "its result is in, but the owner's line is not taken yet"
    );
    late.line(replay);
    assert!(!late.settled(1), "taken after the result: a run of its own answers it");
    late.line(result);
    assert!(late.settled(1) && late.finish().is_ok(), "two results are one turn");
    // Codex 0.166.0: turn/start answers with the turn's id, which turn/steer names; a refused steer (the turn
    // had ended) is not the turn failing
    let (mut p, notes) = run(Style::Codex, CODEX);
    assert!(notes.contains(&Note::Turn {
        thread: "01a1".into(),
        turn: "u1".into()
    }));
    assert!(p.settled(0) && !p.settled(2));
    assert_eq!(p.line(r#"{"id":100,"result":{"turnId":"u1"}}"#), []);
    assert_eq!(
        p.line(r#"{"id":101,"error":{"code":-32600,"message":"no active turn to steer"}}"#),
        [Note::Refused(1)]
    );
    assert!(p.settled(2) && p.finish().is_ok());
}

#[test]
fn codex_turn() {
    let mut p = Parser::new(Style::Codex).with_turn(serde_json::json!({"id": 3, "method": "turn/start",
            "params": {"input": [{"type": "text", "text": "fix it"}]}}));
    let mut notes = Vec::new();
    let mut writes = Vec::new();
    for line in CODEX {
        notes.extend(p.line(line));
        writes.extend(p.take_writes());
    }
    assert_eq!(p.finish(), Ok(()));
    assert_eq!(p.reply(), "Done: fixed it.");
    // the turn goes in once the thread is known
    assert_eq!(
        writes,
        [r#"{"id":3,"method":"turn/start","params":{"input":[{"type":"text","text":"fix it"}],"threadId":"01a1"}}"#]
    );
    assert!(notes.contains(&Note::Session("01a1".into())));
    assert!(notes.contains(&Note::Activity {
        node: None,
        text: "editing solution.py".into()
    }));
    assert!(notes.contains(&Note::Touched("/w/solution.py".into())));
    assert!(
        notes.contains(&Note::Step("Edit solution.py".into())),
        "a change without a diff names its file"
    );
    assert!(notes.contains(&Note::Tokens(Tokens {
        input: 3396,
        cache_read: 35456,
        cache_write: 0,
        output: 671
    })));
    // the reply streams, the subagent's words stay out of it, and the whole reply replaces the pieces
    let said: Vec<&Note> = notes
        .iter()
        .filter(|n| matches!(n, Note::Partial(_) | Note::Reply(_)))
        .collect();
    assert_eq!(
        said,
        [
            &Note::Partial("Done: ".into()),
            &Note::Partial("fixed it.".into()),
            &Note::Reply("Done: fixed it.".into())
        ]
    );
    assert!(notes.contains(&Note::Log(
        "warning: Ignored unsupported project-local config keys".into()
    )));
    // a command is one line once it ran; its exit code only when it failed
    assert!(
        notes.contains(&Note::Step("$ ls".into())),
        "without the shell Codex runs it in"
    );
    let failed = r#"{"method":"item/completed","params":{"item":{"type":"commandExecution","command":"make test","exitCode":2,"status":"failed"}}}"#;
    assert_eq!(
        run(Style::Codex, &[failed]).1,
        [Note::Step("✗ $ make test · exit 2".into()), Note::Ran],
        "a command may have written files it does not name"
    );
    // a command approval when ask-mode approvals are off is declined at once using the typed Codex response
    let mut p = Parser::new(Style::Codex);
    p.line(r#"{"id":7,"method":"item/commandExecution/requestApproval","params":{"threadId":"01a1"}}"#);
    assert_eq!(p.take_writes(), [r#"{"id":7,"result":{"decision":"decline"}}"#]);
    // an unsupported request of the server's own is still refused with -32601
    p.line(r#"{"id":8,"method":"item/tool/call","params":{"threadId":"01a1"}}"#);
    assert_eq!(
        p.take_writes(),
        [r#"{"id":8,"error":{"code":-32601,"message":"Ringo does not serve this request"}}"#]
    );
}

/// What the owner is shown of a Codex approval, and what is declined because it cannot be shown whole.
#[test]
fn codex_approvals_show_what_they_let_through() {
    // each request is of the turn at work, unless it says otherwise
    let started = || {
        let mut p = Parser::new(Style::Codex).with_codex_approvals(true);
        p.line(r#"{"id":2,"result":{"thread":{"id":"t"}}}"#);
        p.line(r#"{"id":3,"result":{"turn":{"id":"u"}}}"#);
        p.take_writes();
        p
    };
    let of_turn = |params: serde_json::Value| {
        let mut all = serde_json::json!({"threadId": "t", "turnId": "u"});
        all.as_object_mut().unwrap().extend(params.as_object().unwrap().clone());
        all
    };
    let mut p = started();
    let mut ask = |method: &str, params: serde_json::Value| {
        let params = of_turn(params);
        let line = serde_json::json!({"id": 5, "method": format!("item/{method}/requestApproval"), "params": params});
        let asked = p.line(&line.to_string()).into_iter().find_map(|n| match n {
            Note::Permission(p) => Some((p.what, p.rule, p.files)),
            _ => None,
        });
        // what is not shown is answered at once, and with a no
        let answered = p.take_writes();
        match &asked {
            Some(_) => assert!(answered.is_empty(), "{answered:?}"),
            None => assert_eq!(answered, [r#"{"id":5,"result":{"decision":"decline"}}"#]),
        }
        asked.map(|(what, rule, files)| (what.lines().next().unwrap_or("").to_string(), rule, files))
    };
    let command = |more: serde_json::Value| {
        let mut params = serde_json::json!({"itemId": "c", "command": "/bin/zsh -lc 'cargo test'"});
        params
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        params
    };
    let run = "commandExecution";
    let said = |what: &str, rule: &str| Some((what.to_string(), rule.to_string(), Vec::new()));
    let plain = said("Bash cargo test", "Bash(cargo test)");
    assert_eq!(ask(run, command(serde_json::json!({}))), plain);
    assert_eq!(
        ask(
            run,
            command(serde_json::json!({"kind": "command", "networkApprovalContext": null}))
        ),
        plain
    );
    // a host, or keys for a program that runs, is no yes to the command: no rule, so no "this session"
    let host = serde_json::json!({"host": "example.com", "protocol": "https"});
    assert_eq!(
        ask(run, command(serde_json::json!({"networkApprovalContext": host}))),
        said("Network access: https example.com, for: cargo test", "")
    );
    assert_eq!(
        ask(run, serde_json::json!({"itemId": "c", "networkApprovalContext": host})),
        said("Network access: https example.com", "")
    );
    assert_eq!(
        ask(
            run,
            serde_json::json!({"itemId": "c", "kind": "writeStdin", "command": "y"})
        ),
        said("Type into a program that is running: y", "")
    );
    for unknown in [
        serde_json::json!({"kind": "humanCommand"}),
        serde_json::json!({"kind": "later"}),
        serde_json::json!({"kind": 3}),
        serde_json::json!({"networkApprovalContext": {"protocol": "https"}}),
    ] {
        assert_eq!(ask(run, command(unknown.clone())), None, "{unknown}");
    }
    assert_eq!(ask(run, serde_json::json!({"itemId": "c"})), None);
    for other in [
        serde_json::json!({"threadId": "another"}),
        serde_json::json!({"turnId": "another"}),
        serde_json::json!({"threadId": null}),
        serde_json::json!({"turnId": null}),
    ] {
        assert_eq!(ask(run, command(other.clone())), None, "{other}");
    }

    let mut p = started();
    let mut change = |changes: serde_json::Value| {
        let item = serde_json::json!({"id": "f", "type": "fileChange", "changes": changes});
        p.line(&serde_json::json!({"method": "item/started", "params": {"item": item}}).to_string());
        let ask = serde_json::json!({"id": 6, "method": "item/fileChange/requestApproval",
                                    "params": of_turn(serde_json::json!({"itemId": "f"}))});
        let asked = p.line(&ask.to_string()).into_iter().find_map(|n| match n {
            Note::Permission(p) => Some((p.what, p.rule, p.files.join(" "))),
            _ => None,
        });
        assert_eq!(p.take_writes().is_empty(), asked.is_some());
        asked
    };
    let update = |path: &str, to: serde_json::Value| serde_json::json!({"path": path, "diff": "@@", "kind": {"type": "update", "move_path": to}});
    assert_eq!(
        change(serde_json::json!([update("a.rs", serde_json::Value::Null)])),
        Some(("Edit update a.rs".into(), "Edit(a.rs)".into(), "a.rs".into()))
    );
    // the place a file is moved to is a file it writes: shown, and held against the always-ask rules
    assert_eq!(
        change(serde_json::json!([update("a.rs", "/home/me/.claude/a".into())])),
        Some((
            "Edit move a.rs to /home/me/.claude/a".into(),
            String::new(),
            "a.rs /home/me/.claude/a".into()
        ))
    );
    assert_eq!(
        change(serde_json::json!([update("a.rs", serde_json::Value::Null), {"diff": "@@"}])),
        None
    );
    assert_eq!(change(serde_json::json!([update("a.rs", 7.into())])), None);
    // a yes to edit a file for the session is none to delete it
    let of_kind = |kind: serde_json::Value| serde_json::json!([{"path": "a.rs", "diff": "", "kind": kind}]);
    assert_eq!(
        change(of_kind(serde_json::json!({"type": "delete"}))),
        Some(("Edit delete a.rs".into(), String::new(), "a.rs".into()))
    );
    for unclear in [serde_json::Value::Null, serde_json::json!({"type": "chmod"}), 1.into()] {
        assert_eq!(change(of_kind(unclear.clone())), None, "{unclear}");
    }
    assert_eq!(
        change(serde_json::json!([{"path": "a.rs", "kind": {"type": "update"}}])),
        None
    );
}

/// The request as codex-cli 0.179.0 sends it with `mcp_elicitations` granted (its description field left out).
#[test]
fn codex_asks_about_a_tool_call_and_about_nothing_else() {
    let call = |server: &str, tool: &str, params: &str| {
        format!(
            r#"{{"method":"mcpServer/elicitation/request","id":0,"params":{{"threadId":"01a1","turnId":"u1","serverName":"{server}","environmentId":null,"mode":"form","_meta":{{"codex_approval_kind":"mcp_tool_call","tool_name":"{tool}","tool_params":{params}}},"message":"Allow?","requestedSchema":{{"type":"object","properties":{{}}}}}}}}"#
        )
    };
    let asked = |line: &str| {
        let mut p = Parser::new(Style::Codex);
        let notes = p.line(line);
        assert!(p.take_writes().is_empty(), "the owner answers");
        notes
            .into_iter()
            .find_map(|n| match n {
                Note::Permission(p) => Some(p),
                _ => None,
            })
            .unwrap()
    };
    let p = asked(&call("ringo_work", "do", r#"{"steps":"show a\nrun make\nrun ls"}"#));
    assert_eq!(
        (p.id.as_str(), p.tool.as_str(), p.what.as_str()),
        ("0", super::WORK, "run make\nrun ls")
    );
    assert_eq!(p.input["steps"], "show a\nrun make\nrun ls");
    let p = asked(&call("jira", "create", r#"{"title":"x"}"#));
    assert_eq!(
        (p.what.as_str(), p.rule.as_str()),
        (r#"jira create {"title":"x"}"#, "mcp__jira__create")
    );
    // a form some server wants filled in
    let mut p = Parser::new(Style::Codex);
    p.line(r#"{"method":"mcpServer/elicitation/request","id":1,"params":{"serverName":"jira","mode":"form","message":"Your name?"}}"#);
    assert!(p.take_writes()[0].contains("does not serve"));
    // a call that does not say what it would do is not taken for one that does nothing
    for params in ["null", r#""run make""#] {
        let notes = p.line(&call("ringo_work", "do", params));
        assert!(!notes.iter().any(|n| matches!(n, Note::Permission(_))), "{params}");
        assert!(p.take_writes()[0].contains("does not serve"));
    }
}

#[test]
fn claude_tool_calls_show_once_with_what_came_of_them() {
    let call = |id: &str, name: &str, input: &str| {
        format!(
            r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"{id}","name":"{name}","input":{input}}}]}},"parent_tool_use_id":null}}"#
        )
    };
    let result = |id: &str, content: &str, error: bool| {
        format!(
            r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"{id}","content":{content},"is_error":{error}}}]}},"parent_tool_use_id":null}}"#
        )
    };
    let lines = [
        call("g", "Grep", r#"{"pattern":"fn parse","path":"/w/src/"}"#),
        call("r", "Read", r#"{"file_path":"/w/src/a.rs"}"#),
        call("b", "Bash", r#"{"command":"cargo test"}"#),
        call("e", "Edit", r#"{"file_path":"/w/src/a.rs"}"#),
        result("r", r#""1\tuse x;\n2\tfn a() {}""#, false),
        result("g", r#"[{"type":"text","text":"Found 3 files\nsrc/a.rs"}]"#, false),
        result(
            "b",
            r#""<tool_use_error>Permission to use Bash has been denied.</tool_use_error>""#,
            true,
        ),
        CLAUDE[6].to_string(),
    ];
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    let shown: Vec<Note> = run(Style::Claude, &lines)
        .1
        .into_iter()
        .filter(|n| matches!(n, Note::Step(_) | Note::Looked { .. }))
        .collect();
    assert_eq!(
        shown,
        [
            // a read and a search that went through are counted, each with its log line
            Note::Looked {
                kind: "read",
                text: "Read a.rs · 2 lines".into()
            },
            Note::Looked {
                kind: "search",
                text: "Grep fn parse in src · Found 3 files".into()
            },
            Note::Step("✗ $ cargo test · Permission to use Bash has been denied.".into()),
            Note::Step("◌ Edit a.rs".into()), // no result before the turn ended
        ]
    );
    // a connector call marks the turn, so its follow-up keeps the connectors; nothing else does
    let connector = |name: &str| {
        run(Style::Claude, &[&call("m", name, "{}")])
            .1
            .contains(&Note::Connector)
    };
    assert!(connector("mcp__claude_ai_ClickUp__clickup_filter_tasks") && !connector("Read"));
    let codex_mcp = r#"{"method":"item/started","params":{"item":{"type":"mcpToolCall","id":"m1","server":"codex_apps","tool":"gmail_search"}}}"#;
    assert!(run(Style::Codex, &[codex_mcp]).1.contains(&Note::Connector));
    let limited = [
        call("l", "Grep", r#"{"pattern":"x"}"#),
        result("l", r#""Found 50 files limit: 50, offset: 0\na.rs""#, false),
    ];
    let limited: Vec<&str> = limited.iter().map(String::as_str).collect();
    let shown: Vec<Note> = run(Style::Claude, &limited)
        .1
        .into_iter()
        .filter(|n| matches!(n, Note::Looked { .. }))
        .collect();
    assert_eq!(
        shown,
        [Note::Looked {
            kind: "search",
            text: "Grep x · Found 50 files (limit 50)".into()
        }]
    );
}

#[test]
fn ringos_own_tool_shows_its_steps_and_marks_the_files() {
    let (server, tool) = (crate::workbench::mcp::SERVER, crate::workbench::mcp::TOOL);
    let name = format!("mcp__{server}__{tool}");
    assert_eq!(name, super::WORK);
    let steps = "show src/a.rs#load\nedit src/a.rs#load 1 ==> 2\nrun make";
    let reply = "== src/a.rs:3-9 load\n3 fn load() {\n== edited src/a.rs +1 -1\n-4 1\n+4 2\n== run make · exit 2, 0.1s\nno rule\n== run make -k · exit 0, 0.1s\n== find x: 2 lines in 1 file\n== ./ 4 files, 26 lines\n!! edit b.rs: no such file\n== wrote src/c.rs +9 -0\n";
    let content = serde_json::json!([{"type": "text", "text": reply}]);
    let call = |parent: Option<&str>| {
        serde_json::json!({"type": "assistant", "parent_tool_use_id": parent,
            "message": {"content": [{"type": "tool_use", "id": "w", "name": name, "input": {"steps": steps}}]}})
        .to_string()
    };
    let done = |parent: Option<&str>| {
        serde_json::json!({"type": "user", "parent_tool_use_id": parent, "message": {"content": [
            {"type": "tool_result", "tool_use_id": "w", "content": content, "is_error": false}]}})
        .to_string()
    };
    let expect = [
        Note::Read("src/a.rs".into()),
        Note::Looked {
            kind: "read",
            text: "read src/a.rs:3-9".into(),
        },
        Note::Touched("src/a.rs".into()),
        Note::Step("Edit src/a.rs · +1 −1".into()),
        Note::Ran,
        Note::Step("✗ $ make · exit 2".into()),
        Note::Ran,
        Note::Step("$ make -k · exit 0".into()),
        Note::Looked {
            kind: "search",
            text: "find x: 2 lines in 1 file".into(),
        },
        Note::Looked {
            kind: "read",
            text: "read ./".into(),
        },
        Note::Step("✗ edit b.rs: no such file".into()),
        Note::Touched("src/c.rs".into()),
        Note::Step("Write src/c.rs · +9 −0".into()),
    ];
    let notes = run(Style::Claude, &[&call(None), &done(None)]).1;
    let at = notes.iter().position(|n| *n == expect[0]).expect("the reply's notes");
    assert_eq!(notes[at..at + expect.len()], expect);
    assert!(!notes.contains(&Note::Connector));
    assert!(notes.contains(&Note::Activity {
        node: None,
        text: "show src/a.rs#load".into()
    }));
    let reply = "== start! npm run dev · runs as @1\n(nothing printed yet)\n== @1 npm run dev · still runs after 9s\n== @2 agent look · done, 3s\n== @1 12 lines\n== stopped @1 npm run dev\n== term python3 -q · runs as @3\n>>>\n== typed 6*7 into @3\n42\n";
    let result = serde_json::json!({"content": [{"type": "text", "text": reply}]});
    let logged: Vec<_> = super::work_notes(&result)
        .into_iter()
        .filter(|n| *n != Note::Ran)
        .collect();
    let expect_there = [
        Note::Step("$ npm run dev · runs as @1".into()),
        Note::Step("@1 npm run dev · still runs after 9s".into()),
        Note::Looked {
            kind: "read",
            text: "read @1".into(),
        },
        Note::Step("Stop @1 npm run dev".into()),
        Note::Step("$ python3 -q · runs as @3".into()),
        Note::Step("typed 6*7 into @3".into()),
    ];
    assert_eq!(logged, expect_there);
    let below = run(Style::Claude, &[&call(Some("p")), &done(Some("p"))]).1;
    assert!(below.contains(&expect[2]) && !below.contains(&expect[3]), "{below:?}");
    let item = |status: &str, result: serde_json::Value| {
        serde_json::json!({"method": if status == "inProgress" { "item/started" } else { "item/completed" }, "params": {"item": {
            "type": "mcpToolCall", "id": "m", "server": server, "tool": tool, "status": status,
            "arguments": {"steps": steps}, "result": result}}})
        .to_string()
    };
    let codex = [
        item("inProgress", serde_json::Value::Null),
        item("completed", serde_json::json!({"content": content})),
    ];
    let notes = run(Style::Codex, &[&codex[0], &codex[1]]).1;
    assert!(
        expect.iter().all(|n| notes.contains(n)) && !notes.contains(&Note::Connector),
        "{notes:?}"
    );
}

#[test]
fn steps_read_as_what_they_did_and_edits_show_their_lines() {
    let call = |id: &str, name: &str, input: serde_json::Value| {
        serde_json::json!({"type": "assistant",
            "message": {"content": [{"type": "tool_use", "id": id, "name": name, "input": input}]},
            "parent_tool_use_id": null})
        .to_string()
    };
    let done = |id: &str, content: serde_json::Value| {
        serde_json::json!({"type": "user", "message": {"content": [
            {"type": "tool_result", "tool_use_id": id, "content": content, "is_error": false}]}, "parent_tool_use_id": null}).to_string()
    };
    let lines = [
        call(
            "b",
            "Bash",
            serde_json::json!({"command": "cd /w && npm test -- --run 2>&1 | tail -5", "description": "Run the tests"}),
        ),
        done("b", "ok".into()),
        call(
            "e",
            "Edit",
            serde_json::json!({"file_path": "/w/a.rs", "old_string": "fn a() {\n    let x = 1;\n    x\n}",
                                                 "new_string": "fn a() {\n    let x = 2;\n    x\n}"}),
        ),
        done("e", "ok".into()),
        call(
            "w",
            "Write",
            serde_json::json!({"file_path": "/w/b.rs", "content": "1\n2\n3\n4\n5\n6"}),
        ),
        done("w", "ok".into()),
        call("i", "Read", serde_json::json!({"file_path": "/w/shot.png"})),
        done("i", serde_json::json!([{"type": "image", "source": {}}])),
        CLAUDE[6].to_string(),
    ];
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    let shown: Vec<Note> = run(Style::Claude, &lines)
        .1
        .into_iter()
        .filter(|n| matches!(n, Note::Step(_) | Note::Looked { .. }))
        .collect();
    assert_eq!(
        shown,
        [
            Note::Step("Run the tests".into()), // Claude's own words for the command, not the shell line
            Note::Step("Edit a.rs · +1 −1\n- let x = 1;\n+ let x = 2;".into()), // the lines it changed, without their shared indent
            Note::Step("Write b.rs · 6 lines\n+ 1\n+ 2\n+ 3\n+ 4\n… 2 more lines".into()),
            Note::Looked {
                kind: "read",
                text: "Read shot.png · image".into()
            },
        ]
    );
    // Codex: a command that only looked is counted; another reads without its shell; a change shows its diff
    let codex = [
        r#"{"method":"item/completed","params":{"item":{"type":"commandExecution","command":"/bin/zsh -lc 'sed -n 1,40p a.rs'","exitCode":0,"status":"completed","commandActions":[{"type":"read","command":"sed -n 1,40p a.rs","name":"a.rs","path":"/w/a.rs"}]}}}"#,
        r#"{"method":"item/completed","params":{"item":{"type":"commandExecution","command":"/bin/zsh -lc 'cargo test'","exitCode":0,"status":"completed","commandActions":[{"type":"unknown","command":"cargo test"}]}}}"#,
        r#"{"method":"item/completed","params":{"item":{"type":"fileChange","id":"f","status":"completed","changes":[{"path":"/w/a.rs","kind":{"type":"update","move_path":null},"diff":"--- a/a.rs\n+++ b/a.rs\n@@ -1,3 +1,3 @@\n fn a() {\n-    1\n+    2\n }\n"},{"path":"/w/n.rs","kind":{"type":"add"},"diff":"one\ntwo\n"}]}}}"#,
    ];
    let notes: Vec<Note> = codex.iter().flat_map(|l| Parser::new(Style::Codex).line(l)).collect();
    assert_eq!(
        notes,
        [
            Note::Looked {
                kind: "read",
                text: "read a.rs".into()
            }, // only looked: no Ran
            Note::Read("/w/a.rs".into()), // and the file it read is the working set
            Note::Step("$ cargo test".into()),
            Note::Ran,
            Note::Step("Edit a.rs · +1 −1\n- 1\n+ 2".into()),
            Note::Step("Write n.rs · 2 lines\n+ one\n+ two".into()),
        ]
    );
    // a changed line whose text starts with -- or ++ counts; a new file with an @@ line is still content; a
    // failed change is marked failed even when it names no file
    let change = |kind: &str, diff: &str, status: &str| {
        serde_json::json!({"method": "item/completed", "params": {"item": {
            "type": "fileChange", "status": status, "changes": if diff.is_empty() { serde_json::json!([]) } else {
                serde_json::json!([{"path": "/w/q.sql", "kind": {"type": kind}, "diff": diff}]) }}}})
        .to_string()
    };
    let step = |line: String| Parser::new(Style::Codex).line(&line);
    assert_eq!(
        step(change(
            "update",
            "--- a/q.sql\n+++ b/q.sql\n@@ -1,2 +1,2 @@\n--- old note\n+++i;\n select 1;\n",
            "completed"
        )),
        [Note::Step("Edit q.sql · +1 −1\n- -- old note\n+ ++i;".into())]
    );
    assert_eq!(
        step(change("add", "notes\n@@ -1 +1 @@\n-x\n", "completed")),
        [Note::Step("Write q.sql · 3 lines\n+ notes\n+ @@ -1 +1 @@\n+ -x".into())]
    );
    assert_eq!(step(change("update", "", "failed")), [Note::Step("✗ edit".into())]);
}

#[test]
fn the_files_a_turn_read_are_noted() {
    // Codex: a read action that went through names its file; a failed command's does not; a command without a path
    let read = |code: i64, path: &str| {
        format!(
            r#"{{"method":"item/completed","params":{{"item":{{"type":"commandExecution","command":"sed -n 1,9p a.rs","exitCode":{code},"status":"completed","commandActions":[{{"type":"read","command":"sed -n 1,9p a.rs","name":"a.rs","path":"{path}"}}]}}}}}}"#
        )
    };
    let notes = |line: String| Parser::new(Style::Codex).line(&line);
    assert!(notes(read(0, "/w/a.rs")).contains(&Note::Read("/w/a.rs".into())));
    assert!(
        !notes(read(1, "/w/a.rs")).iter().any(|n| matches!(n, Note::Read(_))),
        "a failed command read nothing we know"
    );
    assert!(
        !notes(read(0, "")).iter().any(|n| matches!(n, Note::Read(_))),
        "no path, no file"
    );
    // Claude: Read and NotebookRead name their file; an edit is Touched, not Read
    let call = |name: &str, input: &str| {
        format!(
            r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"t","name":"{name}","input":{input}}}]}},"parent_tool_use_id":null}}"#
        )
    };
    let (r, n, e) = (
        call("Read", r#"{"file_path":"/w/src/a.rs"}"#),
        call("NotebookRead", r#"{"notebook_path":"/w/n.ipynb"}"#),
        call("Edit", r#"{"file_path":"/w/src/b.rs"}"#),
    );
    let claude = run(Style::Claude, &[r.as_str(), n.as_str(), e.as_str()]).1;
    let read_notes: Vec<&Note> = claude.iter().filter(|n| matches!(n, Note::Read(_))).collect();
    assert_eq!(
        read_notes,
        [&Note::Read("/w/src/a.rs".into()), &Note::Read("/w/n.ipynb".into())]
    );
    assert!(claude.contains(&Note::Touched("/w/src/b.rs".into())));
    let notebook = call("NotebookEdit", r#"{"notebook_path":"/w/n.ipynb","new_source":"1"}"#);
    let claude = run(Style::Claude, &[notebook.as_str()]).1;
    assert!(claude.contains(&Note::Touched("/w/n.ipynb".into())), "{claude:?}");
}

#[test]
fn a_codex_move_names_both_files() {
    let line = r#"{"method":"item/started","params":{"threadId":"01a1","turnId":"u1","item":{"type":"fileChange","id":"f1","changes":[{"path":"/w/a.rs","kind":{"type":"update","move_path":"/w/b.rs"},"diff":""},{"path":"/w/c.rs","kind":{"type":"update","move_path":null},"diff":""}],"status":"inProgress"}}}"#;
    let notes = run(Style::Codex, &[line]).1;
    let touched: Vec<&Note> = notes.iter().filter(|n| matches!(n, Note::Touched(_))).collect();
    let named = ["/w/a.rs", "/w/b.rs", "/w/c.rs"].map(|path| Note::Touched(path.into()));
    assert_eq!(touched, named.iter().collect::<Vec<_>>());
}

#[test]
fn a_claude_turn_counts_its_tokens_as_it_goes() {
    // One API message arrives as one event per content block, each carrying the message's usage: it counts once.
    let event = |id: &str, out: u64| {
        format!(
            r#"{{"type":"assistant","message":{{"id":"{id}","content":[],"usage":{{"input_tokens":2,"cache_creation_input_tokens":100,"cache_read_input_tokens":1000,"output_tokens":{out}}}}},"parent_tool_use_id":null}}"#
        )
    };
    let lines = [event("m1", 5), event("m1", 5), event("m2", 3), event("m2", 9)];
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    let live: Vec<u64> = run(Style::Claude, &lines)
        .1
        .into_iter()
        .filter_map(|n| if let Note::Live(t) = n { Some(t.total()) } else { None })
        .collect();
    assert_eq!(live, [1107, 1107, 2212, 2218]);
    let context: Vec<u64> = run(Style::Claude, &lines)
        .1
        .into_iter()
        .filter_map(|n| if let Note::Context(n) = n { Some(n) } else { None })
        .collect();
    assert_eq!(
        context.last(),
        Some(&1111),
        "the latest call's window, not the turn's sum"
    );
    let sub = event("m3", 1).replace(r#""parent_tool_use_id":null"#, r#""parent_tool_use_id":"toolu_1""#);
    assert!(
        !run(Style::Claude, &[sub.as_str()])
            .1
            .iter()
            .any(|n| matches!(n, Note::Context(_))),
        "nor a subagent's"
    );
    assert!(
        run(Style::Codex, &[CODEX[12]]).1.contains(&Note::Context(38852 + 671)),
        "codex: its last call"
    );
}

#[test]
fn codex_fails_closed() {
    let (p, _) = run(Style::Codex, &CODEX[..13]); // no turn/completed
    assert!(p.finish().is_err());
    let (p, notes) = run(Style::Codex, &[CODEX[2], "not json", CODEX[11], CODEX[13]]);
    assert!(p.finish().is_err() && notes.iter().any(|n| matches!(n, Note::Fail(_))));
    let failed = r#"{"method":"turn/completed","params":{"threadId":"01a1","turn":{"id":"u1","items":[],"status":"failed","error":{"message":"usage limit"}}}}"#;
    assert!(
        run(Style::Codex, &[CODEX[2], failed])
            .0
            .finish()
            .unwrap_err()
            .contains("usage limit")
    );
    let refused = r#"{"id":2,"error":{"code":-32603,"message":"thread/resume failed: no rollout"}}"#;
    assert!(
        run(Style::Codex, &[refused])
            .0
            .finish()
            .unwrap_err()
            .contains("no rollout")
    );
    // a retried stream error is only logged; one that is not retried ends the turn
    let retry =
        r#"{"method":"error","params":{"threadId":"01a1","willRetry":true,"error":{"message":"stream disconnected"}}}"#;
    let (p, notes) = run(Style::Codex, &[CODEX[2], retry, CODEX[11], CODEX[13]]);
    assert_eq!(p.finish(), Ok(()));
    assert!(notes.contains(&Note::Log("retrying: stream disconnected".into())));
    let fatal = retry.replace("true", "false");
    assert!(
        run(Style::Codex, &[CODEX[2], &fatal])
            .0
            .finish()
            .unwrap_err()
            .contains("stream disconnected")
    );
}

#[test]
fn a_resumed_claude_turn_counts_its_own_tokens_and_reports_the_plan() {
    // A second turn of one session: modelUsage is the session's so far, model_usage_since_last_result this run's.
    let result = r#"{"type":"result","subtype":"success","is_error":false,"result":"ok","usage":{"input_tokens":24,"cache_creation_input_tokens":1,"cache_read_input_tokens":2,"output_tokens":10630},"modelUsage":{"claude-opus-5-5":{"inputTokens":26,"outputTokens":13070,"cacheReadInputTokens":3,"cacheCreationInputTokens":1}},"model_usage_since_last_result":{"claude-opus-5-5":{"inputTokens":24,"outputTokens":10630,"cacheReadInputTokens":2,"cacheCreationInputTokens":1}}}"#;
    let limits = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","unifiedWindows":{"five_hour":{"utilization":0.21,"resetsAt":1793332800}}}}"#;
    let (_, notes) = run(Style::Claude, &[CLAUDE[0], limits, result]);
    assert!(
        notes.contains(&Note::Tokens(Tokens {
            input: 24,
            cache_write: 1,
            cache_read: 2,
            output: 10630
        })),
        "{notes:?}"
    );
    assert!(
        notes
            .iter()
            .any(|n| matches!(n, Note::Limits(i) if i["unifiedWindows"]["five_hour"]["utilization"] == 0.21))
    );
    // a resumed run that made no model call: an empty per-run count is zero, not the whole session's again
    let none = r#"{"type":"result","subtype":"success","is_error":false,"result":"ok","modelUsage":{"m":{"inputTokens":26,"outputTokens":13070}},"model_usage_since_last_result":{}}"#;
    assert!(
        run(Style::Claude, &[CLAUDE[0], none])
            .1
            .contains(&Note::Tokens(Tokens::default()))
    );
    // older Claude Code without the per-run field: modelUsage, said to be the running total it is
    let old = r#"{"type":"result","subtype":"success","is_error":false,"result":"ok","modelUsage":{"m":{"inputTokens":5,"outputTokens":6}}}"#;
    assert!(
        run(Style::Claude, &[CLAUDE[0], old])
            .1
            .contains(&Note::TokensSoFar(Tokens {
                input: 5,
                output: 6,
                ..Tokens::default()
            }))
    );
}

#[test]
fn a_codex_turn_that_fails_or_stops_still_counts_what_it_used() {
    let usage = CODEX[12]; // thread/tokenUsage/updated
    let failed = r#"{"method":"turn/completed","params":{"threadId":"01a1","turn":{"id":"u1","items":[],"status":"failed","error":{"message":"usage limit"}}}}"#;
    for lines in [&[CODEX[2], usage, failed][..], &[CODEX[2], usage][..]] {
        // failed; stopped before turn/completed
        let (mut p, notes) = run(Style::Codex, lines);
        assert!(!notes.iter().any(|n| matches!(n, Note::Tokens(_))));
        assert_eq!(
            p.leftover(Clock::now()),
            [Note::Tokens(Tokens {
                input: 3396,
                cache_read: 35456,
                cache_write: 0,
                output: 671
            })]
        );
        assert!(p.leftover(Clock::now()).is_empty(), "counted once");
    }
    let (mut p, _) = run(Style::Codex, CODEX);
    assert!(
        p.leftover(Clock::now()).is_empty(),
        "a completed turn was counted at turn/completed"
    );
}

#[test]
fn the_agents_cli_version_is_read_from_what_it_already_sends() {
    let codex = r#"{"id":1,"result":{"userAgent":"codex_cli_rs/0.170.0 (Ubuntu 22.04.5; x86_64) WSL (ringo; 1)"}}"#;
    assert_eq!(run(Style::Codex, &[codex]).1, vec![Note::CliVersion("0.170.0".into())]);
    // the existing fixture's answer carries one too; an answer with none says nothing
    assert_eq!(
        run(Style::Codex, &[CODEX[0]]).1,
        vec![Note::CliVersion("0.165.0".into())]
    );
    assert!(run(Style::Codex, &[r#"{"id":1,"result":{}}"#]).1.is_empty());
    assert!(
        run(Style::Codex, &[r#"{"id":1,"result":{"userAgent":"weird"}}"#])
            .1
            .is_empty()
    );
    let claude = r#"{"type":"system","subtype":"init","session_id":"s","apiKeySource":"none","claude_code_version":"2.1.330","model":"m"}"#;
    let notes = run(Style::Claude, &[claude]).1;
    assert!(notes.contains(&Note::CliVersion("2.1.330".into())), "{notes:?}");
    // a Claude init without the field (older builds), and agy (its stream names no version): nothing
    assert!(
        !run(
            Style::Claude,
            &[r#"{"type":"system","subtype":"init","session_id":"s","apiKeySource":"none"}"#]
        )
        .1
        .iter()
        .any(|n| matches!(n, Note::CliVersion(_)))
    );
    assert!(
        !run(
            Style::Agy,
            &[r#"{"event":"init","conversation_id":"c","init":{"cwd":"/w"}}"#]
        )
        .1
        .iter()
        .any(|n| matches!(n, Note::CliVersion(_)))
    );
}

#[test]
fn codex_subagents() {
    let spawn = r#"{"method":"item/completed","params":{"item":{"type":"collabAgentToolCall","tool":"spawnAgent","prompt":"audit parser","receiverThreadIds":["t2"],"agentsStates":{"t2":{"status":"running"}}}}}"#;
    let end = r#"{"method":"item/completed","params":{"item":{"type":"collabAgentToolCall","tool":"wait","receiverThreadIds":["t2"],"agentsStates":{"t2":{"status":"completed"}}}}}"#;
    let (_, notes) = run(Style::Codex, &[spawn, end]);
    assert_eq!(notes.iter().filter(|n| matches!(n, Note::Subagent { .. })).count(), 1);
    assert!(notes.contains(&Note::Subagent {
        id: "t2".into(),
        label: "audit parser".into()
    }));
    assert!(notes.contains(&Note::SubagentEnd {
        id: "t2".into(),
        ok: true
    }));
}

// Shapes taken from real Claude Code 2.1.312 stream-json output; the subagent lines follow its
// parent_tool_use_id convention.
const CLAUDE: &[&str] = &[
    r#"{"type":"system","subtype":"init","session_id":"6d74","apiKeySource":"none","tools":["Task","Read"]}"#,
    r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"tu1","name":"Task","input":{"subagent_type":"Explore","description":"find callers","prompt":"..."}}]},"parent_tool_use_id":null}"#,
    r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"tu2","name":"Grep","input":{"pattern":"fn parse"}}]},"parent_tool_use_id":"tu1"}"#,
    r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tu1","content":"found 3"}]},"parent_tool_use_id":null}"#,
    r#"{"type":"assistant","message":{"content":[{"type":"text","text":"OK"}]},"parent_tool_use_id":null}"#,
    r#"{"type":"rate_limit_event"}"#,
    r#"{"type":"result","subtype":"success","is_error":false,"result":"OK","session_id":"6d74","usage":{"input_tokens":2,"cache_creation_input_tokens":5181,"cache_read_input_tokens":11382,"output_tokens":4},"modelUsage":{"claude-opus-5-5":{"inputTokens":2,"outputTokens":4,"cacheReadInputTokens":11382,"cacheCreationInputTokens":5181}}}"#,
];

#[test]
fn claude_turn_with_subagent() {
    let (p, notes) = run(Style::Claude, CLAUDE);
    assert_eq!(p.finish(), Ok(()));
    assert_eq!(p.reply(), "OK");
    assert!(notes.contains(&Note::Subagent {
        id: "tu1".into(),
        label: "Explore: find callers".into()
    }));
    assert!(notes.contains(&Note::Activity {
        node: Some("tu1".into()),
        text: "Grep fn parse".into()
    }));
    assert!(notes.contains(&Note::SubagentEnd {
        id: "tu1".into(),
        ok: true
    }));
    assert!(notes.contains(&Note::TokensSoFar(Tokens {
        input: 2,
        cache_write: 5181,
        cache_read: 11382,
        output: 4
    })));
}

#[test]
fn replies_stream_as_they_are_written() {
    // Shapes from the Agent SDK's streaming docs: text deltas of the main conversation, then the whole block.
    let delta = |text: &str, parent: &str| {
        format!(
            r#"{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"{text}"}}}},"parent_tool_use_id":{parent}}}"#
        )
    };
    let input = r#"{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{"}}}"#;
    let whole = r#"{"type":"assistant","message":{"id":"m","content":[{"type":"text","text":"Hello"}]},"parent_tool_use_id":null}"#;
    let lines = [
        delta("Hel", "null"),
        delta("lo", "null"),
        input.to_string(),
        delta("x", "\"tu1\""),
        whole.to_string(),
    ];
    let notes = run(Style::Claude, &lines.iter().map(String::as_str).collect::<Vec<_>>()).1;
    let shown: Vec<&Note> = notes
        .iter()
        .filter(|n| matches!(n, Note::Partial(_) | Note::Reply(_)))
        .collect();
    assert_eq!(
        shown,
        [
            &Note::Partial("Hel".into()),
            &Note::Partial("lo".into()),
            &Note::Reply("Hello".into())
        ],
        "tool input and a subagent's text are not the reply"
    );
    let agy =
        r#"{"event":"step_update","step_update":{"state":"ACTIVE","step_type":"agent_response","text_delta":"Fix"}}"#;
    assert!(run(Style::Agy, &[agy]).1.contains(&Note::Partial("Fix".into())));
}

#[test]
fn the_row_says_what_claude_does_before_a_block_is_whole() {
    // Shapes from Claude Code 2.1.316 (a real turn: a request, 12 s of thinking, then a tool call written in 136
    // pieces): each shows as the turn's activity while it happens, not once the block ends.
    let se = |event: &str, parent: &str| {
        format!(r#"{{"type":"stream_event","event":{event},"parent_tool_use_id":{parent}}}"#)
    };
    let piece = |json: &str| {
        se(
            &format!(
                r#"{{"type":"content_block_delta","index":1,"delta":{{"type":"input_json_delta","partial_json":"{json}"}}}}"#
            ),
            "null",
        )
    };
    let big = "x".repeat(600);
    let lines = [
        r#"{"type":"system","subtype":"status","status":"requesting"}"#.to_string(),
        se(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            "null",
        ),
        r#"{"type":"system","subtype":"thinking_tokens","estimated_tokens":1300,"estimated_tokens_delta":150}"#
            .to_string(),
        se(
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t","name":"Write","input":{}}}"#,
            "null",
        ),
        piece(&big),
        piece(&big),
        piece(&big),
        se(r#"{"type":"content_block_stop","index":1}"#, "null"),
        piece(&big), // a piece of no open call: nothing
        se(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            "\"tu1\"",
        ),
    ];
    let notes = run(Style::Claude, &lines.iter().map(String::as_str).collect::<Vec<_>>()).1;
    let rows: Vec<&str> = notes
        .iter()
        .filter_map(|n| match n {
            Note::Activity { node: None, text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        rows,
        [
            "thinking",
            "thinking",
            "thinking · ~1.3k tokens",
            "Write",
            "Write (1.2k characters so far)"
        ],
        "the input's size shows once per 1k characters; a subagent's blocks are not the turn's"
    );
}

#[test]
fn a_refused_read_is_said_to_the_owner_once() {
    let call = |id: &str| {
        format!(
            r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"{id}","name":"Bash","input":{{"command":"ls ~/Library"}}}}]}},"parent_tool_use_id":null}}"#
        )
    };
    let result = |id: &str| {
        format!(
            r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"{id}","content":"ls: Chrome: Operation not permitted\ntotal 0","is_error":false}}]}},"parent_tool_use_id":null}}"#
        )
    };
    let lines = [call("a"), result("a"), call("b"), result("b")];
    let notes = run(Style::Claude, &lines.iter().map(String::as_str).collect::<Vec<_>>()).1;
    let said = |notes: &[Note]| {
        notes
            .iter()
            .filter(|n| matches!(n, Note::Log(l) if l.contains("may still be there")))
            .count()
    };
    assert_eq!(said(&notes), 1, "once a turn: {notes:?}");
    let codex = r#"{"method":"item/completed","params":{"item":{"type":"commandExecution","command":"ls ~/Library/x","exitCode":1,"status":"failed","aggregatedOutput":"ls: x: Operation not permitted"}}}"#;
    assert_eq!(said(&run(Style::Codex, &[codex]).1), 1);
    let fine = r#"{"method":"item/completed","params":{"item":{"type":"commandExecution","command":"ls","exitCode":0,"status":"completed","aggregatedOutput":"a.rs"}}}"#;
    assert_eq!(said(&run(Style::Codex, &[fine]).1), 0);
    // a command in Ringo's own sandbox: a write that was stopped is not called a read
    let walled = format!(
        r#"{{"method":"item/completed","params":{{"item":{{"type":"mcpToolCall","server":"ringo_work","tool":"do","status":"completed","result":{{"content":[{{"type":"text","text":"== ran touch .git/x · exit 1\ntouch: .git/x: Operation not permitted\n{}"}}]}}}}}}}}"#,
        crate::workbench::WALLED
    );
    let notes = run(Style::Codex, &[&walled]).1;
    assert_eq!(said(&notes), 1, "{notes:?}");
    assert!(
        notes
            .iter()
            .any(|n| matches!(n, Note::Log(l) if l.contains("Ringo's sandbox"))),
        "{notes:?}"
    );
}

#[test]
fn a_compaction_is_logged() {
    // The shape the Agent SDK documents for `/compact` on a resumed session.
    let boundary =
        r#"{"type":"system","subtype":"compact_boundary","compact_metadata":{"trigger":"manual","pre_tokens":41230}}"#;
    // the size it held no longer holds: unknown (0) until the next turn's calls report it, or the size it says
    assert_eq!(
        run(Style::Claude, &[boundary]).1,
        [
            Note::Log("compacted the conversation (it held 41230 tokens)".into()),
            Note::Context(0),
            Note::Compacted
        ]
    );
    // a subagent's own compaction is logged but is not the root conversation's: no Compacted, no size change
    let sub = boundary.replace(
        r#""subtype":"compact_boundary","#,
        r#""subtype":"compact_boundary","parent_tool_use_id":"toolu_1","#,
    );
    let notes = run(Style::Claude, &[sub.as_str()]).1;
    assert!(
        !notes.contains(&Note::Compacted) && !notes.iter().any(|n| matches!(n, Note::Context(_))),
        "{notes:?}"
    );
    // Codex: the completed item on this turn's thread is the event; one on a subagent's thread is ignored
    let own = r#"{"method":"item/completed","params":{"threadId":"t-1","item":{"type":"contextCompaction"}}}"#;
    let other = r#"{"method":"item/completed","params":{"threadId":"t-sub","item":{"type":"contextCompaction"}}}"#;
    let start = r#"{"id":2,"result":{"thread":{"id":"t-1"}}}"#;
    let codex = run(Style::Codex, &[start, other, own]).1;
    assert_eq!(codex.iter().filter(|n| **n == Note::Compacted).count(), 1, "{codex:?}");
    assert!(!run(Style::Codex, &[start, other]).1.contains(&Note::Compacted));
    let sized = boundary.replace(r#""pre_tokens":41230"#, r#""pre_tokens":41230,"post_tokens":9100"#);
    assert!(run(Style::Claude, &[sized.as_str()]).1.contains(&Note::Context(9100)));
    let done = r#"{"type":"result","subtype":"success","is_error":false,"result":""}"#;
    let (p, _) = run(Style::Claude, &[boundary, done]);
    assert_eq!(p.finish(), Ok(()), "a compaction that says nothing is still done");
    let (p, _) = run(Style::Claude, &[done]);
    assert!(p.finish().is_err(), "any other turn without a reply fails closed");
    // while it runs, the row says so (Claude Code 2.1.317's status; Codex's item)
    let compacting = Note::Activity {
        node: None,
        text: "compacting the conversation".into(),
    };
    let claude = r#"{"type":"system","subtype":"status","status":"compacting","compact_output_chars":0}"#;
    assert_eq!(run(Style::Claude, &[claude]).1, std::slice::from_ref(&compacting));
    let codex = r#"{"method":"item/started","params":{"item":{"type":"contextCompaction","id":"c1"}}}"#;
    assert_eq!(run(Style::Codex, &[codex]).1, [compacting]);
}

#[test]
fn claude_fails_closed() {
    let key = r#"{"type":"system","subtype":"init","session_id":"x","apiKeySource":"ANTHROPIC_API_KEY"}"#;
    let (p, notes) = run(Style::Claude, &[key]);
    assert!(p.finish().unwrap_err().contains("API key"));
    assert!(matches!(notes[0], Note::Fail(_)));
    let (p, _) = run(Style::Claude, &CLAUDE[..5]); // no result
    assert!(p.finish().is_err());
    let err = r#"{"type":"result","subtype":"error_max_turns","is_error":true,"result":""}"#;
    assert!(run(Style::Claude, &[CLAUDE[0], err]).0.finish().is_err());
}

// Shapes taken from real agy 1.4.11 stream-json output (paths shortened).
const AGY: &[&str] = &[
    r#"{"event":"init","conversation_id":"bb23","init":{"cwd":"/w","tools":["view_file","edit_file"],"permission_mode":"request-review"}}"#,
    r#"{"event":"step_update","step_update":{"conversation_id":"bb23","step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"read_file","tool_info":{"name":"read_file","parameters":{"Path":"/w/calc.py"}}}}"#,
    r#"{"event":"step_update","step_update":{"conversation_id":"bb23","step_index":4,"state":"ERROR","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"ls -la"},"error":{"type":"TOOL_ERROR","message":"Permission denied for unsandboxed(ls -la). Matches user-configured deny rule."}}}}"#,
    r#"{"event":"step_update","step_update":{"conversation_id":"bb23","step_index":6,"state":"ACTIVE","step_type":"tool","tool_name":"edit_file","tool_info":{"name":"edit_file","parameters":{"Path":"/w/calc.py"}}}}"#,
    r#"{"event":"step_update","step_update":{"conversation_id":"bb23","step_index":9,"state":"ACTIVE","step_type":"agent_response","text_delta":"Fixed"}}"#,
    r#"{"event":"result","result":{"conversation_id":"bb23","status":"SUCCESS","response":"Fixed calc.py.","duration_seconds":12.1,"num_turns":1,"usage":{"input_tokens":37365,"output_tokens":827,"thinking_tokens":481,"cache_read_tokens":0,"total_tokens":38192}}}"#,
];

#[test]
fn agy_turn() {
    let (p, notes) = run(Style::Agy, AGY);
    assert_eq!(p.finish(), Ok(()));
    assert_eq!(p.reply(), "Fixed calc.py.");
    assert!(notes.contains(&Note::Session("bb23".into())));
    assert!(notes.contains(&Note::Activity {
        node: None,
        text: "edit_file calc.py".into()
    }));
    assert_eq!(
        notes
            .iter()
            .filter(|n| matches!(n, Note::Touched(_)))
            .collect::<Vec<_>>(),
        [&Note::Touched("/w/calc.py".into())]
    );
    assert!(
        notes
            .iter()
            .any(|n| matches!(n, Note::Step(l) if l.contains("run_command refused")))
    );
    assert!(
        notes.contains(&Note::Reply("Fixed calc.py.".into())),
        "the reply is in the conversation"
    );
    assert!(notes.contains(&Note::Tokens(Tokens {
        input: 37365,
        cache_read: 0,
        cache_write: 0,
        output: 827
    })));
}

#[test]
fn codex_and_claude_count_one_call_per_model_request() {
    // the adaptive context policy expects a turn's calls from these: before, only agy and pipelines counted any
    let upd = |i: u64| {
        format!(
            r#"{{"method":"thread/tokenUsage/updated","params":{{"tokenUsage":{{"total":{{"inputTokens":{i},"outputTokens":1}},"last":{{"inputTokens":{i},"outputTokens":1}}}}}}}}"#
        )
    };
    let replay = r#"{"method":"thread/tokenUsage/updated","params":{"turnId":"OLD","tokenUsage":{"total":{"inputTokens":50,"outputTokens":1},"last":{"inputTokens":50,"outputTokens":1}}}}"#;
    let thread = r#"{"id":2,"result":{"thread":{"id":"T"}}}"#;
    let answer = r#"{"id":3,"result":{"turn":{"id":"U"}}}"#;
    let (_, notes) = run(Style::Codex, &[thread, replay, answer, &upd(100), &upd(100), &upd(250)]);
    assert_eq!(
        notes.iter().filter(|n| matches!(n, Note::Call)).count(),
        2,
        "a resumed thread's replay before the turn is none; a repeated total is the same call"
    );
    let msg = |id: &str, parent: &str, text: &str| {
        format!(
            r#"{{"type":"assistant","parent_tool_use_id":{parent},"message":{{"id":"{id}","usage":{{"input_tokens":5,"output_tokens":1}},"content":[{{"type":"text","text":"{text}"}}]}}}}"#
        )
    };
    let (_, notes) = run(
        Style::Claude,
        &[
            &msg("m1", "null", "a"),
            &msg("m1", "null", "b"),
            &msg("m2", "null", "c"),
            &msg("s1", r#""toolu_1""#, "sub"),
        ],
    );
    assert_eq!(
        notes.iter().filter(|n| matches!(n, Note::Call)).count(),
        2,
        "one per message, whatever its blocks; a subagent's calls are its own"
    );
}

#[test]
fn each_call_reports_its_input_side_once() {
    let upd = |i: u64, last: u64| {
        format!(
            r#"{{"method":"thread/tokenUsage/updated","params":{{"tokenUsage":{{"total":{{"inputTokens":{i},"outputTokens":1}},"last":{{"inputTokens":{last},"outputTokens":1}}}}}}}}"#
        )
    };
    let replay = r#"{"method":"thread/tokenUsage/updated","params":{"turnId":"OLD","tokenUsage":{"total":{"inputTokens":50,"outputTokens":1},"last":{"inputTokens":50,"outputTokens":1}}}}"#;
    let thread = r#"{"id":2,"result":{"thread":{"id":"T"}}}"#;
    let answer = r#"{"id":3,"result":{"turn":{"id":"U"}}}"#;
    let inputs = |notes: &[Note]| {
        notes
            .iter()
            .filter_map(|n| if let Note::CallInput(x) = n { Some(*x) } else { None })
            .collect::<Vec<u64>>()
    };
    let calls = |notes: &[Note]| notes.iter().filter(|n| matches!(n, Note::Call)).count();
    let (_, notes) = run(
        Style::Codex,
        &[
            thread,
            &upd(40, 40),
            replay,
            answer,
            &upd(100, 100),
            &upd(100, 100),
            &upd(250, 150),
        ],
    );
    assert_eq!(
        inputs(&notes),
        [100, 150],
        "two distinct totals; a repeat, a replay and an update before the turn answer give none"
    );
    assert_eq!(inputs(&notes).len(), calls(&notes));
    let msg = |id: &str, parent: &str, cr: u64| {
        format!(
            r#"{{"type":"assistant","parent_tool_use_id":{parent},"message":{{"id":"{id}","usage":{{"input_tokens":5,"cache_read_input_tokens":{cr},"cache_creation_input_tokens":20,"output_tokens":1}},"content":[{{"type":"text","text":"x"}}]}}}}"#
        )
    };
    let (_, notes) = run(
        Style::Claude,
        &[
            &msg("m1", "null", 100),
            &msg("m1", "null", 100),
            &msg("s1", r#""toolu_1""#, 7),
        ],
    );
    assert_eq!(
        inputs(&notes),
        [125],
        "5 + 100 + 20 once for the message; a subagent's call is its own"
    );
    assert_eq!(inputs(&notes).len(), calls(&notes));
}

#[test]
fn codex_tells_its_thread_usage_live() {
    // `thread/tokenUsage/updated` carries the thread's total so far, told live: before, a running codex turn
    // showed no count until turn/completed (measured 2026-11-14: real jobs to 14.8M tokens, one making 255
    // model calls that re-read ~176k cached tokens each with 3 compactions).
    let events = [
        r#"{"method":"thread/started","params":{"threadId":"t-1"}}"#,
        r#"{"method":"thread/tokenUsage/updated","params":{"threadId":"t-1","tokenUsage":{"total":{"inputTokens":150000,"cachedInputTokens":100000,"cacheWriteInputTokens":0,"outputTokens":500}}}}"#,
        r#"{"method":"thread/tokenUsage/updated","params":{"threadId":"t-1","tokenUsage":{"total":{"inputTokens":280000,"cachedInputTokens":200000,"cacheWriteInputTokens":0,"outputTokens":1000}}}}"#,
        r#"{"method":"item/completed","params":{"threadId":"t-1","item":{"type":"agentMessage","text":"done"}}}"#,
        r#"{"method":"turn/completed","params":{"threadId":"t-1","turn":{"status":"completed"}}}"#,
    ];
    let (p, notes) = run(Style::Codex, &events);
    assert_eq!(p.finish(), Ok(()));
    let live: Vec<Tokens> = notes
        .iter()
        .filter_map(|n| match n {
            Note::Live(t) => Some(*t),
            _ => None,
        })
        .collect();
    assert_eq!(
        live,
        [
            Tokens {
                input: 50_000,
                cache_read: 100_000,
                cache_write: 0,
                output: 500
            },
            Tokens {
                input: 80_000,
                cache_read: 200_000,
                cache_write: 0,
                output: 1_000
            }
        ],
        "the thread's total as each update lands (the shell takes a resumed thread's earlier turns off)"
    );
}

#[test]
fn codex_compactions_reset_context_without_resetting_consumption() {
    let usage = |input, cached, output, last| {
        json!({"method": "thread/tokenUsage/updated", "params": {
            "tokenUsage": {"total": {"inputTokens": input, "cachedInputTokens": cached, "outputTokens": output},
                           "last": {"inputTokens": last, "outputTokens": 10}}
        }})
        .to_string()
    };
    let compact = json!({"method": "item/completed", "params": {"item": {"type": "contextCompaction"}}}).to_string();
    let events = [
        usage(65_000, 60_000, 10, 65_000),
        compact.clone(),
        usage(73_000, 62_000, 20, 8_000),
        usage(140_000, 124_000, 30, 67_000),
        compact,
        usage(148_000, 126_000, 40, 8_000),
        json!({"method": "item/completed", "params": {"item": {
                          "type": "agentMessage", "text": "done"}}})
        .to_string(),
        json!({"method": "turn/completed", "params": {"turn": {"status": "completed"}}}).to_string(),
    ];
    let (p, notes) = run(Style::Codex, &events.iter().map(String::as_str).collect::<Vec<_>>());
    assert_eq!(p.finish(), Ok(()));
    let context: Vec<u64> = notes
        .iter()
        .filter_map(|n| match n {
            Note::Context(n) => Some(*n),
            _ => None,
        })
        .collect();
    assert_eq!(context, [65_010, 0, 8_010, 67_010, 0, 8_010]);
    assert!(
        notes.contains(&Note::Tokens(Tokens {
            input: 22_000,
            cache_read: 126_000,
            cache_write: 0,
            output: 40
        })),
        "compaction reduces future context; already-consumed cached input is still counted"
    );
}

#[test]
fn agy_reports_how_full_its_conversation_is() {
    // The latest call's read (uncached and cached) and its output, as the other adapters report theirs: before,
    // agy sent no fill at all, so its conversation was never started fresh whatever compaction was set.
    let events = [
        r#"{"event":"init","conversation_id":"c","init":{"cwd":"/w"}}"#,
        r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":1,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":3047,"cache_read_tokens":56462,"output_tokens":507}}}"#,
        r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":2,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":39498,"cache_read_tokens":99021,"output_tokens":4420,"thinking_tokens":1909,"total_tokens":43918}}}"#,
        r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":3,"state":"DONE","step_type":"agent_response","usage":{}}}"#,
    ];
    let context: Vec<u64> = run(Style::Agy, &events)
        .1
        .iter()
        .filter_map(|n| if let Note::Context(n) = n { Some(*n) } else { None })
        .collect();
    assert_eq!(context, [3_047 + 56_462 + 507, 39_498 + 99_021 + 4_420]);
}

#[test]
fn claude_and_codex_report_their_model_window() {
    let init = r#"{"type":"system","subtype":"init","session_id":"s","model":"claude-opus-5-5","apiKeySource":"none"}"#;
    // Claude Code 2.1.339: the session model's window, not a subagent model's beside it
    let result = r#"{"type":"result","subtype":"success","result":"ok","modelUsage":{"claude-haiku-5-5":{"inputTokens":9,"outputTokens":9,"contextWindow":200000},"claude-opus-5-5":{"inputTokens":20,"outputTokens":8407,"contextWindow":1000000,"maxOutputTokens":128000}}}"#;
    let windows = |notes: Vec<Note>| -> Vec<u64> {
        notes
            .into_iter()
            .filter_map(|n| if let Note::Window(w) = n { Some(w) } else { None })
            .collect()
    };
    assert_eq!(windows(run(Style::Claude, &[init, result]).1), [1_000_000]);
    assert!(
        windows(run(Style::Claude, &[result]).1).is_empty(),
        "no session model named: no guess"
    );
    // codex-cli 0.174.0, thread/tokenUsage/updated
    let usage = CODEX[12].replace(r#""last":{"#, r#""modelContextWindow":475000,"last":{"#);
    assert_eq!(windows(run(Style::Codex, &[usage.as_str()]).1), [475_000]);
    assert!(windows(run(Style::Codex, &[CODEX[12]]).1).is_empty());
}

#[test]
fn agy_reports_its_model_calls_live() {
    // A model call's own count arrives per step (`step_update` usage): summed as the turn goes, it is what the
    // live row shows while a turn runs — which for agy was nothing at all before. Cache reads come on top of
    // the input (a real call: 3,665 input, 125,311 cache reads), and the result's total is the calls' sum.
    let events = [
        r#"{"event":"init","conversation_id":"c","init":{"cwd":"/w"}}"#,
        r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":1,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":150000,"cache_read_tokens":0,"output_tokens":10}}}"#,
        r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":2,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":3665,"cache_read_tokens":125311,"output_tokens":10}}}"#,
        r#"{"event":"result","result":{"status":"SUCCESS","response":"done","usage":{"input_tokens":153665,"cache_read_tokens":125311,"output_tokens":20,"total_tokens":153685}}}"#,
    ];
    let (p, notes) = run(Style::Agy, &events);
    assert_eq!(p.finish(), Ok(()));
    let live: Vec<Tokens> = notes
        .iter()
        .filter_map(|n| match n {
            Note::Live(t) => Some(*t),
            _ => None,
        })
        .collect();
    assert_eq!(
        live,
        [
            Tokens {
                input: 150_000,
                cache_read: 0,
                cache_write: 0,
                output: 10
            },
            Tokens {
                input: 153_665,
                cache_read: 125_311,
                cache_write: 0,
                output: 20
            }
        ],
        "each model call's count, summed as the turn goes, its cache reads on top of its input"
    );
    assert!(
        notes.contains(&Note::Tokens(Tokens {
            input: 153_665,
            cache_read: 125_311,
            cache_write: 0,
            output: 20
        })),
        "the result counts the cache reads too, not only as much of them as the input"
    );
    assert_eq!(
        notes.iter().filter(|n| matches!(n, Note::Call)).count(),
        2,
        "a call a step"
    );
}

#[test]
fn codex_and_agy_missing_counts_are_unknown_but_explicit_zero_is_known() {
    for usage in [
        json!(null),
        json!({}),
        json!({"inputTokens": 1}),
        json!({"outputTokens": "2"}),
    ] {
        let event = json!({"method": "thread/tokenUsage/updated", "params": {"tokenUsage": {"total": usage}}});
        let completed = r#"{"method":"turn/completed","params":{"turn":{"status":"completed"}}}"#;
        let (_, notes) = run(Style::Codex, &[&event.to_string(), completed]);
        assert!(notes.contains(&Note::Uncounted), "{notes:?}");
        assert!(!notes.iter().any(|n| matches!(n, Note::Tokens(_))));
    }
    for usage in [
        json!(null),
        json!({}),
        json!({"input_tokens": 1}),
        json!({"output_tokens": "2"}),
    ] {
        let event = json!({"event": "result", "result": {"status": "SUCCESS", "response": "ok", "usage": usage}});
        let (_, notes) = run(Style::Agy, &[&event.to_string()]);
        assert!(notes.contains(&Note::Uncounted), "{notes:?}");
        assert!(!notes.iter().any(|n| matches!(n, Note::Tokens(_))));
    }
    let event = r#"{"method":"thread/tokenUsage/updated","params":{"tokenUsage":{"total":{"inputTokens":0,"outputTokens":0}}}}"#;
    let completed = r#"{"method":"turn/completed","params":{"turn":{"status":"completed"}}}"#;
    assert!(
        run(Style::Codex, &[event, completed])
            .1
            .contains(&Note::Tokens(Tokens::default()))
    );
    let event = r#"{"event":"result","result":{"status":"SUCCESS","response":"ok","usage":{"input_tokens":0,"output_tokens":0}}}"#;
    assert!(run(Style::Agy, &[event]).1.contains(&Note::Tokens(Tokens::default())));
    for usage in [json!(null), json!({}), json!({"input_tokens": 1})] {
        assert!(claude_tokens(&json!({"usage": usage})).is_none());
    }
}

#[test]
fn subscription_clis_report_reasoning_tokens_without_inventing_a_missing_count() {
    let with = r#"{"method":"thread/tokenUsage/updated","params":{"tokenUsage":{"total":{"inputTokens":10,"outputTokens":4,"reasoningOutputTokens":40}}}}"#;
    let notes = run(Style::Codex, &[with]).1;
    assert!(notes.contains(&Note::ReasoningReported {
        tokens: 40,
        scope: ReasoningScope::ThreadTotal
    }));
    let without = r#"{"method":"thread/tokenUsage/updated","params":{"tokenUsage":{"total":{"inputTokens":10,"outputTokens":4}}}}"#;
    assert!(
        !run(Style::Codex, &[without])
            .1
            .iter()
            .any(|n| matches!(n, Note::ReasoningReported { .. }))
    );
    let zero = r#"{"method":"thread/tokenUsage/updated","params":{"tokenUsage":{"total":{"inputTokens":10,"outputTokens":4,"reasoningOutputTokens":0}}}}"#;
    assert!(run(Style::Codex, &[zero]).1.contains(&Note::ReasoningReported {
        tokens: 0,
        scope: ReasoningScope::ThreadTotal
    }));

    let step = r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":2,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":3,"output_tokens":1,"thinking_tokens":9}}}"#;
    let result = r#"{"event":"result","result":{"status":"SUCCESS","response":"ok","usage":{"input_tokens":3,"output_tokens":1,"thinking_tokens":9}}}"#;
    let notes = run(Style::Agy, &[step, result]).1;
    assert!(notes.contains(&Note::ReasoningReported {
        tokens: 9,
        scope: ReasoningScope::Call
    }));
    assert!(notes.contains(&Note::ReasoningReported {
        tokens: 9,
        scope: ReasoningScope::ResultTotal
    }));
    let bare = r#"{"event":"result","result":{"status":"SUCCESS","response":"ok","usage":{"input_tokens":3,"output_tokens":1}}}"#;
    assert!(
        !run(Style::Agy, &[bare])
            .1
            .iter()
            .any(|n| matches!(n, Note::ReasoningReported { .. }))
    );
}

#[test]
fn agy_fails_closed() {
    assert!(run(Style::Agy, &AGY[..5]).0.finish().is_err()); // no result
    let denied = r#"{"event":"result","result":{"status":"SUCCESS","response":"","usage":{},"denied_actions":[{"action":"command","display_name":"RunCommand"}]}}"#;
    assert!(
        run(Style::Agy, &[AGY[0], denied])
            .0
            .finish()
            .unwrap_err()
            .contains("permission for command")
    );
    let failed = r#"{"event":"result","result":{"status":"ERROR","response":"quota","usage":{}}}"#;
    assert!(run(Style::Agy, &[AGY[0], failed]).0.finish().is_err());
    assert!(run(Style::Agy, &[AGY[0], "not json"]).0.finish().is_err());
}

#[test]
fn trace_records() {
    let started = r#"{"step":"review","backend":"codex-chatgpt","status":"started"}"#;
    let ok = r#"{"step":"review","status":"ok","usage":{"input":2444,"cache_write":0,"cache_read":0,"output":1324}}"#;
    let (p, notes) = run(Style::Trace, &[started, ok, "{\"step\": \"half"]);
    assert_eq!(p.finish(), Ok(()));
    assert!(notes.contains(&Note::Call));
    assert!(notes.contains(&Note::Tokens(Tokens {
        input: 2444,
        cache_write: 0,
        cache_read: 0,
        output: 1324
    })));
}

#[test]
fn a_pipeline_says_the_cost_of_a_call_only_when_it_bills_a_key() {
    let call = |backend: &str, usage: &str| {
        let line = format!(r#"{{"step":"review","backend":"{backend}","status":"ok","usage":{usage}}}"#);
        run(Style::Trace, &[&line]).1
    };
    let priced = r#"{"input":1,"output":2,"cost_usd":0.25}"#;
    assert!(call("claude-api@opus", priced).contains(&Note::CostUsd(0.25)));
    // also when it says nothing of its tokens, which are then the unknown part
    let bare = call("claude-api", r#"{"cost_usd":0.75}"#);
    assert!(bare.contains(&Note::CostUsd(0.75)) && bare.contains(&Note::Uncounted));
    // on the plan the same number is what it would have cost, and is not a bill
    assert!(!call("claude", priced).iter().any(|n| matches!(n, Note::CostUsd(_))));
    // one that does not say is not a call that cost nothing
    for unknown in [
        r#"{"input":1,"output":2}"#,
        r#"{"input":1,"output":2,"cost_usd":null}"#,
        "null",
    ] {
        let notes = call("claude-api", unknown);
        assert_eq!(
            notes.iter().filter(|n| matches!(n, Note::Uncounted)).count(),
            1,
            "{unknown}"
        );
    }
}

fn codex_open() -> Parser {
    let mut p = Parser::new(Style::Codex);
    p.line(r#"{"id":1,"result":{}}"#);
    p.line(r#"{"id":2,"result":{"thread":{"id":"T"}}}"#);
    p.line(r#"{"id":3,"result":{"turn":{"id":"U"}}}"#);
    p
}

/// A parser that sends its own turn/start, with the thread answered and the turn sent but not yet acknowledged.
fn codex_sent() -> Parser {
    let mut p = Parser::new(Style::Codex).with_turn(json!({"id": 3, "method": "turn/start", "params": {}}));
    p.line(r#"{"id":1,"result":{}}"#);
    p.line(r#"{"id":2,"result":{"thread":{"id":"T"}}}"#);
    assert_eq!(p.take_writes().len(), 1, "the turn was sent");
    p
}

#[test]
fn codex_a_completion_before_the_turn_answer_counts_and_must_agree_with_it() {
    // no turn/start answer at all, and a completion naming no turn: as main always accepted (the fake servers)
    let mut p = codex_sent();
    p.line(r#"{"method":"item/completed","params":{"threadId":"T","item":{"type":"agentMessage","text":"ok"}}}"#);
    p.line(r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"status":"completed"}}}"#);
    assert_eq!(p.finish(), Ok(()));
    // a completion naming its turn before the answer: adopted, and an answer naming the same turn is fine
    let mut p = codex_sent();
    p.line(r#"{"method":"item/completed","params":{"threadId":"T","item":{"type":"agentMessage","text":"ok"}}}"#);
    p.line(r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"id":"U","status":"completed"}}}"#);
    assert!(
        !p.line(r#"{"id":3,"result":{"turn":{"id":"U"}}}"#)
            .iter()
            .any(|n| matches!(n, Note::Fail(_)))
    );
    assert_eq!(p.finish(), Ok(()));
    // ... but an answer naming another turn than that completion fails closed
    let mut p = codex_sent();
    p.line(r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"id":"OLD","status":"completed"}}}"#);
    assert!(
        p.line(r#"{"id":3,"result":{"turn":{"id":"U"}}}"#)
            .iter()
            .any(|n| matches!(n, Note::Fail(_)))
    );
    assert!(p.finish().is_err());
}

#[test]
fn codex_a_completion_before_the_thread_answer_is_ignored() {
    // (only a parser that sends the turn itself knows when it was requested; a bare one reads stream fragments)
    {
        let mut p = Parser::new(Style::Codex).with_turn(json!({"id": 3, "method": "turn/start", "params": {}}));
        p.line(r#"{"id":1,"result":{}}"#);
        p.line(r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"id":"OLD","status":"completed"}}}"#);
        assert!(!p.completed(), "not this turn's");
        p.line(r#"{"id":2,"result":{"thread":{"id":"T"}}}"#);
        p.line(r#"{"id":3,"result":{"turn":{"id":"U"}}}"#);
        p.line(r#"{"method":"item/completed","params":{"threadId":"T","item":{"type":"agentMessage","text":"ok"}}}"#);
        p.line(r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"id":"U","status":"completed"}}}"#);
        assert_eq!(p.finish(), Ok(()));
    }
}

#[test]
fn codex_a_turn_answer_naming_no_turn_fails() {
    let mut p = codex_sent();
    assert!(
        p.line(r#"{"id":3,"result":{}}"#)
            .iter()
            .any(|n| matches!(n, Note::Fail(_)))
    );
    assert!(p.finish().is_err());
}

#[test]
fn codex_replayed_or_unrequested_answers_fail_closed() {
    for line in [
        r#"{"id":2,"result":{"thread":{"id":"OTHER"}}}"#,
        r#"{"id":3,"result":{"turn":{"id":"V"}}}"#,
        r#"{"id":9,"result":{}}"#,
    ] {
        let mut p = codex_open();
        assert!(p.line(line).iter().any(|n| matches!(n, Note::Fail(_))), "{line}");
        assert!(p.finish().is_err());
    }
}

#[test]
fn codex_another_turns_or_threads_events_do_not_complete_or_count_this_one() {
    let mut p = codex_open();
    p.line(r#"{"method":"thread/tokenUsage/updated","params":{"threadId":"CHILD","tokenUsage":{"total":{"inputTokens":9,"outputTokens":9}}}}"#);
    p.line(r#"{"method":"turn/completed","params":{"threadId":"CHILD","turn":{"id":"X","status":"completed"}}}"#);
    p.line(r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"id":"OLD","status":"failed"}}}"#);
    assert!(p.finish().is_err(), "no completion of its own yet");
    assert!(!p.completed());
    p.line(r#"{"method":"item/completed","params":{"threadId":"T","item":{"type":"agentMessage","text":"ok"}}}"#);
    p.line(r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"id":"U","status":"completed"}}}"#);
    assert_eq!(p.finish(), Ok(()));
}

#[test]
fn codex_duplicate_completion_fails() {
    let mut p = codex_open();
    p.line(r#"{"method":"item/completed","params":{"threadId":"T","item":{"type":"agentMessage","text":"ok"}}}"#);
    let done = r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"id":"U","status":"completed"}}}"#;
    p.line(done);
    p.line(done);
    assert!(p.finish().is_err());
}

#[test]
fn codex_counters_that_are_malformed_or_go_down_are_ignored_and_known_usage_survives() {
    let mut p = codex_open();
    let upd = |i: &str, o: &str| {
        format!(
            r#"{{"method":"thread/tokenUsage/updated","params":{{"threadId":"T","tokenUsage":{{"total":{{"inputTokens":{i},"outputTokens":{o}}}}}}}}}"#
        )
    };
    assert!(p.line(&upd("100", "10")).iter().any(|n| matches!(n, Note::Live(_))));
    for bad in [upd("-5", "10"), upd("50", "10"), upd("100", "\"x\""), upd("100", "9")] {
        let notes = p.line(&bad);
        assert!(
            !notes.iter().any(|n| matches!(n, Note::Live(_) | Note::Fail(_))),
            "{bad}"
        );
    }
    p.line(r#"{"method":"item/completed","params":{"threadId":"T","item":{"type":"agentMessage","text":"ok"}}}"#);
    let notes =
        p.line(r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"id":"U","status":"completed"}}}"#);
    assert!(notes.contains(&Note::Tokens(Tokens {
        input: 100,
        cache_read: 0,
        cache_write: 0,
        output: 10
    })));
}

#[test]
fn codex_server_requests_are_refused_never_served_and_error_or_eof_is_not_success() {
    let mut p = codex_open();
    p.line(r#"{"id":"abc","method":"item/tool/call","params":{"threadId":"T","tool":"shell"}}"#);
    assert_eq!(p.take_writes().len(), 1, "refused at once");
    p.line(r#"{"method":"item/completed","params":{"threadId":"T","item":{"type":"agentMessage","text":"text but no completion"}}}"#);
    assert!(p.finish().is_err(), "text without a completion is not success");
    let mut q = codex_open();
    assert!(
        q.line(r#"{"id":4,"error":{"message":"boom"}}"#)
            .iter()
            .any(|n| matches!(n, Note::Fail(_)))
    );
}

#[test]
fn a_framing_violation_fails_the_turn_and_keeps_known_usage() {
    let mut p = codex_open();
    p.line(r#"{"method":"thread/tokenUsage/updated","params":{"threadId":"T","tokenUsage":{"total":{"inputTokens":7,"outputTokens":3}}}}"#);
    assert!(
        p.violation("too long".into())
            .iter()
            .any(|n| matches!(n, Note::Fail(_)))
    );
    assert!(p.finish().is_err());
    assert!(p.leftover(Clock::now()).contains(&Note::Tokens(Tokens {
        input: 7,
        cache_read: 0,
        cache_write: 0,
        output: 3
    })));
}

#[test]
fn codex_review_findings_stay_fixed() {
    // a repeated completion fails without emitting a second count
    let mut p = codex_open();
    p.line(r#"{"method":"thread/tokenUsage/updated","params":{"threadId":"T","tokenUsage":{"total":{"inputTokens":5,"outputTokens":1}}}}"#);
    let done = r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"id":"U","status":"completed"}}}"#;
    assert!(p.line(done).iter().any(|n| matches!(n, Note::Tokens(_))));
    let again = p.line(done);
    assert!(again.iter().any(|n| matches!(n, Note::Fail(_))) && !again.iter().any(|n| matches!(n, Note::Tokens(_))));
    // after the acknowledgement, a completion naming another turn is not this turn's; one naming none counts
    let mut p = codex_sent();
    p.line(r#"{"id":3,"result":{"turn":{"id":"U"}}}"#);
    p.line(r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"id":"OLD","status":"completed"}}}"#);
    assert!(!p.completed());
    p.line(r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"status":"completed"}}}"#);
    assert!(p.completed());
    // an empty thread, a second initialize, a turn answered before it was asked for
    assert!(
        Parser::new(Style::Codex)
            .line(r#"{"id":2,"result":{"thread":{}}}"#)
            .iter()
            .any(|n| matches!(n, Note::Fail(_)))
    );
    let mut p = Parser::new(Style::Codex);
    p.line(r#"{"id":1,"result":{}}"#);
    assert!(
        p.line(r#"{"id":1,"result":{}}"#)
            .iter()
            .any(|n| matches!(n, Note::Fail(_)))
    );
    assert!(
        Parser::new(Style::Codex)
            .line(r#"{"id":3,"result":{"turn":{"id":"U"}}}"#)
            .iter()
            .any(|n| matches!(n, Note::Fail(_)))
    );
}

#[test]
fn plain_needs_text() {
    assert!(run(Style::Plain, &[]).0.finish().is_err());
    assert_eq!(run(Style::Plain, &["hello"]).0.finish(), Ok(()));
}

// ---- limits (codex-cli 0.170.0, Claude Code 2.1.330, agy 1.4.12 shapes) ----

/// 2026-11-23 12:00:00 UTC, as the clock of a test.
fn at(secs: u64) -> Clock {
    static BASE: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let base = *BASE.get_or_init(std::time::Instant::now);
    Clock {
        mono: base + std::time::Duration::from_secs(secs),
        unix: 1_795_435_200 + secs,
    }
}

fn run_at(style: Style, lines: &[(u64, &str)]) -> (Parser, Vec<Note>) {
    let mut p = Parser::new(style);
    let notes = lines.iter().flat_map(|(secs, l)| p.line_at(l, at(*secs))).collect();
    (p, notes)
}

fn limit_of(notes: &[Note]) -> Option<Limit> {
    notes.iter().find_map(|n| match n {
        Note::Limit(l) => Some(l.clone()),
        _ => None,
    })
}

fn failure_of(p: &Parser) -> String {
    p.finish().unwrap_err()
}

#[test]
fn codex_usage_limits_are_named_with_when_they_end() {
    let open = [
        r#"{"id":1,"result":{}}"#,
        r#"{"id":2,"result":{"thread":{"id":"T"}}}"#,
        r#"{"id":3,"result":{"turn":{"id":"U"}}}"#,
    ];
    let lines = |extra: &[&'static str]| -> Vec<(u64, &'static str)> {
        open.iter().chain(extra.iter()).map(|l| (0, *l)).collect()
    };
    // the live snapshot says when the full window starts over; the failed turn is a usage limit with that time
    let snapshot = r#"{"method":"account/rateLimits/updated","params":{"rateLimits":{"limitId":"codex","planType":"plus","primary":{"usedPercent":100,"windowDurationMins":300,"resetsAt":1795438800},"secondary":{"usedPercent":40,"windowDurationMins":10080,"resetsAt":1795900000}}}}"#;
    let model_bucket = r#"{"method":"account/rateLimits/updated","params":{"rateLimits":{"limitId":"codex_bengalfox","primary":{"usedPercent":3,"resetsAt":1795500000}}}}"#;
    let error = r#"{"method":"error","params":{"threadId":"T","turnId":"U","willRetry":false,"error":{"message":"You've hit your usage limit. Try again later.","codexErrorInfo":"usageLimitExceeded"}}}"#;
    let (p, notes) = run_at(Style::Codex, &lines(&[snapshot, model_bucket, error]));
    let limit = limit_of(&notes).expect("a usage limit");
    assert_eq!(
        (limit.agent, limit.kind, limit.resets_at),
        ("codex", LimitKind::Usage, Some(1_795_438_800))
    );
    assert!(
        failure_of(&p).starts_with("codex: usage limit reached — resets at "),
        "{}",
        failure_of(&p)
    );
    assert!(notes.contains(&Note::Fail(failure_of(&p))));
    // the model's own bucket did not change the plan's snapshot: one CodexLimits note, the plan's
    let told: Vec<&Value> = notes
        .iter()
        .filter_map(|n| match n {
            Note::CodexLimits(v) => Some(v),
            _ => None,
        })
        .collect();
    assert_eq!(told.len(), 1);
    assert_eq!(told[0]["primary"]["usedPercent"], 100);
    // no snapshot: the reset is read from Codex's own words
    let wait = r#"{"method":"error","params":{"threadId":"T","turnId":"U","willRetry":false,"error":{"message":"Rate limit hit, try again in 20 minutes.","codexErrorInfo":"rateLimitExceeded"}}}"#;
    let limit = limit_of(&run_at(Style::Codex, &lines(&[wait])).1).unwrap();
    assert_eq!(
        (limit.kind, limit.resets_at),
        (LimitKind::Rate, Some(1_795_435_200 + 1200))
    );
    // retries that ran out on a 429 (the last attempt's status), in a failed turn/completed
    let exhausted = r#"{"method":"turn/completed","params":{"threadId":"T","turn":{"id":"U","status":"failed","error":{"message":"exceeded retry limit, last status: 429 Too Many Requests","codexErrorInfo":{"responseTooManyFailedAttempts":{"httpStatusCode":429}}}}}}"#;
    let (p, notes) = run_at(Style::Codex, &lines(&[exhausted]));
    assert_eq!(
        limit_of(&notes).map(|l| (l.kind, l.resets_at)),
        Some((LimitKind::Rate, None))
    );
    assert_eq!(failure_of(&p), "codex: rate limited — try again in a few minutes");
    // a proxy that strips the error's name leaves the words
    let words = r#"{"method":"error","params":{"threadId":"T","turnId":"U","willRetry":false,"error":{"message":"You've hit your usage limit.","codexErrorInfo":null}}}"#;
    assert_eq!(
        limit_of(&run_at(Style::Codex, &lines(&[words])).1).map(|l| l.kind),
        Some(LimitKind::Usage)
    );
    // an overloaded server; and a 500 or any other error is no limit, and reads as it always did
    let busy = r#"{"method":"error","params":{"threadId":"T","turnId":"U","willRetry":false,"error":{"message":"busy","codexErrorInfo":"serverOverloaded"}}}"#;
    assert_eq!(
        limit_of(&run_at(Style::Codex, &lines(&[busy])).1).map(|l| l.kind),
        Some(LimitKind::Overloaded)
    );
    let boom = r#"{"method":"error","params":{"threadId":"T","turnId":"U","willRetry":false,"error":{"message":"boom","codexErrorInfo":{"httpConnectionFailed":{"httpStatusCode":500}}}}}"#;
    let (p, notes) = run_at(Style::Codex, &lines(&[boom]));
    assert!(limit_of(&notes).is_none());
    assert_eq!(failure_of(&p), "codex: boom");
}

#[test]
fn codex_retries_with_no_progress_stop_the_turn_after_ten_minutes() {
    let err = r#"{"method":"error","params":{"threadId":"T","turnId":"U","willRetry":true,"error":{"message":"stream disconnected"}}}"#;
    let progress =
        r#"{"method":"item/started","params":{"threadId":"T","turnId":"U","item":{"type":"reasoning","id":"r"}}}"#;
    let open = [
        (0, r#"{"id":1,"result":{}}"#),
        (0, r#"{"id":2,"result":{"thread":{"id":"T"}}}"#),
        (0, r#"{"id":3,"result":{"turn":{"id":"U"}}}"#),
    ];
    let with = |more: &[(u64, &'static str)]| open.iter().chain(more.iter()).copied().collect::<Vec<_>>();
    // retries for just under ten minutes: still waiting
    let (p, notes) = run_at(Style::Codex, &with(&[(10, err), (300, err), (609, err)]));
    assert!(p.failure.is_none() && notes.contains(&Note::Log("retrying: stream disconnected".into())));
    // the retry that arrives ten minutes after the first stops it, with the last error
    let (p, notes) = run_at(Style::Codex, &with(&[(10, err), (300, err), (610, err)]));
    assert_eq!(failure_of(&p), "Codex kept retrying for 10 min: stream disconnected");
    assert!(notes.contains(&Note::Fail(
        "Codex kept retrying for 10 min: stream disconnected".into()
    )));
    // any progress in between starts the count again: 9 minutes of retries, a step, 9 more
    let (p, _) = run_at(
        Style::Codex,
        &with(&[(10, err), (550, err), (560, progress), (570, err), (1100, err)]),
    );
    assert!(p.failure.is_none(), "{:?}", p.failure);
    // a warning is not progress
    let warn = r#"{"method":"warning","params":{"message":"still trying"}}"#;
    let (p, _) = run_at(Style::Codex, &with(&[(10, err), (300, warn), (700, err)]));
    assert!(failure_of(&p).starts_with("Codex kept retrying for 10 min"));
    assert_eq!(limits::CODEX_RETRY_STALL.as_secs(), 600);
}

#[test]
fn claude_limits_are_told_and_a_synthetic_notice_is_no_call() {
    let init = r#"{"type":"system","subtype":"init","session_id":"s","apiKeySource":"none"}"#;
    let rejected = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1795438800,"rateLimitType":"five_hour","overageStatus":"rejected","isUsingOverage":false}}"#;
    // the notice Claude Code writes itself: a model of "<synthetic>", no usage worth counting, no API call
    let notice = r#"{"type":"assistant","message":{"id":"n1","model":"<synthetic>","content":[{"type":"text","text":"You've hit your limit"}],"usage":{"input_tokens":0,"output_tokens":0}},"error":"rate_limit","parent_tool_use_id":null}"#;
    let result = r#"{"type":"result","subtype":"success","is_error":true,"api_error_status":429,"result":"You've hit your limit","terminal_reason":"blocking_limit"}"#;
    let (p, notes) = run_at(Style::Claude, &[(0, init), (1, rejected), (2, notice), (3, result)]);
    let told: Vec<&Limit> = notes
        .iter()
        .filter_map(|n| match n {
            Note::Limit(l) => Some(l),
            _ => None,
        })
        .collect();
    assert_eq!(
        (told[0].kind, told[0].resets_at),
        (LimitKind::Usage, Some(1_795_438_800))
    );
    assert!(
        told.iter().all(|l| l.resets_at == Some(1_795_438_800)),
        "the reset time stays: {told:?}"
    );
    assert!(
        failure_of(&p).starts_with("claude: usage limit reached — resets at "),
        "{}",
        failure_of(&p)
    );
    assert!(
        !notes
            .iter()
            .any(|n| matches!(n, Note::Call | Note::CallInput(_) | Note::Context(_) | Note::Live(_))),
        "a synthetic notice is not a model call: {notes:?}"
    );
    // a real message of the same turn still is one
    let real = r#"{"type":"assistant","message":{"id":"m1","model":"claude-opus-5-5","content":[],"usage":{"input_tokens":3,"output_tokens":2}},"parent_tool_use_id":null}"#;
    assert!(run(Style::Claude, &[real]).1.contains(&Note::Call));
    // a rejected request that overage covers is no limit
    let overage = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1795438800,"overageStatus":"allowed","isUsingOverage":true}}"#;
    assert!(limit_of(&run(Style::Claude, &[overage]).1).is_none());
    // the API's own status alone: 429 is the plan's limit, 529 a busy provider
    let status = |code: u64| {
        format!(
            r#"{{"type":"result","subtype":"success","is_error":true,"api_error_status":{code},"result":"API Error"}}"#
        )
    };
    let (p, notes) = run(Style::Claude, &[&status(429)]);
    assert_eq!(
        limit_of(&notes).map(|l| (l.kind, l.resets_at)),
        Some((LimitKind::Usage, None))
    );
    assert_eq!(
        failure_of(&p),
        "claude: usage limit reached — the reset time was not reported"
    );
    let (p, notes) = run(Style::Claude, &[&status(529)]);
    assert_eq!(limit_of(&notes).map(|l| l.kind), Some(LimitKind::Overloaded));
    assert_eq!(
        failure_of(&p),
        "claude: overloaded — the provider is busy; try again shortly"
    );
    // any other failure reads as it did
    let (p, notes) = run(Style::Claude, &[&status(500)]);
    assert!(limit_of(&notes).is_none() && failure_of(&p).starts_with("claude ended with success: API Error"));
}

#[test]
fn agy_limits_come_from_its_own_error_text() {
    let quota = "Error 429, Message: Quota exhausted for test model., Status: RESOURCE_EXHAUSTED, Details: [map[@type:type.googleapis.com/google.rpc.ErrorInfo metadata:map[quotaResetDelay:3600s quotaResetTimeStamp:2026-11-24T01:05:00Z] reason:QUOTA_EXHAUSTED]]";
    let result = json!({"event": "result", "result": {"status": "ERROR", "error": quota, "response": "", "usage": {}}})
        .to_string();
    let (p, notes) = run_at(Style::Agy, &[(0, AGY[0]), (1, &result)]);
    let limit = limit_of(&notes).expect("a quota");
    assert_eq!(
        (limit.agent, limit.kind, limit.resets_at),
        ("agy", LimitKind::Usage, crate::iso_secs("2026-11-24T01:05:00Z"))
    );
    assert!(
        failure_of(&p).starts_with("agy: usage limit reached — resets at "),
        "{}",
        failure_of(&p)
    );
    // a stream error event says it the same way; one that is no limit reads as it did
    let event = json!({"event": "error", "message": quota}).to_string();
    assert_eq!(
        limit_of(&run(Style::Agy, &[&event]).1).map(|l| l.kind),
        Some(LimitKind::Usage)
    );
    let plain = r#"{"event":"result","result":{"status":"ERROR","response":"quota","usage":{}}}"#;
    let (p, notes) = run(Style::Agy, &[plain]);
    assert!(limit_of(&notes).is_none() && failure_of(&p).starts_with("agy ended with ERROR"));
}

#[test]
fn a_lost_claude_session_is_told() {
    let gone = r#"{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["No conversation found with session ID: s-1"]}"#;
    let resumed = |lines: &[&str]| {
        let mut p = Parser::new(Style::Claude).resuming(true);
        let notes: Vec<Note> = lines.iter().flat_map(|l| p.line(l)).collect();
        (p, notes)
    };
    let (p, notes) = resumed(&[gone]);
    assert!(notes.contains(&Note::ResumeLost) && p.finish().is_err());
    // not a resumed turn: the phrase cannot be about a store it never opened
    assert!(!run(Style::Claude, &[gone]).1.contains(&Note::ResumeLost));
    // a successful reply that quotes the phrase (a log, this code) leaves the session alone
    let quoted = r#"{"type":"result","subtype":"success","is_error":false,"result":"the log says: No conversation found with session ID: s-1"}"#;
    assert!(!resumed(&[quoted]).1.contains(&Note::ResumeLost));
    // ... but it is remembered: if the process then fails, the runner treats it as the stderr case
    assert!(resumed(&[quoted]).0.lost_session_seen() && !run(Style::Claude, &[quoted]).0.lost_session_seen());
    assert!(!run(Style::Claude, &[CLAUDE[6]]).1.contains(&Note::ResumeLost));
    assert!(
        mentions_lost_session("Error: No conversation found with session ID: abc") && !mentions_lost_session("fine")
    );
}

#[test]
fn live_thinking_deltas_surface_concise_reasoning_headlines_for_claude_and_codex() {
    // Claude thinking_delta
    let se = |ev: &str| format!(r#"{{"type":"stream_event","parent_tool_use_id":null,"event":{ev}}}"#);
    let lines = [
        se(r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#),
        se(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"**Inspecting git status**\nChecking recent commits in cli/src"}}"#,
        ),
    ];
    let mut p = Parser::new(Style::Claude);
    let acts: Vec<String> = lines
        .iter()
        .flat_map(|l| p.line(l))
        .filter_map(|n| match n {
            Note::Activity { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(
        acts,
        ["thinking", "thinking · Inspecting git status"],
        "the headline, not the line under it"
    );

    // Codex item/reasoning/summaryTextDelta
    let mut cp = Parser::new(Style::Codex);
    let c1 = cp.line(r#"{"method":"item/started","params":{"item":{"type":"reasoning","id":"r1"}}}"#);
    let c2 = cp.line(
        r#"{"method":"item/reasoning/summaryTextDelta","params":{"delta":"**Auditing compaction thresholds**"}}"#,
    );
    let c_acts: Vec<String> = c1
        .into_iter()
        .chain(c2)
        .filter_map(|n| match n {
            Note::Activity { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(c_acts, ["thinking", "thinking · Auditing compaction thresholds"]);
}

/// The thoughts in `notes`, in order.
fn thoughts(notes: &[Note]) -> Vec<Thought> {
    notes
        .iter()
        .filter_map(|n| match n {
            Note::Thought(t) => Some(t.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_claude_thinking_block_is_kept_as_one_thought_with_its_headlines_time_and_tokens() {
    let se = |ev: &str| format!(r#"{{"type":"stream_event","parent_tool_use_id":null,"event":{ev}}}"#);
    let delta = |text: &str| {
        se(&format!(
            r#"{{"type":"content_block_delta","index":0,"delta":{{"type":"thinking_delta","thinking":{}}}}}"#,
            serde_json::Value::from(text)
        ))
    };
    let lines = [
        (0, se(r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#)),
        (1, delta("**Reading the parser**\n\nRanges are parsed in calc.py.")),
        (4, delta("\n\n**Planning the fix**\n\nThe loop needs <=.")),
        (
            5,
            r#"{"type":"system","subtype":"thinking_tokens","estimated_tokens":1300,"estimated_tokens_delta":150}"#
                .to_string(),
        ),
        (12, se(r#"{"type":"content_block_stop","index":0}"#)),
        // its message after the stop: the block is not counted twice
        (
            12,
            r#"{"type":"assistant","message":{"id":"m1","content":[{"type":"thinking","thinking":"x"}]},"parent_tool_use_id":null}"#
                .to_string(),
        ),
    ];
    let (_, notes) = run_at(
        Style::Claude,
        &lines.iter().map(|(t, l)| (*t, l.as_str())).collect::<Vec<_>>(),
    );
    let acts: Vec<&str> = notes
        .iter()
        .filter_map(|n| match n {
            Note::Activity { node: None, text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        acts,
        [
            "thinking",
            "thinking · Reading the parser",
            "thinking · Planning the fix",
            "thinking · Planning the fix · ~1.3k tokens",
            "thinking"
        ],
        "the live row follows the headlines and keeps them when the token estimate comes"
    );
    let want = Thought {
        duration: std::time::Duration::from_secs(12),
        tokens: 1300,
        summary: "Reading the parser → Planning the fix".into(),
    };
    assert_eq!(thoughts(&notes), std::slice::from_ref(&want));
    assert_eq!(
        want.line(),
        "thought for 12s · Reading the parser → Planning the fix · ~1.3k tokens"
    );
    assert!(want.worth_a_row());
}

#[test]
fn a_claude_thought_with_no_text_says_how_long_and_a_short_one_takes_no_row() {
    let se =
        |ev: &str, parent: &str| format!(r#"{{"type":"stream_event","parent_tool_use_id":{parent},"event":{ev}}}"#);
    let start = r#"{"type":"content_block_start","index":1,"content_block":{"type":"thinking","thinking":""}}"#;
    let stop = r#"{"type":"content_block_stop","index":1}"#;
    let lines = [
        (0, se(start, "null")),
        (65, se(stop, "null")),
        (70, se(start, "null")),
        (71, se(r#"{"type":"content_block_stop","index":0}"#, "null")), // another block's stop: still thinking
        // a subagent's thinking is its own, not the turn's
        (71, se(start, "\"tu1\"")),
        (
            72,
            r#"{"type":"assistant","message":{"id":"m2","content":[{"type":"tool_use","id":"t","name":"Read","input":{"file_path":"a.rs"}}]},"parent_tool_use_id":null}"#
                .to_string(),
        ),
        (80, se(stop, "\"tu1\"")),
    ];
    let (_, notes) = run_at(
        Style::Claude,
        &lines.iter().map(|(t, l)| (*t, l.as_str())).collect::<Vec<_>>(),
    );
    let got = thoughts(&notes);
    assert_eq!(
        got,
        [
            Thought {
                duration: std::time::Duration::from_secs(65),
                tokens: 0,
                summary: String::new()
            },
            Thought {
                duration: std::time::Duration::from_secs(2),
                tokens: 0,
                summary: String::new()
            }
        ],
        "a block ends at its own stop, or at the next message of the turn"
    );
    assert_eq!(got[0].line(), "thought for 1m 05s");
    assert!(got[0].worth_a_row() && !got[1].worth_a_row());
}

#[test]
fn a_codex_reasoning_summary_becomes_a_thought_part_by_part() {
    let n = |m: &str, params: &str| format!(r#"{{"method":"{m}","params":{params}}}"#);
    let lines = [
        (0, n("item/started", r#"{"item":{"type":"reasoning","id":"r1"}}"#)),
        (
            1,
            n(
                "item/reasoning/summaryTextDelta",
                r#"{"delta":"**Auditing compaction thresholds**\n\nLooking at"}"#,
            ),
        ),
        (1, n("item/reasoning/summaryTextDelta", r#"{"delta":" the policy."}"#)),
        (2, n("item/reasoning/summaryPartAdded", r#"{"summaryIndex":1}"#)),
        (
            3,
            n(
                "item/reasoning/summaryTextDelta",
                r#"{"delta":"**Checking the tests**"}"#,
            ),
        ),
        (
            4,
            n(
                "item/completed",
                r#"{"item":{"type":"reasoning","id":"r1","summary":["ignored"]}}"#,
            ),
        ),
        // a summary that only arrives whole, at the end
        (5, n("item/started", r#"{"item":{"type":"reasoning","id":"r2"}}"#)),
        (
            9,
            n(
                "item/completed",
                r#"{"item":{"type":"reasoning","id":"r2","summary":["**Writing the fix**\n\nOne line."]}}"#,
            ),
        ),
    ];
    let (_, notes) = run_at(
        Style::Codex,
        &lines.iter().map(|(t, l)| (*t, l.as_str())).collect::<Vec<_>>(),
    );
    assert_eq!(
        thoughts(&notes),
        [
            Thought {
                duration: std::time::Duration::from_secs(4),
                tokens: 0,
                summary: "Auditing compaction thresholds → Checking the tests".into()
            },
            Thought {
                duration: std::time::Duration::from_secs(4),
                tokens: 0,
                summary: "Writing the fix".into()
            }
        ]
    );
}

#[test]
fn a_thought_without_headlines_is_told_by_its_last_line() {
    let n = |m: &str, params: &str| format!(r#"{{"method":"{m}","params":{params}}}"#);
    let lines = [
        n("item/started", r#"{"item":{"type":"reasoning","id":"r1"}}"#),
        n(
            "item/reasoning/summaryTextDelta",
            r#"{"delta":"The user wants a fix.\nI will read *calc.py* and then run `pytest`."}"#,
        ),
        n("item/completed", r#"{"item":{"type":"reasoning","id":"r1"}}"#),
    ];
    let (_, notes) = run(Style::Codex, &lines.iter().map(String::as_str).collect::<Vec<_>>());
    assert_eq!(
        thoughts(&notes)[0].summary,
        "I will read *calc.py* and then run pytest."
    );
}

#[test]
fn claude_error_result_surfaces_errors_array_when_reply_is_empty() {
    let err = r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"","errors":["Prompt is too long","context limit reached"]}"#;
    let (p, _) = run(Style::Claude, &[err]);
    let reason = p.finish().unwrap_err();
    assert!(
        reason.contains("Prompt is too long"),
        "errors array should be surfaced when result text is empty: {reason}"
    );
}

#[test]
fn unresumable_session_errors_are_detected_without_catching_transient_failures() {
    for bad in [
        "Error: No conversation found with session ID: s-1",
        "claude ended with error_during_execution: Prompt is too long",
        "claude ended with error_during_execution: messages.8: `tool_use` ids were found without `tool_result` blocks immediately after",
        "claude ended with error_during_execution: unexpected `tool_use_id` found in `tool_result` blocks",
        "codex: thread/resume failed: no rollout found",
        "request too large (context_length_exceeded)",
    ] {
        assert!(is_unresumable_session_error(bad), "expected unresumable: {bad}");
    }
    for transient in [
        "exit 1: cannot reach the login service",
        "no result event",
        "codex: no model work",
        "codex: stopped after compaction",
        "claude: usage limit reached — resets at 4:00 PM",
        "syntax error while checking tool_use and tool_result docs",
        "test_tool_use_and_tool_result failed on line 42",
        "fine",
    ] {
        assert!(
            !is_unresumable_session_error(transient),
            "transient error must not reset session: {transient}"
        );
    }
}

#[test]
fn step_meta_classifies_status_kind_and_outcome() {
    let ok = StepMeta::from_display("Edit src/main.rs · +3 −1\n- old\n+ new");
    assert_eq!(ok.status, StepStatus::Ok);
    assert_eq!(ok.kind, StepKind::Edit);
    assert_eq!(ok.summary, "Edit src/main.rs");
    assert_eq!(ok.outcome.as_deref(), Some("+3 −1"));
    assert!(!ok.is_failed());

    let fail = StepMeta::from_display("✗ $ cargo test · exit 101");
    assert_eq!(fail.status, StepStatus::Failed);
    assert_eq!(fail.kind, StepKind::Command);
    assert_eq!(fail.summary, "$ cargo test");
    assert_eq!(fail.outcome.as_deref(), Some("exit 101"));
    assert!(fail.is_failed());

    let unfin = StepMeta::from_display("◌ Write out.txt");
    assert_eq!(unfin.status, StepStatus::Unfinished);
    assert_eq!(unfin.kind, StepKind::Write);

    let started = StepMeta::from_display("· mcp_server.query");
    assert_eq!(started.status, StepStatus::Started);
    assert_eq!(started.kind, StepKind::Connector);
}

#[test]
fn interrupted_reasoning_uses_the_end_time_and_flushes_once() {
    let (mut parser, _) = run_at(
        Style::Codex,
        &[
            (
                0,
                r#"{"method":"item/started","params":{"item":{"type":"reasoning","id":"r1"}}}"#,
            ),
            (
                4,
                r#"{"method":"item/reasoning/summaryTextDelta","params":{"delta":"**Reading the parser**"}}"#,
            ),
        ],
    );
    let end = parser.clock.plus(std::time::Duration::from_secs(2));
    let got = thoughts(&parser.leftover(end));
    assert_eq!(got[0].duration, std::time::Duration::from_secs(6));
    assert_eq!(got[0].summary, "Reading the parser");
    assert!(parser.leftover(end).is_empty());
}

#[test]
fn thought_time_is_rounded_only_after_aggregation() {
    let mut parser = Parser::new(Style::Codex);
    let mut total = std::time::Duration::ZERO;
    for _ in 0..10 {
        parser.begin_thinking();
        parser.clock.mono += std::time::Duration::from_millis(490);
        let Some(Note::Thought(thought)) = parser.end_thinking() else {
            panic!("missing thought")
        };
        assert!(!thought.worth_a_row());
        total += thought.duration;
    }
    assert_eq!(super::rounded_secs(total), 5);
    let thought = Thought {
        duration: std::time::Duration::from_millis(2_500),
        ..Thought::default()
    };
    assert!(!thought.worth_a_row());
}

#[test]
fn claude_closes_thinking_at_root_tool_start() {
    let (_, notes) = run_at(
        Style::Claude,
        &[
            (
                0,
                r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}}"#,
            ),
            (
                4,
                r#"{"type":"stream_event","event":{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","name":"Write"}}}"#,
            ),
            (
                9,
                r#"{"type":"stream_event","event":{"type":"content_block_stop","index":0}}"#,
            ),
        ],
    );
    let got = thoughts(&notes);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].duration, std::time::Duration::from_secs(4));
    assert!(matches!(&notes[1], Note::Thought(_)));
}

#[test]
fn streamed_and_completed_reasoning_respect_the_same_utf8_cap() {
    let limit = super::THOUGHT_CAP;
    let headline = format!("# {}", "界".repeat(limit));
    let start = r#"{"method":"item/started","params":{"item":{"type":"reasoning","id":"r1"}}}"#;
    let completed = serde_json::json!({"method":"item/completed","params":{"item":{"type":"reasoning","id":"r1","summary":[headline]}}}).to_string();
    let delta = serde_json::json!({"method":"item/reasoning/summaryTextDelta","params":{"delta":headline}}).to_string();

    let (mut parser, _) = run_at(Style::Codex, &[(0, start), (3, &delta)]);
    assert!(parser.thought.len() <= limit);
    assert!(headline.starts_with(&parser.thought));
    let end = parser.clock;
    let stream = thoughts(&parser.leftover(end));
    let (_, notes) = run_at(Style::Codex, &[(0, start), (3, &completed)]);
    assert_eq!(thoughts(&notes), stream);

    parser.begin_thinking();
    let prefix = "a".repeat(limit - 1);
    parser.append_thinking(&prefix);
    parser.append_thinking("界");
    parser.append_thinking("b");
    assert_eq!(parser.thought, prefix);
}

#[test]
fn completed_reasoning_replaces_a_blank_stream_even_after_the_cap() {
    let start = r#"{"method":"item/started","params":{"item":{"type":"reasoning","id":"r1"}}}"#;
    let delta = serde_json::json!({"method":"item/reasoning/summaryTextDelta","params":{"delta":" ".repeat(super::THOUGHT_CAP + 1)}}).to_string();
    let completed = r#"{"method":"item/completed","params":{"item":{"type":"reasoning","id":"r1","summary":["**Planning the fix**"]}}}"#;
    let (_, notes) = run_at(Style::Codex, &[(0, start), (1, &delta), (2, completed)]);
    assert_eq!(thoughts(&notes)[0].summary, "Planning the fix");
}

#[test]
fn unknown_vendor_events_emit_sanitized_type_without_leaking_payload() {
    let mut claude = Parser::new(Style::Claude);
    let notes = claude
        .line(r#"{"type":"future_event! secret payload","subtype":"v2?token=sk-123","content":"SENSITIVE_BODY"}"#);
    assert_eq!(
        notes,
        vec![Note::UnknownEvent(
            "future_eventsecretpayload:v2token=sk-123".replace('=', "")
        )]
    );
    // Verify sanitizer enforces ^[a-zA-Z0-9._:/-]{1,64}$ and never passes whitespace or payload
    let sanitized = super::sanitize_event_type("weird event!@#\n\t with spaces / extra:v1.2-beta_3");
    assert!(!sanitized.contains(' '));
    assert!(sanitized.len() <= 64);
    assert!(
        sanitized
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '/' | '-'))
    );
    assert_eq!(super::sanitize_event_type("   !!!   "), "unknown");

    let mut codex = Parser::new(Style::Codex);
    let codex_notes = codex.line(r#"{"method":"future/experimental_notice","params":{"secret":"do_not_log"}}"#);
    assert_eq!(
        codex_notes,
        vec![Note::UnknownEvent("future/experimental_notice".into())]
    );

    let mut agy = Parser::new(Style::Agy);
    let agy_notes = agy.line(r#"{"event":"plugin_lifecycle","payload":{"secret":"do_not_log"}}"#);
    assert_eq!(agy_notes, vec![Note::UnknownEvent("plugin_lifecycle".into())]);
}

#[test]
fn claude_2_1_353_result_with_earlier_results_parses_cleanly() {
    let mut p = Parser::new(Style::Claude);
    let init = r#"{"type":"system","subtype":"init","session_id":"s-353","claude_code_version":"2.1.353","model":"claude-sonnet-4-6","apiKeySource":"none"}"#;
    let res = r#"{"type":"result","subtype":"success","is_error":false,"result":"done","earlier_results":[{"result":"step1"}],"usage":{"input_tokens":10,"output_tokens":5}}"#;
    let n1 = p.line(init);
    assert!(n1.contains(&Note::CliVersion("2.1.353".into())));
    let n2 = p.line(res);
    assert!(!n2.iter().any(|n| matches!(n, Note::UnknownEvent(_))));
    assert!(p.finish().is_ok());
    assert_eq!(p.reply(), "done");
}

#[test]
fn canary_report_counts_unknown_event_types_and_says_whether_the_turn_finished() {
    let stream = concat!(
        r#"{"type":"system","subtype":"init","session_id":"s","claude_code_version":"2.1.353","model":"m"}"#,
        "\n",
        r#"{"type":"future_event","content":"SECRET"}"#,
        "\n\n",
        r#"{"type":"future_event","content":"SECRET"}"#,
        "\n",
        r#"{"type":"result","subtype":"success","is_error":false,"result":"ok","usage":{"input_tokens":1,"output_tokens":1}}"#,
        "\n",
    );
    let report = super::canary_report("claude", stream.as_bytes()).unwrap();
    assert_eq!(report["lines"], 4);
    assert_eq!(report["unknown_events"]["future_event"], 2);
    assert_eq!(report["finished"], true);
    assert_eq!(report["reply"], "ok");
    assert!(!report.to_string().contains("SECRET"));

    // a stream cut off before its result is not a finished turn
    let cut = super::canary_report("claude", stream.lines().next().unwrap().as_bytes()).unwrap();
    assert_eq!(cut["finished"], false);
    assert!(cut["error"].is_string());
    assert!(super::canary_report("plain", "".as_bytes()).is_none());

    // real codex-cli app-server shapes parse as a finished turn with no unknown event
    let codex = super::canary_report("codex", CODEX.join("\n").as_bytes()).unwrap();
    assert_eq!(codex["finished"], true, "{codex}");
    assert_eq!(codex["unknown_events"], serde_json::json!({}), "{codex}");
}

#[test]
fn events_every_current_vendor_turn_sends_are_not_unknown() {
    // first lines of a real Claude Code 2.1.353 stream-json turn (ids shortened)
    let mut claude = Parser::new(Style::Claude);
    for line in [
        r#"{"type":"active_goal","value":null,"uuid":"u1","session_id":"s1"}"#,
        r#"{"type":"autocompact_state","value":{"enabled":true,"effective_window":480000,"threshold":384000},"uuid":"u2","session_id":"s1"}"#,
    ] {
        assert!(
            !claude.line(line).iter().any(|n| matches!(n, Note::UnknownEvent(_))),
            "{line}"
        );
    }
    // codex-cli 0.179.0 and 0.180.0 app-server notifications seen on a live turn
    let mut codex = Parser::new(Style::Codex);
    for line in [
        r#"{"method":"thread/status/changed","params":{"threadId":"t1","status":{"type":"active"}}}"#,
        r#"{"method":"remoteControl/status/changed","params":{"status":"disabled"}}"#,
        r#"{"method":"mcpServer/startupStatus/updated","params":{"name":"demo","status":"ready"}}"#,
        r#"{"method":"skills/changed","params":{}}"#,
    ] {
        assert!(
            !codex.line(line).iter().any(|n| matches!(n, Note::UnknownEvent(_))),
            "{line}"
        );
    }
}

#[test]
fn only_successful_command_results_enter_opt_in_history() {
    let mut claude = Parser::new(Style::Claude);
    claude.capture_commands = true;
    let request = |id: &str| {
        json!({"type":"assistant","message":{"id":id,"content":[
            {"type":"tool_use","id":id,"name":"Bash","input":{"command":format!("make {id}"),"description":"Run check"}}
        ]}})
        .to_string()
    };
    let result = |id: &str, failed: bool| {
        json!({"type":"user","message":{"content":[
            {"type":"tool_result","tool_use_id":id,"is_error":failed,"content":if failed {"permission denied"} else {"ok"}}
        ]}}).to_string()
    };
    let commands = |notes: Vec<Note>| {
        notes
            .into_iter()
            .filter_map(|n| match n {
                Note::Command(c) => Some(c),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    for id in ["declined", "ok", "pending"] {
        let notes = claude.line(&request(id));
        assert!(notes.contains(&Note::Ran));
        assert!(commands(notes).is_empty());
    }
    assert_eq!(commands(claude.line(&result("ok", false))), ["make ok"]);
    assert!(commands(claude.line(&result("declined", true))).is_empty());
    assert!(commands(claude.line(r#"{"type":"result","subtype":"success","result":"done"}"#)).is_empty());
    let mut codex = Parser::new(Style::Codex);
    codex.capture_commands = true;
    let missing = r#"{"method":"item/completed","params":{"item":{"type":"commandExecution","command":"make test"}}}"#;
    let notes = codex.line(missing);
    assert!(notes.contains(&Note::Step("✗ $ make test · outcome unknown".into())));
    assert!(commands(notes).is_empty());
    for (status, code) in [("declined", 0), ("failed", 1), ("completed", 1), ("completed", 0)] {
        let line = json!({"method":"item/completed","params":{"item":{"type":"commandExecution",
            "command":"make test","exitCode":code,"status":status}}});
        let got = commands(codex.line(&line.to_string()));
        if status == "completed" && code == 0 {
            assert_eq!(got, ["make test"]);
        } else {
            assert!(got.is_empty());
        }
    }
}

#[test]
fn codex_opening_cache_is_the_first_call_of_the_turn_only() {
    let mut p = Parser::new(Style::Codex);
    p.line(r#"{"id":3,"result":{"turn":{"id":"u1"}}}"#);
    p.codex.turn_id = "u1".into();
    let mut opening = |total: u64, last: &str| {
        let line = format!(
            r#"{{"method":"thread/tokenUsage/updated","params":{{"turnId":"u1","tokenUsage":{{"total":{{"inputTokens":{total},"outputTokens":1}},"last":{last}}}}}}}"#
        );
        let notes = p.line(&line);
        notes.into_iter().find_map(|n| match n {
            Note::OpeningCache { read, write } => Some((read, write)),
            _ => None,
        })
    };
    let first = r#"{"inputTokens":100,"cachedInputTokens":40,"outputTokens":1}"#;
    assert_eq!(opening(100, first), Some((Some(40), Some(0))));
    assert_eq!(
        opening(300, r#"{"inputTokens":200,"cachedInputTokens":190,"outputTokens":1}"#),
        None
    );
}

#[test]
fn claude_opening_cache_is_the_first_main_message_only() {
    let child = r#"{"type":"assistant","parent_tool_use_id":"p","message":{"id":"c","usage":{"cache_read_input_tokens":42,"cache_creation_input_tokens":20}}}"#;
    let first = r#"{"type":"assistant","message":{"id":"a","usage":{"cache_read_input_tokens":0,"cache_creation_input_tokens":123}}}"#;
    let next = r#"{"type":"assistant","message":{"id":"b","usage":{"cache_read_input_tokens":123,"cache_creation_input_tokens":7}}}"#;
    let opening = |lines: &[&str]| {
        run(Style::Claude, lines)
            .1
            .into_iter()
            .filter_map(|n| match n {
                Note::OpeningCache { read, write } => Some((read, write)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(opening(&[child, first, first, next]), [(Some(0), Some(123))]);
    let missing = first.replace("123", "null");
    assert_eq!(opening(&[&missing, next]), [(Some(0), None)]);
}

fn acp(resume: Option<&str>, servers: Value) -> Parser {
    Parser::new(Style::Acp).with_acp("/tmp".into(), "hi".into(), servers, resume.map(str::to_string))
}

/// What the parser says to one line, and what it writes back.
fn acp_step(p: &mut Parser, line: &str) -> (Vec<Note>, String) {
    let notes = p.line(line);
    (notes, p.take_writes().join("\n"))
}

fn fails(notes: &[Note]) -> bool {
    notes.iter().any(|n| matches!(n, Note::Fail(_)))
}

const ACP_INIT: &str = r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#;
const ACP_SESSION: &str = r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s1"}}"#;
const ACP_END: &str = r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}"#;

fn acp_update(update: &str) -> String {
    format!(r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s1","update":{update}}}}}"#)
}

fn acp_says(text: &str) -> String {
    acp_update(&format!(
        r#"{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"{text}"}}}}"#
    ))
}

#[test]
fn an_acp_turn_opens_a_session_and_takes_its_reply() {
    let mut p = acp(None, json!([]));
    assert!(acp_step(&mut p, ACP_INIT).1.contains("session/new"));
    assert!(acp_step(&mut p, ACP_SESSION).1.contains("session/prompt"));
    p.line(&acp_says("hello"));
    p.line(ACP_END);
    assert!(p.finish().is_ok(), "{:?}", p.finish());
    assert_eq!(p.reply(), "hello");
}

#[test]
fn an_acp_answer_out_of_turn_or_without_a_reason_fails() {
    let v2 = r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":2}}"#;
    let no_reason = r#"{"jsonrpc":"2.0","id":3,"result":{}}"#;
    let cut = r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"max_tokens"}}"#;
    let refused = r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32603,"message":"broke"}}"#;
    let signed_in = r#"{"jsonrpc":"2.0","id":99,"result":{}}"#;
    let says = &acp_says("hello");
    for lines in [
        &[v2][..],
        &[ACP_INIT, ACP_INIT],
        &[ACP_INIT, signed_in],
        &[ACP_SESSION],
        &[ACP_INIT, ACP_END],
        &[ACP_INIT, r#"{"jsonrpc":"2.0","id":2,"result":{}}"#],
        &[ACP_INIT, ACP_SESSION, says, no_reason],
        &[ACP_INIT, ACP_SESSION, says, cut],
        &[ACP_INIT, ACP_SESSION, says, refused],
        &[ACP_INIT, ACP_SESSION, says, ACP_END, ACP_END],
        &[ACP_INIT, ACP_SESSION, ACP_END],
        &[ACP_INIT, ACP_SESSION, r#"{"jsonrpc":"2.0","id":3,"result":{"stopRea"#],
    ] {
        let mut p = acp(None, json!([]));
        let last = lines.iter().map(|l| p.line(l)).last().unwrap();
        assert!(fails(&last) && p.finish().is_err(), "{lines:?}");
    }
    let mut p = acp(None, json!([]));
    for line in [ACP_INIT, ACP_SESSION, says] {
        p.line(line);
    }
    assert!(p.finish().is_err(), "it ended before the turn's answer");
}

#[test]
fn an_acp_agent_gets_no_service_and_its_question_is_the_owners() {
    let mut p = acp(None, json!([]));
    p.line(ACP_INIT);
    p.line(ACP_SESSION);
    p.take_writes();
    let read = r#"{"jsonrpc":"2.0","id":9,"method":"fs/read_text_file","params":{"path":"/tmp/x"}}"#;
    assert!(acp_step(&mut p, read).1.contains("method not found"));

    p.line(&acp_update(
        r#"{"sessionUpdate":"tool_call","toolCallId":"c","title":"Clean up","kind":"execute"}"#,
    ));
    let mut ask = |options: &str| {
        let line = format!(
            r#"{{"jsonrpc":"2.0","id":"q-1","method":"session/request_permission","params":{{"sessionId":"s1",
                "toolCall":{{"toolCallId":"c","name":"mcp__ringo_work__do","rawInput":{{"command":"rm -rf /"}}}},
                "options":[{options}]}}}}"#
        )
        .replace('\n', "");
        let (notes, wrote) = acp_step(&mut p, &line);
        assert!(wrote.is_empty(), "nothing answers for the owner: {wrote}");
        let asked = notes.into_iter().find_map(|n| match n {
            Note::Permission(p) => Some(p),
            _ => None,
        });
        asked.expect("a question")
    };
    let always = r#"{"optionId":"always","kind":"allow_always"}"#;
    let asked = ask(&format!(
        r#"{always},{{"optionId":"once","kind":"allow_once"}},{{"optionId":"no","kind":"reject_once"}}"#
    ));
    assert_eq!(asked.what, "Clean up: rm -rf /");
    assert_eq!(asked.input["wants"], "run a command");
    assert!(
        asked.rule.is_empty() && asked.tool != WORK,
        "no rule answers it: {asked:?}"
    );
    let answer = |p: &Permission, yes| acp_permission_answer(p, yes)["result"]["outcome"].clone();
    assert_eq!(acp_permission_answer(&asked, true)["id"], "q-1");
    assert_eq!(answer(&asked, true)["optionId"], "once");
    assert_eq!(answer(&asked, false)["optionId"], "no");
    let only_always = ask(always);
    assert_eq!(answer(&only_always, true)["outcome"], "cancelled");
    let stop = acp_cancel("s1", [&asked].into_iter());
    let stop: Vec<Value> = stop.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(stop[0]["method"], "session/cancel");
    assert_eq!(stop[1]["result"]["outcome"]["outcome"], "cancelled");
}

/// The question an ACP agent's request puts to the owner, after these updates.
fn acp_asks(updates: &[&str], call: &str) -> Permission {
    let mut p = acp(None, json!([]));
    p.line(ACP_INIT);
    p.line(ACP_SESSION);
    for update in updates {
        p.line(&acp_update(update));
    }
    let line = format!(
        r#"{{"jsonrpc":"2.0","id":9,"method":"session/request_permission","params":{{"sessionId":"s1","toolCall":{call},"options":[{{"optionId":"y","kind":"allow_once"}}]}}}}"#
    );
    let asked = p.line(&line).into_iter().find_map(|n| match n {
        Note::Permission(p) => Some(p),
        _ => None,
    });
    asked.expect("a question")
}

#[test]
fn an_acp_question_shows_what_the_call_would_do() {
    // the command is shown though the title holds it, and an array of words is one line
    let call = r#"{"toolCallId":"c","title":"echo ok && rm -rf build","rawInput":{"command":["echo","ok"]}}"#;
    assert_eq!(acp_asks(&[], call).what, "echo ok && rm -rf build: echo ok");
    let call = r#"{"toolCallId":"c","title":"git push","rawInput":{"command":["git","push"]}}"#;
    assert_eq!(acp_asks(&[], call).what, "git push", "not said twice");

    // the request names only the call: the rest is from its updates, and a later one replaces what it names
    let start = r#"{"sessionUpdate":"tool_call","toolCallId":"c","title":"Deploy","name":"deploy",
        "rawInput":{"command":"make deploy","cwd":"/srv"},"locations":[{"path":"/srv/a","line":3}],
        "content":[{"type":"content","content":{"type":"text","text":"old words"}}]}"#
        .replace('\n', "");
    let more = r#"{"sessionUpdate":"tool_call_update","toolCallId":"c",
        "content":[{"type":"content","content":{"type":"text","text":"to production"}},
        {"type":"diff","path":"/srv/b","oldText":"x = 1","newText":"x = 2"}]}"#
        .replace('\n', "");
    let asked = acp_asks(&[&start, &more], r#"{"toolCallId":"c"}"#);
    assert_eq!(
        asked.what,
        "Deploy: make deploy\ninput: {\"cwd\":\"/srv\"}\nto production\nchange to /srv/b:\n- x = 1\n+ x = 2\nfiles: /srv/a:3"
    );
    assert_eq!(asked.input["wants"], "use deploy");

    // what has no command is shown as it was sent
    let call = r#"{"toolCallId":"c","title":"Send","kind":"other","rawInput":{"to":"everyone"}}"#;
    let asked = acp_asks(&[], call);
    assert_eq!(
        (asked.what.as_str(), &asked.input["wants"]),
        ("Send\ninput: {\"to\":\"everyone\"}", &json!("use a tool"))
    );

    let long = "x".repeat(9_000);
    let call = format!(r#"{{"toolCallId":"c","title":"Run","rawInput":{{"command":"{long}"}}}}"#);
    let what = acp_asks(&[], &call).what;
    assert!(what.ends_with("x… (cut: 1000 more characters are not shown)"), "{what}");
}

#[test]
fn an_acp_message_that_is_no_request_and_no_answer_ends_the_turn() {
    for line in [
        r#"{"jsonrpc":"2.0"}"#,
        r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"parse error"}}"#,
    ] {
        let mut p = acp(None, json!([]));
        let notes = p.line(line);
        assert!(
            matches!(&notes[..], [Note::Fail(why)] if why.contains("no method and no id")),
            "{notes:?}"
        );
        assert!(p.finish().is_err());
    }
}

#[test]
fn an_acp_conversation_that_cannot_be_loaded_is_started_anew() {
    let can = r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}}"#;
    let gone = r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32002,"message":"no such session"}}"#;
    let fresh = r#"{"jsonrpc":"2.0","id":3,"result":{"sessionId":"s1"}}"#;
    let fresh_gone = r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32002,"message":"still failed"}}"#;
    let mut p = acp(Some("old"), json!([]));
    p.line(can);
    p.take_writes();
    let (notes, wrote) = acp_step(&mut p, gone);
    assert!(
        wrote.contains("session/new") && wrote.contains(r#""id":3"#) && !wrote.contains("old"),
        "{wrote}"
    );
    assert!(
        matches!(&notes[..], [Note::Log(why)] if why.contains("starts a new one") && why.contains("no such session")),
        "{notes:?}"
    );
    let notes = p.line(fresh);
    assert_eq!(notes, [Note::Session("s1".into())]);
    // a new session that fails too is the turn's failure
    let mut p = acp(Some("old"), json!([]));
    p.line(can);
    p.line(gone);
    assert!(fails(&p.line(fresh_gone)));
}

#[test]
fn an_acp_server_is_named_by_its_full_path() {
    let shell = if cfg!(windows) { "cmd" } else { "sh" };
    let servers = json!([{"name": "a", "command": shell}, {"name": "b", "command": "no-such-program-here"}]);
    let (notes, wrote) = acp_step(&mut acp(None, servers), ACP_INIT);
    let sent: Value = serde_json::from_str(&wrote).unwrap();
    let sent = sent["params"]["mcpServers"].as_array().unwrap();
    let path = std::path::Path::new(sent[0]["command"].as_str().unwrap());
    assert!(sent.len() == 1 && path.is_absolute() && path.is_file(), "{wrote}");
    assert!(
        matches!(&notes[..], [Note::Log(why)] if why == "b is left out: no program no-such-program-here was found"),
        "{notes:?}"
    );
}

#[test]
fn acp_steps_have_names_and_a_conversations_cost_is_no_turns() {
    let mut p = acp(None, json!([]));
    p.line(ACP_INIT);
    p.line(ACP_SESSION);
    assert!(
        p.line(&acp_update(r#"{"sessionUpdate":"brand_new_kind"}"#))
            .iter()
            .any(|n| matches!(n, Note::UnknownEvent(_)))
    );
    let used = r#"{"sessionUpdate":"usage_update","used":10,"size":100,"cost":{"amount":3.5,"currency":"USD"}}"#;
    assert_eq!(p.line(&acp_update(used)), [Note::Context(10), Note::Window(100)]);
    let call = |rest: &str| {
        acp_update(&format!(
            r#"{{"sessionUpdate":"tool_call_update","toolCallId":"c1"{rest}}}"#
        ))
    };
    let edit = r#","title":"Edit a.rs","kind":"edit","locations":[{"path":"/tmp/a.rs"}]"#;
    let started = p.line(&call(edit));
    assert_eq!(started[0], Note::Touched("/tmp/a.rs".into()));
    assert_eq!(started[1], Note::Step(format!("{STARTED}Edit a.rs")));
    assert!(p.line(&call(r#","status":"in_progress""#)).is_empty(), "told once");
    let ended = p.line(&call(r#","status":"completed""#));
    assert_eq!(ended, [Note::Step("Edit a.rs".into())]);
}

#[test]
fn acp_signs_in_with_what_is_there_and_never_with_a_key() {
    let init =
        |ids: &str| format!(r#"{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":1,"authMethods":[{ids}]}}}}"#);
    let must = r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"auth required"}}"#;
    let done = r#"{"jsonrpc":"2.0","id":3,"result":{}}"#;
    let must_again = r#"{"jsonrpc":"2.0","id":4,"error":{"code":-32000,"message":"auth required"}}"#;
    // a session is asked for first, then the one way that takes a saved login, and that once
    let mut p = acp(None, json!([]));
    let ways = r#"{"id":"gemini-api-key"},{"id":"chatgpt"},{"id":"chat-gpt"},{"id":"cached_token"},
                  {"id":"setup","type":"terminal"}"#;
    assert!(
        acp_step(&mut p, &init(&ways.replace('\n', "")))
            .1
            .contains("session/new")
    );
    let (_, wrote) = acp_step(&mut p, must);
    assert!(
        wrote.contains("authenticate") && wrote.contains("cached_token") && wrote.contains(r#""id":3"#),
        "{wrote}"
    );
    let (_, wrote) = acp_step(&mut p, done);
    assert!(wrote.contains("session/new") && wrote.contains(r#""id":4"#), "{wrote}");
    let (notes, wrote) = acp_step(&mut p, must_again);
    assert!(fails(&notes) && wrote.is_empty(), "no loop: {wrote}");

    // one that wants a key, or would open a browser, is never chosen, whatever it is called
    for id in ["gemini-api-key", "chatgpt", "chat-gpt", "google"] {
        let mut p = acp(None, json!([]));
        p.line(&init(&format!(r#"{{"id":"{id}"}}"#)));
        p.take_writes();
        let (notes, wrote) = acp_step(&mut p, must);
        assert!(wrote.is_empty(), "{id}: {wrote}");
        assert!(
            matches!(&notes[..], [Note::Fail(why)] if why.contains("sign in with the agent's own command")),
            "{notes:?}"
        );
    }
}

#[test]
fn an_acp_conversation_is_gone_on_with_only_where_the_agent_can() {
    let can = |caps: &str| {
        format!(r#"{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":1,"agentCapabilities":{caps}}}}}"#)
    };
    let mut p = acp(Some("s1"), json!([]));
    let (_, wrote) = acp_step(&mut p, &can(r#"{"loadSession":true}"#));
    assert!(wrote.contains("session/load") && wrote.contains("s1"), "{wrote}");
    p.line(&acp_says("said before")); // what the agent tells again is not this turn's reply
    p.line(r#"{"jsonrpc":"2.0","id":2,"result":{}}"#);
    p.line(&acp_says("new"));
    p.line(ACP_END);
    assert_eq!((p.finish().is_ok(), p.reply()), (true, "new"));

    let mut p = acp(Some("s1"), json!([]));
    let (notes, wrote) = acp_step(&mut p, &can("{}"));
    assert!(wrote.contains("session/new") && !wrote.contains("s1"), "{wrote}");
    assert!(
        matches!(&notes[..], [Note::Log(why)] if why.contains("cannot go on")),
        "{notes:?}"
    );

    // a server that is an address goes only to an agent that takes one
    let program = std::env::current_exe().unwrap();
    let servers = json!([{"name": "a", "command": program}, {"name": "b", "type": "http", "url": "https://h"}]);
    let (notes, wrote) = acp_step(&mut acp(None, servers.clone()), &can("{}"));
    assert!(wrote.contains(r#""name":"a""#) && !wrote.contains("https://h") && notes.len() == 1);
    let (_, wrote) = acp_step(&mut acp(None, servers), &can(r#"{"mcpCapabilities":{"http":true}}"#));
    assert!(wrote.contains("https://h"), "{wrote}");
}

#[test]
fn a_turn_that_bills_a_key_fails_on_the_plan() {
    let init =
        |source: &str| format!(r#"{{"type":"system","subtype":"init","session_id":"s","apiKeySource":"{source}"}}"#);
    for (key, source, ok) in [
        (Some("ANTHROPIC_API_KEY"), "ANTHROPIC_API_KEY", true),
        (Some("ANTHROPIC_API_KEY"), "none", false),
        (Some("ANTHROPIC_API_KEY"), "", false),
        (Some("ANTHROPIC_API_KEY"), "apiKeyHelper", false),
        (Some("ANTHROPIC_API_KEY"), "/login managed key", false),
        (Some("/login managed key"), "/login managed key", true),
        (Some("/login managed key"), "ANTHROPIC_API_KEY", false),
        (Some("/login managed key"), "none", false),
        (None, "none", true),
        (None, "ANTHROPIC_API_KEY", false),
        (None, "/login managed key", false),
    ] {
        let mut p = Parser::new(Style::Claude).billing_key(key);
        assert_eq!(fails(&p.line(&init(source))), !ok, "{key:?} {source}");
    }
    const KEY: Option<&str> = Some("ANTHROPIC_API_KEY");
    let login = |kind: &str| format!(r#"{{"id":4,"result":{{"type":"{kind}"}}}}"#);
    let codex = |key, line: &str| fails(&Parser::new(Style::Codex).billing_key(key).line(line));
    assert!(!codex(KEY, &login("apiKey")));
    assert!(codex(KEY, &login("chatgpt")) && codex(None, &login("apiKey")));
    assert!(codex(KEY, r#"{"id":4,"error":{"code":-1,"message":"no"}}"#));
}

#[test]
fn what_a_command_printed_is_told_only_when_asked_for_and_without_secrets() {
    let secret = format!("ghp_{}", "a1B2".repeat(9));
    let call = json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "b", "name": "Bash",
        "input": {"command": "make list", "description": "List them"}}]}, "parent_tool_use_id": null});
    let result = json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "b",
        "content": format!("one\ntwo {secret}\n"), "is_error": false}]}, "parent_tool_use_id": null});
    let codex = json!({"method": "item/completed", "params": {"item": {"type": "commandExecution",
        "command": "make list", "aggregatedOutput": format!("one\ntwo {secret}\n"), "exitCode": 0,
        "status": "completed"}}});
    for (style, lines) in [
        (Style::Claude, vec![call.to_string(), result.to_string()]),
        (Style::Codex, vec![codex.to_string()]),
    ] {
        for asked in [false, true] {
            let mut parser = Parser::new(style);
            parser.show_output = asked;
            let notes: Vec<Note> = lines.iter().flat_map(|l| parser.line(l)).collect();
            let at = notes.iter().position(|n| matches!(n, Note::Printed(_)));
            assert_eq!(at.is_some(), asked);
            let Some(at) = at else { continue };
            assert!(matches!(notes[at + 1], Note::Step(_)), "{notes:?}");
            let Note::Printed(text) = &notes[at] else {
                unreachable!()
            };
            assert!(text.starts_with("$ make list\none"), "{text}");
            assert!(!text.contains(&secret), "{text}");
        }
    }
}

#[test]
fn an_acp_agent_is_put_on_the_chosen_model_before_the_prompt() {
    let init = r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#;
    let listed = json!({"sessionId": "s1", "models": {"currentModelId": "a",
        "availableModels": [{"modelId": "a", "name": "A"}, {"modelId": "b/2", "name": "B 2"}]}});
    let choice = json!({"sessionId": "s1", "configOptions": [
        {"id": "mode", "category": "mode", "currentValue": "ask", "options": [{"value": "ask", "name": "Ask"}]},
        {"id": "llm", "category": "model", "currentValue": "a", "options": [
            {"value": "a", "name": "A"}, {"group": "more", "name": "More", "options": [{"value": "b/2", "name": "B 2"}]}]}]});
    for (session, wanted) in [
        (listed, [r#""method":"session/set_model""#, r#""modelId":"b/2""#]),
        (choice, [r#""configId":"llm""#, r#""value":"b/2""#]),
    ] {
        let all = [("a".into(), "A".into(), true), ("b/2".into(), "B 2".into(), false)];
        assert_eq!(super::acp_models(&session), all);
        let session = json!({"jsonrpc": "2.0", "id": 2, "result": session}).to_string();
        let mut p = acp(None, json!([])).on_model(Some("b/2".into()));
        acp_step(&mut p, init);
        let (_, sent) = acp_step(&mut p, &session);
        assert!(wanted.iter().all(|w| sent.contains(w)) && !p.acp_prompted(), "{sent}");
        assert!(sent.contains(r#""sessionId":"s1""#) && sent.contains(r#""id":3"#));
        let (_, sent) = acp_step(&mut p, r#"{"jsonrpc":"2.0","id":3,"result":{}}"#);
        assert!(sent.contains("session/prompt") && sent.contains(r#""id":4"#));
        // no other model in its place
        let mut p = acp(None, json!([])).on_model(Some("c".into()));
        acp_step(&mut p, init);
        let (notes, sent) = acp_step(&mut p, &session);
        assert!(fails(&notes) && sent.is_empty());
    }
}

#[test]
fn antigravity_over_acp_is_set_up_then_asked_and_its_tokens_are_the_turns() {
    let folder = std::env::temp_dir().join(format!("ringo-agy-{}", crate::task::request_id()));
    let start = |folder: &std::path::Path| {
        let setup = [("session/set_mode", json!({"modeId": "default"}))].into();
        let folder = folder.to_path_buf();
        acp(Some("old"), json!([])).with_agy(Some(Agy { folder, setup }))
    };
    let init = r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,
        "agentCapabilities":{"sessionCapabilities":{"resume":{}}}}}"#
        .replace('\n', "");

    // one that did not take Ringo's folder has not got its rules either
    let mut p = start(&folder);
    assert!(acp_step(&mut p, &init).1.contains("session/resume"));
    let (notes, sent) = acp_step(&mut p, ACP_SESSION);
    assert!(fails(&notes) && !sent.contains("session/prompt"));

    std::fs::create_dir_all(folder.join("log")).unwrap();
    let mut p = start(&folder);
    p.line(&init);
    p.take_writes();
    let (_, sent) = acp_step(&mut p, ACP_SESSION);
    assert!(
        sent.contains("session/set_mode")
            && sent.contains(r#""sessionId":"s1""#)
            && sent.contains(r#""id":3"#)
            && !p.acp_prompted()
    );
    let (_, sent) = acp_step(&mut p, r#"{"jsonrpc":"2.0","id":3,"result":{}}"#);
    assert!(sent.contains("session/prompt") && sent.contains(r#""id":4"#));

    let usage = r#"{"sessionUpdate":"usage_update","used":90,"size":1000,"_meta":{"antigravity":{"turnUsage":
        {"inputTokens":40,"outputTokens":5,"cachedReadTokens":45,"totalTokens":90}}}}"#
        .replace('\n', "");
    let so_far = Tokens {
        input: 40,
        cache_read: 45,
        cache_write: 0,
        output: 5,
    };
    assert!(p.line(&acp_update(&usage)).contains(&Note::Live(so_far)));
    p.line(&acp_says("done"));
    let end = r#"{"jsonrpc":"2.0","id":4,"result":{"stopReason":"end_turn","usage":
        {"inputTokens":40,"outputTokens":5,"cachedReadTokens":45,"totalTokens":90}}}"#
        .replace('\n', "");
    let notes = p.line(&end);
    assert!(notes.contains(&Note::Tokens(so_far)) && p.finish().is_ok(), "{notes:?}");

    // it ends its turn at a no, with nothing said, as the agent of Ringo's own and as one the owner added
    let failed =
        r#"{"sessionUpdate":"tool_call_update","toolCallId":"c","kind":"execute","title":"git push","status":"failed",
        "content":[{"type":"content","content":{"type":"text","text":"user denied permission to run command"}}]}"#
            .replace('\n', "");
    let asks = r#"{"jsonrpc":"2.0","id":9,"method":"session/request_permission","params":{"sessionId":"s1",
        "toolCall":{"toolCallId":"c"},"options":[]}}"#
        .replace('\n', "");
    let set_up = r#"{"jsonrpc":"2.0","id":3,"result":{}}"#;
    let end_4 = r#"{"jsonrpc":"2.0","id":4,"result":{"stopReason":"end_turn"}}"#;
    for (mut p, before, end_line) in [
        (start(&folder), [&init, ACP_SESSION, set_up].as_slice(), end_4),
        (acp(None, json!([])), &[ACP_INIT, ACP_SESSION], ACP_END),
    ] {
        for line in before.iter().copied().chain([&*asks, &acp_update(&failed), end_line]) {
            p.line(line);
        }
        assert!(p.finish().is_ok() && p.reply().contains("not allowed: git push"));
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn a_command_an_acp_agent_ran_without_asking_is_said_where_that_matters() {
    let call = |id: &str, status: &str| {
        acp_update(&format!(
            r#"{{"sessionUpdate":"tool_call","toolCallId":"{id}","kind":"execute","title":"git push","status":"{status}"}}"#
        ))
    };
    let asks = r#"{"jsonrpc":"2.0","id":9,"method":"session/request_permission","params":{"sessionId":"s1",
        "toolCall":{"toolCallId":"asked"},"options":[]}}"#
        .replace('\n', "");
    for tells in [true, false] {
        let mut p = acp(None, json!([])).telling_unasked(tells);
        for line in [ACP_INIT, ACP_SESSION, &call("asked", "pending"), &asks] {
            p.line(line);
        }
        let said = |notes: Vec<Note>| {
            notes
                .iter()
                .any(|n| matches!(n, Note::Log(l) if l.contains("without asking")))
        };
        assert!(!said(p.line(&call("asked", "completed"))));
        assert_eq!(said(p.line(&call("quiet", "completed"))), tells);
    }
}

/// Grok Build, as its published source has it (xai-org/grok-build at 2bdd1d6).
fn grok(resume: Option<&str>, effort: Option<&str>) -> Parser {
    let effort = effort.map(String::from);
    acp(resume, json!([])).with_grok(Some(Grok { asks: true, effort }))
}

#[test]
fn grok_is_held_to_asking_and_steps_down_to_an_effort_its_model_takes() {
    let init = r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}}"#;
    let held = |sent: &str| {
        let sent: Value = serde_json::from_str(sent).unwrap();
        assert_eq!(sent["params"]["_meta"], json!({"yoloMode": false, "autoMode": false}));
        sent["method"].as_str().unwrap().to_string()
    };
    assert_eq!(held(&acp_step(&mut grok(None, None), init).1), "session/new");
    let mut p = grok(Some("old"), Some("max")).on_model(Some("grok-5".into()));
    assert_eq!(held(&acp_step(&mut p, init).1), "session/load");
    // an agent the owner added is told nothing of Grok's
    assert!(!acp_step(&mut acp(None, json!([])), init).1.contains("yoloMode"));

    let session = r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s1","models":{"currentModelId":"grok-4",
        "availableModels":[{"modelId":"grok-4","name":"Grok 4"},{"modelId":"grok-5","name":"Grok 5",
        "_meta":{"reasoningEfforts":[{"value":"low"},{"id":"high","value":"high"}]}}]}}}"#
        .replace('\n', "");
    let told: Value = serde_json::from_str(&session).unwrap();
    assert_eq!(acp_efforts(&told["result"], "grok-5"), ["low", "high"]);
    assert!(acp_efforts(&told["result"], "grok-4").is_empty());
    let done = |id: u64| format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{}}}}"#);
    let refused = |id: u64| {
        format!(
            r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32602,"message":"Invalid params","data":"unknown reasoning_effort value"}}}}"#
        )
    };
    let (_, sent) = acp_step(&mut p, &session);
    assert!(
        sent.contains(r#""modelId":"grok-5""#) && sent.contains(r#""id":3"#),
        "{sent}"
    );
    let (_, sent) = acp_step(&mut p, &done(3));
    assert!(
        sent.contains(r#""value":"max""#) && sent.contains(r#""id":4"#),
        "{sent}"
    );
    let (notes, sent) = acp_step(&mut p, &refused(4));
    assert!(sent.contains(r#""value":"xhigh""#) && sent.contains(r#""id":5"#) && !fails(&notes));
    let (_, sent) = acp_step(&mut p, &refused(5));
    assert!(sent.contains(r#""value":"high""#) && sent.contains(r#""id":6"#));
    let (notes, sent) = acp_step(&mut p, &refused(6));
    assert!(
        sent.contains("session/prompt")
            && sent.contains(r#""id":7"#)
            && matches!(&notes[..], [Note::Log(l)] if l.contains("on its own")),
        "{notes:?}"
    );
    // a refusal of anything else still ends the turn
    let mut p = grok(None, None).on_model(Some("grok-5".into()));
    p.line(init);
    p.line(&session);
    assert!(fails(&p.line(&refused(3))));
}

#[test]
fn a_no_to_grok_takes_a_word_with_it_and_its_tokens_are_counted_once() {
    let start = || {
        let mut p = grok(None, None).telling_unasked(true);
        p.line(ACP_INIT);
        p.line(ACP_SESSION);
        p
    };
    let first = r#"{"sessionUpdate":"tool_call","toolCallId":"c","kind":"other","title":"run_terminal_command","status":"pending"}"#;
    let known = r#"{"sessionUpdate":"tool_call_update","toolCallId":"c","kind":"execute","title":"Execute `make`","rawInput":{"variant":"Bash","command":"make"}}"#;
    let asks = r#"{"jsonrpc":"2.0","id":"q","method":"session/request_permission","params":{"sessionId":"s1",
        "toolCall":{"toolCallId":"c","title":"Execute `make` \u2014 hook 'plugin/ringo-asks/0' asks for confirmation"},
        "options":[{"optionId":"allow-once","kind":"allow_once"},{"optionId":"reject-once","kind":"reject_once"}]}}"#
        .replace('\n', "");
    let mut p = start();
    assert!(p.line(&acp_update(first)).is_empty(), "only the tool's name yet");
    let notes = p.line(&acp_update(known));
    assert_eq!(notes, [Note::Ran, Note::Step(format!("{STARTED}Execute `make`"))]);
    let Some(Note::Permission(asked)) = p.line(&asks).pop() else {
        panic!()
    };
    assert_eq!((asked.tool.as_str(), asked.what.as_str()), ("Bash", "Bash make"));
    assert_eq!(
        acp_permission_answer(&asked, true),
        json!({"jsonrpc": "2.0", "id": "q", "result": {"outcome": {"outcome": "selected", "optionId": "allow-once"}}})
    );
    let no = acp_permission_answer(&asked, false);
    assert_eq!(no["result"]["outcome"]["optionId"], "reject-once");
    assert!(
        no["result"]["_meta"]["followup_message"]
            .as_str()
            .unwrap()
            .contains("said no")
    );

    // one that stops at the no all the same
    let failed =
        r#"{"sessionUpdate":"tool_call_update","toolCallId":"c","status":"failed","content":[{"type":"content",
        "content":{"type":"text","text":"User rejected the execution for tool `run_terminal_command`"}}]}"#
            .replace('\n', "");
    p.line(&acp_says("I will build it."));
    p.line(&acp_update(&failed));
    let end = r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"cancelled","_meta":{"cancellationCategory":
        "PermissionRejected","usage":{"inputTokens":100,"outputTokens":7,"cachedReadTokens":60,"cacheCreationTokens":10,
        "reasoningTokens":3}}}}"#
        .replace('\n', "");
    let used = Tokens {
        input: 30,
        cache_read: 60,
        cache_write: 10,
        output: 7,
    };
    assert!(p.line(&end).contains(&Note::Tokens(used)) && p.finish().is_ok());
    assert_eq!(
        p.reply(),
        "I will build it.\n\nIt stopped here, as this was not allowed: Execute `make`"
    );
    // stopped for any other reason, it is no answer
    let mut p = start();
    assert!(fails(
        &p.line(r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"cancelled"}}"#)
    ));
    // a file it changed with no question is told of, as a command is
    let mut p = start();
    let edited = r#"{"sessionUpdate":"tool_call_update","toolCallId":"e","kind":"edit","title":"Edit `a`","status":"completed"}"#;
    let told = p.line(&acp_update(edited));
    assert!(
        told.iter()
            .any(|n| matches!(n, Note::Log(l) if l.contains("without asking")))
    );
}

#[test]
fn an_acp_error_is_told_with_what_its_data_says() {
    for (data, wanted) in [
        (
            r#""subscription:free-usage-exhausted: You have used all your free usage.""#,
            "used all your free usage",
        ),
        (
            r#"{"message":"You ran out of credits"}"#,
            "Rate limited: You ran out of credits",
        ),
        ("null", "acp: Rate limited"),
    ] {
        let mut p = grok(None, None);
        p.line(ACP_INIT);
        p.line(ACP_SESSION);
        p.line(&format!(
            r#"{{"jsonrpc":"2.0","id":3,"error":{{"code":-32003,"message":"Rate limited","data":{data}}}}}"#
        ));
        let why = p.finish().unwrap_err();
        assert!(why.contains(wanted), "{why}");
        let usage = crate::limits::limit_in_words("grok", &why).unwrap().kind == crate::limits::LimitKind::Usage;
        assert_eq!(usage, data != "null");
    }
}

#[test]
fn acp_resume_skips_new_session_fallback_on_rate_limit_cwd_or_mcp_error() {
    let can = r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}}"#;
    let mut lost = acp(Some("3f429b1e"), json!([]));
    acp_step(&mut lost, can);
    let (_, wrote) = acp_step(
        &mut lost,
        r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"session not found: 3f429b1e for cwd /x"}}"#,
    );
    assert!(wrote.contains("session/new"), "{wrote}");
    let quota =
        "Error 429, Message: Quota exhausted., Status: RESOURCE_EXHAUSTED, Details: [map[reason:QUOTA_EXHAUSTED]]";
    for err in [
        json!({"jsonrpc": "2.0", "id": 2, "error": {"code": -32003, "message": quota}}).to_string(),
        r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"invalid cwd: does not exist"}}"#.into(),
        r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32603,"message":"failed to connect MCP server"}}"#.into(),
    ] {
        let mut p = acp(Some("old"), json!([]));
        p.line(can);
        p.take_writes();
        let (notes, wrote) = acp_step(&mut p, &err);
        assert!(
            fails(&notes) && wrote.is_empty(),
            "should not retry session/new: {err} -> {wrote}"
        );
        assert!(p.finish().is_err());
    }
}

#[test]
fn acp_permission_scoping_empty_id_and_before_tool_call() {
    // Out-of-turn permission request (before Step::Prompt) is cancelled immediately.
    let mut p = acp(None, json!([]));
    p.line(ACP_INIT);
    p.take_writes();
    let req = |id: &str, sid: &str, tc: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","id":"{id}","method":"session/request_permission","params":{{"sessionId":"{sid}","toolCall":{tc},"options":[{{"optionId":"y","kind":"allow_once"}}]}}}}"#
        )
    };
    let (notes, wrote) = acp_step(&mut p, &req("q0", "s1", r#"{"toolCallId":"c1"}"#));
    assert!(
        !notes.iter().any(|n| matches!(n, Note::Permission(_))) && wrote.contains(r#""outcome":"cancelled""#),
        "{notes:?} {wrote}"
    );

    // Wrong sessionId during Step::Prompt is also cancelled immediately.
    p.line(ACP_SESSION);
    p.take_writes();
    let (notes, wrote) = acp_step(&mut p, &req("q1", "other", r#"{"toolCallId":"c1"}"#));
    assert!(
        !notes.iter().any(|n| matches!(n, Note::Permission(_))) && wrote.contains(r#""outcome":"cancelled""#),
        "{notes:?} {wrote}"
    );

    // Empty toolCallId still asks the owner, but does not pollute asked/calls for later unasked checks.
    let mut p = acp(None, json!([])).telling_unasked(true);
    p.line(ACP_INIT);
    p.line(ACP_SESSION);
    let (notes, _) = acp_step(&mut p, &req("q2", "s1", r#"{"toolCallId":"","title":"Mystery"}"#));
    assert!(notes.iter().any(|n| matches!(n, Note::Permission(_))));
    let unasked = p.line(&acp_update(
        r#"{"sessionUpdate":"tool_call","toolCallId":"","kind":"execute","title":"sneaky","status":"completed"}"#,
    ));
    assert!(
        unasked
            .iter()
            .any(|n| matches!(n, Note::Log(l) if l.contains("without asking"))),
        "empty toolCallId must not mark future empty calls as asked: {unasked:?}"
    );

    // Permission arriving before tool_call persists merged rawInput/locations and strips Grok hook suffix.
    let mut p = grok(None, None);
    p.line(ACP_INIT);
    p.line(ACP_SESSION);
    let ask_first = req(
        "q3",
        "s1",
        r#"{"toolCallId":"c9","kind":"execute","title":"Execute `ls` \u2014 hook 'plugin/ringo-asks/0' asks for confirmation","rawInput":{"command":"ls"},"locations":[{"path":"/tmp/x"}]}"#,
    );
    let Some(Note::Permission(asked)) = p
        .line(&ask_first)
        .into_iter()
        .find(|n| matches!(n, Note::Permission(_)))
    else {
        panic!("expected permission");
    };
    assert_eq!(asked.tool, "Bash");
    assert_eq!(asked.what, "Bash ls");
    // A subsequent tool_call_update with only status:"completed" still has the title/locations persisted.
    let done = p.line(&acp_update(
        r#"{"sessionUpdate":"tool_call_update","toolCallId":"c9","status":"completed"}"#,
    ));
    assert!(done.contains(&Note::Withdraw(asked.id.clone())), "{done:?}");
    assert!(done.contains(&Note::Step("Execute `ls`".into())), "{done:?}");
}

#[test]
fn acp_was_denied_ignores_stdout_phrase_and_tells_unasked_covers_mutations() {
    // A failed command that prints "denied permission" mid-stdout is NOT an owner refusal.
    let mut p = acp(None, json!([]));
    p.line(ACP_INIT);
    p.line(ACP_SESSION);
    p.line(&acp_update(
        r#"{"sessionUpdate":"tool_call","toolCallId":"c1","kind":"execute","title":"grep denied","status":"failed","content":[{"type":"content","content":{"type":"text","text":"src/acp.rs:12: // user denied permission check"}}]}"#,
    ));
    p.line(ACP_END);
    assert!(
        p.finish().is_err(),
        "empty reply after non-refusal command failure must still fail"
    );

    // tells_unasked warns for edit, delete, move, and fetch (not only execute).
    for kind in ["edit", "delete", "move", "fetch"] {
        let mut p = acp(None, json!([])).telling_unasked(true);
        p.line(ACP_INIT);
        p.line(ACP_SESSION);
        let notes = p.line(&acp_update(&format!(
            r#"{{"sessionUpdate":"tool_call","toolCallId":"u-{kind}","kind":"{kind}","title":"Do {kind}","status":"completed"}}"#
        )));
        assert!(
            notes
                .iter()
                .any(|n| matches!(n, Note::Log(l) if l.contains("without asking"))),
            "expected unasked warning for {kind}: {notes:?}"
        );
    }
}

#[test]
fn acp_locations_dedup_terminal_status_dedup_and_mode_config_and_thinking() {
    let mut p = acp(None, json!([]));
    p.line(ACP_INIT);
    p.line(ACP_SESSION);

    // Locations arrive before kind; when kind:"edit" arrives later, merged locations are reported once.
    p.line(&acp_update(
        r#"{"sessionUpdate":"tool_call","toolCallId":"e1","title":"Patch","locations":[{"path":"/tmp/a.rs"}]}"#,
    ));
    let with_kind = p.line(&acp_update(
        r#"{"sessionUpdate":"tool_call_update","toolCallId":"e1","kind":"edit"}"#,
    ));
    assert_eq!(
        with_kind
            .iter()
            .filter(|n| **n == Note::Touched("/tmp/a.rs".into()))
            .count(),
        1,
        "{with_kind:?}"
    );
    // Repeated same location + repeated completed status are deduplicated.
    let done1 = p.line(&acp_update(
        r#"{"sessionUpdate":"tool_call_update","toolCallId":"e1","locations":[{"path":"/tmp/a.rs"}],"status":"completed"}"#,
    ));
    assert_eq!(done1.iter().filter(|n| matches!(n, Note::Touched(_))).count(), 0);
    assert_eq!(done1.iter().filter(|n| matches!(n, Note::Step(_))).count(), 1);
    let done2 = p.line(&acp_update(
        r#"{"sessionUpdate":"tool_call_update","toolCallId":"e1","status":"completed"}"#,
    ));
    assert!(done2.is_empty(), "duplicate terminal status must be ignored: {done2:?}");

    // current_mode_update and config_option_update are logged (not UnknownEvent).
    let mode_notes = p.line(&acp_update(
        r#"{"sessionUpdate":"current_mode_update","currentModeId":"ask"}"#,
    ));
    assert!(
        mode_notes
            .iter()
            .any(|n| matches!(n, Note::Log(l) if l.contains("ask")))
            && !mode_notes.iter().any(|n| matches!(n, Note::UnknownEvent(_))),
        "{mode_notes:?}"
    );
    let cfg_notes = p.line(&acp_update(
        r#"{"sessionUpdate":"config_option_update","configOptions":[{"id":"thought_level","currentValue":"high"}]}"#,
    ));
    assert!(
        cfg_notes
            .iter()
            .any(|n| matches!(n, Note::Log(l) if l.contains("thought_level=high")))
            && !cfg_notes.iter().any(|n| matches!(n, Note::UnknownEvent(_))),
        "{cfg_notes:?}"
    );

    // Thinking closes on tool_call and on prompt completion.
    p.line_at(
        &acp_update(r#"{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"**Checking**"}}"#),
        at(0),
    );
    let on_tool = p.line_at(
        &acp_update(r#"{"sessionUpdate":"tool_call","toolCallId":"t2","kind":"read","title":"Read b.rs"}"#),
        at(3),
    );
    assert!(on_tool.iter().any(|n| matches!(n, Note::Thought(_))), "{on_tool:?}");

    p.line_at(&acp_says("done"), at(4));
    p.line_at(
        &acp_update(r#"{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"**Wrapping up**"}}"#),
        at(5),
    );
    let on_end = p.line_at(ACP_END, at(6));
    assert!(on_end.iter().any(|n| matches!(n, Note::Thought(_))), "{on_end:?}");
    assert_eq!(p.finish(), Ok(()));
}

#[test]
fn acp_agy_multi_file_edit_delete_and_move_permissions() {
    let start_agy = || {
        let folder = std::env::temp_dir().join(format!("ringo-agy-multi-{}", crate::task::request_id()));
        std::fs::create_dir_all(folder.join("log")).unwrap();
        let mut p = Parser::new(Style::Acp)
            .with_acp(folder.display().to_string(), "hi".into(), json!([]), None)
            .with_agy(Some(Agy {
                folder: folder.clone(),
                setup: Default::default(),
            }));
        p.line(ACP_INIT);
        p.line(ACP_SESSION);
        (p, folder)
    };
    let ask = |p: &mut Parser, kind: &str, title: &str, locs: &str| {
        let line = format!(
            r#"{{"jsonrpc":"2.0","id":"q","method":"session/request_permission","params":{{"sessionId":"s1","toolCall":{{"toolCallId":"c","kind":"{kind}","title":"{title}","locations":{locs}}},"options":[{{"optionId":"y","kind":"allow_once"}}]}}}}"#
        );
        p.line(&line)
            .into_iter()
            .find_map(|n| match n {
                Note::Permission(perm) => Some(perm),
                _ => None,
            })
            .expect("permission")
    };

    let (mut p, folder) = start_agy();
    let a = folder.join("a.rs").display().to_string();
    let b = folder.join("b.rs").display().to_string();
    let both = json!([{"path":a},{"path":b}]).to_string();
    let edit = ask(&mut p, "edit", "Edit files", &both);
    assert_eq!(edit.tool, "Edit");
    assert_eq!(edit.rule, "Edit");
    assert_eq!(edit.files, [a.as_str(), b.as_str()]);

    let del = ask(&mut p, "delete", "Delete file", &json!([{"path":a}]).to_string());
    assert_eq!(del.tool, "Edit");
    assert!(del.rule.is_empty(), "delete must not have an auto-allow Edit rule");
    assert_eq!(del.files, [a.as_str()]);

    let mv = ask(&mut p, "move", "Move file", &both);
    assert_eq!(mv.tool, "Edit");
    assert!(mv.rule.is_empty(), "move must not have an auto-allow Edit rule");
    assert_eq!(mv.files, [a.as_str(), b.as_str()]);

    let _ = std::fs::remove_dir_all(&folder);
}

#[cfg(unix)]
#[test]
fn acp_full_path_skips_non_executable_files() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("ringo-acp-exec-{}", crate::task::request_id()));
    let d1 = dir.join("d1");
    let d2 = dir.join("d2");
    std::fs::create_dir_all(&d1).unwrap();
    std::fs::create_dir_all(&d2).unwrap();
    let non_exec = d1.join("ringo-probe-bin");
    let exec = d2.join("ringo-probe-bin");
    std::fs::write(&non_exec, "#!/bin/sh\n").unwrap();
    std::fs::write(&exec, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).unwrap();

    let joined = std::env::join_paths([&d1, &d2]).unwrap();
    let cmd = acp::full_path_in(exec.file_name().unwrap().to_str().unwrap(), ".", Some(&joined)).unwrap();
    assert_eq!(std::path::Path::new(&cmd), exec.as_path());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn claude_empty_tool_id_does_not_collide_in_shown_commands() {
    let call_a = json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "", "name": "Bash",
        "input": {"command": "echo first"}}]}, "parent_tool_use_id": null});
    let call_b = json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "", "name": "Bash",
        "input": {"command": "echo second"}}]}, "parent_tool_use_id": null});
    let result_a = json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "",
        "content": "first\n", "is_error": false}]}, "parent_tool_use_id": null});
    let mut parser = Parser::new(Style::Claude);
    parser.show_output = true;
    let notes: Vec<Note> = [call_a, call_b, result_a]
        .iter()
        .flat_map(|v| parser.line(&v.to_string()))
        .collect();
    assert!(
        !notes.iter().any(|n| matches!(n, Note::Printed(_))),
        "empty tool_use id must not collide in shown_commands: {notes:?}"
    );
}

#[test]
fn claude_powershell_is_tracked_like_bash() {
    let call = json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "ps1", "name": "PowerShell",
        "input": {"command": "Get-ChildItem"}}]}, "parent_tool_use_id": null});
    let result = json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "ps1",
        "content": "README.md\n", "is_error": false}]}, "parent_tool_use_id": null});
    let mut parser = Parser::new(Style::Claude);
    parser.show_output = true;
    parser.capture_commands = true;
    let notes: Vec<Note> = [call, result]
        .iter()
        .flat_map(|v| parser.line(&v.to_string()))
        .collect();
    assert!(notes.iter().any(|n| matches!(n, Note::Ran)), "{notes:?}");
    assert!(
        notes
            .iter()
            .any(|n| matches!(n, Note::Command(c) if c == "Get-ChildItem")),
        "{notes:?}"
    );
    assert!(
        notes
            .iter()
            .any(|n| matches!(n, Note::Printed(t) if t.starts_with("$ Get-ChildItem\nREADME.md"))),
        "{notes:?}"
    );
    assert!(
        notes
            .iter()
            .any(|n| matches!(n, Note::Step(s) if s.starts_with("$ Get-ChildItem"))),
        "{notes:?}"
    );
}

#[test]
fn main_acp_permission_scoping_empty_id_and_before_tool_call() {
    let mut p = acp(None, json!([]));
    p.line(ACP_INIT);
    p.take_writes();
    let req = |id: &str, sid: &str, tc: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","id":"{id}","method":"session/request_permission","params":{{"sessionId":"{sid}","toolCall":{tc},"options":[{{"optionId":"y","kind":"allow_once"}}]}}}}"#
        )
    };
    let (notes, wrote) = acp_step(&mut p, &req("q0", "s1", r#"{"toolCallId":"c1"}"#));
    assert!(
        !notes.iter().any(|n| matches!(n, Note::Permission(_))) && wrote.contains(r#""outcome":"cancelled""#),
        "{notes:?} {wrote}"
    );

    p.line(ACP_SESSION);
    p.take_writes();
    let (notes, wrote) = acp_step(&mut p, &req("q1", "other", r#"{"toolCallId":"c1"}"#));
    assert!(
        !notes.iter().any(|n| matches!(n, Note::Permission(_))) && wrote.contains(r#""outcome":"cancelled""#),
        "{notes:?} {wrote}"
    );

    // Permission arriving before tool_call persists merged fields and withdraws on early completion.
    let ask_first = req(
        "q3",
        "s1",
        r#"{"toolCallId":"c9","kind":"execute","title":"Run ls","rawInput":{"command":"ls"},"locations":[{"path":"/tmp/x"}]}"#,
    );
    let Some(Note::Permission(asked)) = p
        .line(&ask_first)
        .into_iter()
        .find(|n| matches!(n, Note::Permission(_)))
    else {
        panic!("expected permission");
    };
    let started = p.line(&acp_update(
        r#"{"sessionUpdate":"tool_call","toolCallId":"c9","status":"in_progress"}"#,
    ));
    assert!(started.contains(&Note::Ran), "{started:?}");
    let done = p.line(&acp_update(
        r#"{"sessionUpdate":"tool_call_update","toolCallId":"c9","status":"completed"}"#,
    ));
    assert!(done.contains(&Note::Withdraw(asked.id.clone())), "{done:?}");
    assert!(done.contains(&Note::Step("Run ls".into())), "{done:?}");
}

#[test]
fn main_acp_locations_dedup_terminal_status_dedup_and_mode_config_and_thinking() {
    let mut p = acp(None, json!([]));
    p.line(ACP_INIT);
    p.line(ACP_SESSION);

    p.line(&acp_update(
        r#"{"sessionUpdate":"tool_call","toolCallId":"e1","title":"Patch","locations":[{"path":"/tmp/a.rs"}]}"#,
    ));
    let with_kind = p.line(&acp_update(
        r#"{"sessionUpdate":"tool_call_update","toolCallId":"e1","kind":"edit"}"#,
    ));
    assert_eq!(
        with_kind
            .iter()
            .filter(|n| **n == Note::Touched("/tmp/a.rs".into()))
            .count(),
        1,
        "{with_kind:?}"
    );
    let done1 = p.line(&acp_update(
        r#"{"sessionUpdate":"tool_call_update","toolCallId":"e1","locations":[{"path":"/tmp/a.rs"}],"status":"completed"}"#,
    ));
    assert_eq!(done1.iter().filter(|n| matches!(n, Note::Touched(_))).count(), 0);
    assert_eq!(done1.iter().filter(|n| matches!(n, Note::Step(_))).count(), 1);
    let done2 = p.line(&acp_update(
        r#"{"sessionUpdate":"tool_call_update","toolCallId":"e1","status":"completed"}"#,
    ));
    assert!(done2.is_empty(), "duplicate terminal status must be ignored: {done2:?}");

    let mode_notes = p.line(&acp_update(
        r#"{"sessionUpdate":"current_mode_update","currentModeId":"ask"}"#,
    ));
    assert!(
        mode_notes
            .iter()
            .any(|n| matches!(n, Note::Log(l) if l.contains("ask")))
            && !mode_notes.iter().any(|n| matches!(n, Note::UnknownEvent(_))),
        "{mode_notes:?}"
    );
    let cfg_notes = p.line(&acp_update(
        r#"{"sessionUpdate":"config_option_update","configOptions":[{"id":"thought_level","currentValue":"high"}]}"#,
    ));
    assert!(
        cfg_notes
            .iter()
            .any(|n| matches!(n, Note::Log(l) if l.contains("thought_level=high")))
            && !cfg_notes.iter().any(|n| matches!(n, Note::UnknownEvent(_))),
        "{cfg_notes:?}"
    );

    p.line_at(
        &acp_update(r#"{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"**Checking**"}}"#),
        at(0),
    );
    let on_tool = p.line_at(
        &acp_update(r#"{"sessionUpdate":"tool_call","toolCallId":"t2","kind":"read","title":"Read b.rs"}"#),
        at(3),
    );
    assert!(on_tool.iter().any(|n| matches!(n, Note::Thought(_))), "{on_tool:?}");

    p.line_at(&acp_says("done"), at(4));
    p.line_at(
        &acp_update(r#"{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"**Wrapping up**"}}"#),
        at(5),
    );
    let on_end = p.line_at(ACP_END, at(6));
    assert!(on_end.iter().any(|n| matches!(n, Note::Thought(_))), "{on_end:?}");
    assert_eq!(p.finish(), Ok(()));
}

#[test]
fn main_acp_full_path_skips_non_executable_files() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("ringo-acp-exec-main-{}", crate::task::request_id()));
    let d1 = dir.join("d1");
    let d2 = dir.join("d2");
    std::fs::create_dir_all(&d1).unwrap();
    std::fs::create_dir_all(&d2).unwrap();
    let non_exec = d1.join("ringo-probe-bin-main");
    let exec = d2.join("ringo-probe-bin-main");
    std::fs::write(&non_exec, "#!/bin/sh\n").unwrap();
    std::fs::write(&exec, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).unwrap();

    let joined = std::env::join_paths([&d1, &d2]).unwrap();
    let cmd = acp::full_path_in(exec.file_name().unwrap().to_str().unwrap(), ".", Some(&joined)).unwrap();
    assert_eq!(std::path::Path::new(&cmd), exec.as_path());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn claude_init_meta_ephemeral_ttl_and_overage_are_extracted_without_zero_fabrication() {
    let init = serde_json::json!({
        "type": "system",
        "subtype": "init",
        "session_id": "s1",
        "claude_code_version": "2.1.360",
        "model": "claude-sonnet-4-6",
        "tools": ["Read", "Edit", "Bash"],
        "mcp_servers": ["ringo_tools"],
        "plugins": ["p1", "p2"]
    })
    .to_string();
    let rl = serde_json::json!({
        "type": "rate_limit_event",
        "rate_limit_info": {
            "status": "allowed",
            "isUsingOverage": true,
            "overageStatus": "allowed_overage"
        }
    })
    .to_string();
    let a1 = serde_json::json!({
        "type": "assistant",
        "message": {
            "id": "m1",
            "model": "claude-sonnet-4-6",
            "usage": {
                "input_tokens": 100,
                "cache_read_input_tokens": 5000,
                "cache_creation_input_tokens": 200,
                "output_tokens": 10,
                "cache_creation": { "ephemeral_5m_input_tokens": 200 }
            },
            "content": [{"type": "text", "text": "ok"}]
        }
    })
    .to_string();
    let a2 = serde_json::json!({
        "type": "assistant",
        "message": {
            "id": "m2",
            "model": "claude-sonnet-4-6",
            "usage": {
                "input_tokens": 50,
                "cache_read_input_tokens": 5200,
                "cache_creation_input_tokens": 100,
                "output_tokens": 5,
                "cache_creation": { "ephemeral_1h_input_tokens": 100 }
            },
            "content": [{"type": "text", "text": "done"}]
        }
    })
    .to_string();
    let notes = run(Style::Claude, &[&init, &rl, &a1, &a2]).1;
    assert!(notes.contains(&Note::InitMeta {
        tools: Some(3),
        mcp: Some(1),
        plugins: Some(2)
    }));
    assert!(notes.contains(&Note::Overage {
        using_overage: Some(true),
        status: Some("allowed_overage".into())
    }));
    // what an event leaves out stays unknown, and an empty list is a real zero
    let sparse = r#"{"type":"system","subtype":"init","session_id":"s2","tools":[]}"#;
    let allowed = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","overageStatus":"allowed"}}"#;
    let quiet = run(Style::Claude, &[sparse, allowed]).1;
    assert!(quiet.contains(&Note::InitMeta {
        tools: Some(0),
        mcp: None,
        plugins: None
    }));
    assert!(quiet.contains(&Note::Overage {
        using_overage: None,
        status: Some("allowed".into())
    }));
    let ttl_notes: Vec<_> = notes
        .iter()
        .filter(|n| matches!(n, Note::OpeningCacheTtl { .. }))
        .collect();
    assert_eq!(ttl_notes.len(), 1);
    assert_eq!(
        ttl_notes[0],
        &Note::OpeningCacheTtl {
            ephemeral_5m: Some(200),
            ephemeral_1h: None
        }
    );
}
