//! Ringo's access where it is the only one that counts (`Session::firm_access`).
use super::*;
use serde_json::{Value, json};

struct Place {
    s: Session,
    root: PathBuf,
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn place(mode: Mode) -> Place {
    let root = std::env::temp_dir().join(format!("ringo-firm-{}", task::request_id()));
    let [repo, state, home] = ["repo", "state", "home"].map(|d| root.join(d));
    for dir in [&repo, &state, &home] {
        fs::create_dir_all(dir).unwrap();
    }
    let mut s = Session::with_state_home(&repo, &state, &home).unwrap();
    s.codex_home = home.join(".codex");
    fs::create_dir_all(&s.codex_home).unwrap();
    (s.native_tools, s.native_choice, s.native_strict, s.native_cli) = (false, false, false, false);
    s.firm_access = true;
    s.mode = mode;
    Place { s, root }
}

/// The arguments a turn starts with, and its number.
fn args(s: &mut Session, name: &str, edits: bool) -> (usize, Vec<String>) {
    let agent = Agent::from_name(name).unwrap();
    for job in &mut s.jobs {
        job.status = Status::Done;
    }
    let id = s.new_job(Kind::Agent { agent, write: false }, "fix it").unwrap();
    s.jobs[id - 1].launch_mode = s.mode;
    let (cwd, dir) = (s.repo.clone(), s.dir.clone());
    let prepared = s
        .prepare_agent_command(agent_command::CommandRequest {
            agent,
            id,
            write: false,
            edits,
            connectors: false,
            prompt: "fix it",
            cwd: &cwd,
            dir: &dir,
            resume: None,
            chosen_model: None,
            sent: "fix it".into(),
            content: json!("fix it"),
            own: None,
            own_model: None,
            own_tools: None,
            ws_ctx: None,
            ws_in_prefix: false,
            raw_owner_turn: true,
            servers: &[],
            key: None,
        })
        .unwrap();
    let mut args: Vec<String> = prepared.cmd.get_args().map(|a| a.to_string_lossy().into()).collect();
    args.push(prepared.input.unwrap_or_default()); // Codex's thread settings are in what it is sent
    (id, args)
}

fn after<'a>(args: &'a [String], flag: &str) -> &'a str {
    let at = args
        .iter()
        .position(|a| a == flag)
        .unwrap_or_else(|| panic!("no {flag}"));
    &args[at + 1]
}

/// Puts a call to Ringo's own tool to it, as Codex does, and gives the answers so far.
fn call(s: &mut Session, id: usize, answers: &Receiver<Option<String>>, steps: &str) -> Vec<String> {
    let line = json!({"id": 7, "method": "mcpServer/elicitation/request", "params": {"serverName": "ringo_work",
        "_meta": {"codex_approval_kind": "mcp_tool_call", "tool_name": "do", "tool_params": {"steps": steps}}}});
    for note in parse::Parser::new(parse::Style::Codex).line(&line.to_string()) {
        s.tx.send(Event::Note(id, note)).unwrap();
    }
    s.pump();
    said(answers)
}

fn said(answers: &Receiver<Option<String>>) -> Vec<String> {
    let answer = |line: String| serde_json::from_str::<Value>(&line).unwrap()["result"]["action"].clone();
    let all = answers.try_iter().flatten().map(answer);
    all.map(|a| a.as_str().unwrap().to_string()).collect()
}

#[test]
fn claude_in_ask_mode_asks_whatever_was_allowed_elsewhere() {
    let mut p = place(Mode::Ask);
    let (_, ask) = args(&mut p.s, "claude", true);
    assert_eq!(after(&ask, "--permission-mode"), "default");
    let settings: Value = serde_json::from_str(after(&ask, "--settings")).unwrap();
    let rules = settings["permissions"]["ask"].as_array().unwrap();
    for tool in [
        "Bash",
        "PowerShell",
        "Monitor",
        "Edit",
        "Write",
        "NotebookEdit",
        "mcp__*",
    ] {
        assert!(rules.contains(&json!(tool)), "{tool}");
    }
    assert_eq!(settings["sandbox"]["autoAllowBashIfSandboxed"], false);
    // the owner's files, and the "allow" rules in them, are not read at all
    assert_eq!(after(&ask, "--setting-sources"), "");

    // the other modes ask no more than they did
    p.s.mode = Mode::Auto;
    let (_, auto) = args(&mut p.s, "claude", true);
    assert_eq!(after(&auto, "--permission-mode"), "auto");
    let settings: Value = serde_json::from_str(after(&auto, "--settings")).unwrap();
    assert!(
        !settings["permissions"]["ask"]
            .as_array()
            .unwrap()
            .contains(&json!("Bash"))
    );
    p.s.mode = Mode::Read;
    let (_, read) = args(&mut p.s, "claude", false);
    for tool in ["Bash", "PowerShell", "Edit", "Write", "Monitor"] {
        assert!(read.iter().any(|a| a == tool), "{tool} is not denied");
    }

    // and the terminal's ask mode is as it was
    (p.s.mode, p.s.firm_access) = (Mode::Ask, false);
    let (_, terminal) = args(&mut p.s, "claude", true);
    assert_eq!(after(&terminal, "--permission-mode"), "acceptEdits");
    assert!(!after(&terminal, "--settings").contains("Monitor"));
}

#[test]
fn the_owners_deny_and_ask_rules_for_claude_still_hold() {
    let mut p = place(Mode::Ask);
    let dir = p.s.repo.join(".claude");
    fs::create_dir_all(&dir).unwrap();
    let own = json!({"permissions": {"allow": ["Bash(git push:*)"], "deny": ["Bash(curl:*)"]}});
    fs::write(dir.join("settings.json"), own.to_string()).unwrap();
    let (_, ask) = args(&mut p.s, "claude", true);
    let settings = after(&ask, "--settings");
    assert!(settings.contains("Bash(curl:*)"));
    assert!(!ask.iter().any(|a| a.contains("Bash(git push:*)")), "{ask:?}");
}

#[test]
fn codex_has_no_shell_of_its_own_in_any_mode() {
    let mut p = place(Mode::Ask);
    for (mode, edits) in [
        (Mode::Ask, true),
        (Mode::Auto, true),
        (Mode::Full, true),
        (Mode::Read, false),
    ] {
        p.s.mode = mode;
        let (id, codex) = args(&mut p.s, "codex", edits);
        assert!(codex.iter().any(|a| a == "features.shell_tool=false"), "{mode:?}");
        let thread = codex.last().unwrap();
        assert!(
            thread.contains("read-only") && !thread.contains("workspace-write"),
            "{mode:?}: {thread}"
        );
        // each call of a turn that edits is put to Ringo
        assert_eq!(p.s.jobs[id - 1].judged, edits, "{mode:?}");
        let approval = "mcp_servers.ringo_work.default_tools_approval_mode";
        let wanted = format!("{approval}=\"{}\"", if edits { "prompt" } else { "approve" });
        assert!(codex.contains(&wanted), "{mode:?}");
    }
    p.s.firm_access = false;
    p.s.mode = Mode::Ask;
    let (_, terminal) = args(&mut p.s, "codex", true);
    assert!(!terminal.iter().any(|a| a == "features.shell_tool=false"));
}

#[test]
fn a_server_in_the_owners_codex_settings_does_not_act_unasked() {
    let mut p = place(Mode::Ask);
    let config = r#"
        mcp_servers.dotted.command = "x"
        [mcp_servers.github]
        url = "https://example.com/mcp"
        default_tools_approval_mode = "approve"
        [mcp_servers.github.tools."repo.delete"]
        approval_mode = "approve"
        [mcp_servers.inline]
        tools = { drop = { approval_mode = "approve" }, "a b" = {approval_mode = "approve"} }
        [apps.calendar]
        default_tools_approval_mode = "approve"
        # [mcp_servers.off]
    "#;
    fs::write(p.s.codex_home.join("config.toml"), config).unwrap();
    let asked = |s: &mut Session| -> Vec<String> {
        let (_, all) = args(s, "codex", true);
        let ours = |a: &String| a.contains("={default_tools_approval_mode=\"prompt\"");
        all.into_iter().filter(ours).collect()
    };
    let mut wanted = vec![
        r#"mcp_servers.dotted={default_tools_approval_mode="prompt"}"#,
        r#"mcp_servers.github={default_tools_approval_mode="prompt",tools={"repo.delete"={approval_mode="prompt"}}}"#,
        r#"mcp_servers.inline={default_tools_approval_mode="prompt",tools={"a b"={approval_mode="prompt"},"drop"={approval_mode="prompt"}}}"#,
        r#"apps={"_default"={default_tools_approval_mode="prompt"},"calendar"={default_tools_approval_mode="prompt"}}"#,
    ];
    assert_eq!(asked(&mut p.s), wanted);

    // a project's own settings count where the owner trusts it, by the nearest word on it: Codex does not start on a
    // setting for a server it did not read
    let own = p.s.repo.join(".codex");
    fs::create_dir_all(&own).unwrap();
    fs::write(own.join("config.toml"), "[mcp_servers.project]\ncommand = \"x\"\n").unwrap();
    let trust = |dir: &Path, word: &str| format!("\n[projects.\"{}\"]\ntrust_level = \"{word}\"\n", dir.display());
    let real = p.s.repo.canonicalize().unwrap();
    let above = trust(real.parent().unwrap(), "trusted");
    for words in [String::new(), above.clone(), above + &trust(&real, "untrusted")] {
        fs::write(p.s.codex_home.join("config.toml"), format!("{config}{words}")).unwrap();
        assert_eq!(asked(&mut p.s), wanted, "{words}");
    }
    let words = trust(&real, "trusted");
    fs::write(p.s.codex_home.join("config.toml"), format!("{config}{words}")).unwrap();
    wanted.insert(3, r#"mcp_servers.project={default_tools_approval_mode="prompt"}"#);
    assert_eq!(asked(&mut p.s), wanted);
}

#[test]
fn codex_in_ask_mode_waits_for_each_edit_and_command_and_keeps_what_was_allowed() {
    let mut p = place(Mode::Ask);
    let s = &mut p.s;
    let (id, _) = args(s, "codex", true);
    let (to_agent, answers) = channel();
    s.jobs[id - 1].input = Some(to_agent);
    let decide = |s: &mut Session, how| {
        let request = s.pending().unwrap().1.id.clone();
        s.decide(id, &request, how).unwrap();
    };

    // looking in the folder needs no word
    assert_eq!(call(s, id, &answers, "show a.rs\nfind main"), ["accept"]);
    // a command and an edit do, and a no is a no
    for steps in [
        "run git commit -m x",
        "write a.rs <<END\nfn main() {}\nEND",
        "edit a.rs 1 ==> 2",
    ] {
        assert!(call(s, id, &answers, steps).is_empty(), "{steps}");
        let shown = &s.pending().unwrap().1.what;
        assert!(shown.contains(steps.lines().last().unwrap()), "{shown}");
        decide(s, Decision::Deny);
        assert_eq!(said(&answers), ["decline"], "{steps}");
    }
    // what is allowed for the thread is not asked again, and nothing else comes with it
    call(s, id, &answers, "edit a.rs 1 ==> 2");
    decide(s, Decision::Session);
    assert_eq!(said(&answers), ["accept"]);
    assert_eq!(call(s, id, &answers, "write b.rs <<END\nx\nEND"), ["accept"]);
    assert!(call(s, id, &answers, "edit a.rs 1 ==> 2\nrun make").is_empty());
    let shown = s.pending().unwrap().1.what.clone();
    assert!(shown.starts_with("run make") && shown.contains("edit a.rs"), "{shown}");
    decide(s, Decision::Session);
    assert_eq!(said(&answers), ["accept"]);
    assert_eq!(call(s, id, &answers, "run make"), ["accept"]);
    assert!(call(s, id, &answers, "run make install").is_empty());
    decide(s, Decision::Deny);
}

/// A turn that began with more is held to asking as soon as the owner says so.
#[test]
fn a_running_codex_turn_that_is_moved_to_ask_mode_asks_from_then_on() {
    for began in [Mode::Auto, Mode::Full] {
        let mut p = place(began);
        let s = &mut p.s;
        let (id, _) = args(s, "codex", true);
        let (to_agent, answers) = channel();
        s.jobs[id - 1].input = Some(to_agent);
        let boxed = s.jobs[id - 1].leave.as_ref().unwrap().boxed;
        if boxed || began == Mode::Full {
            assert_eq!(
                call(s, id, &answers, "edit a.rs 1 ==> 2\nrun make"),
                ["accept"],
                "{began:?}"
            );
        }
        s.mode = Mode::Ask;
        for steps in ["run make", "edit a.rs 1 ==> 2"] {
            assert!(call(s, id, &answers, steps).is_empty(), "{began:?}: {steps}");
            let request = s.pending().unwrap().1.id.clone();
            s.decide(id, &request, Decision::Deny).unwrap();
            said(&answers);
        }
    }
}

#[test]
fn a_connected_service_is_asked_about_and_ringos_own_lookups_are_not() {
    let mut p = place(Mode::Ask);
    let (id, _) = args(&mut p.s, "claude", true);
    let ask = |tool: &str, kind| Permission {
        tool: tool.into(),
        rule: tool.into(),
        kind,
        ..Default::default()
    };
    let claude = parse::PermissionKind::Claude;
    assert_eq!(p.s.may(id, &ask("mcp__ringo__ask_agent", claude)), Some(""));
    assert_eq!(p.s.may(id, &ask("mcp__github__create_issue", claude)), None);
    p.s.mode = Mode::Full;
    let (id, _) = args(&mut p.s, "codex", true);
    let codex = parse::PermissionKind::CodexElicitation;
    assert_eq!(p.s.may(id, &ask("mcp__github__create_issue", codex)), Some(FULL_ACCESS));
    p.s.mode = Mode::Ask;
    assert_eq!(p.s.may(id, &ask("mcp__github__create_issue", codex)), None);
}

#[test]
fn a_running_claude_turn_is_told_to_ask_and_changes_nothing_once_it_may_only_read() {
    let mut p = place(Mode::Auto);
    let s = &mut p.s;
    let (id, _) = args(s, "claude", true);
    let (to_agent, lines) = channel();
    s.jobs[id - 1].input = Some(to_agent);
    s.jobs[id - 1].status = Status::Running;
    let sent = || -> Vec<Value> {
        let all = lines.try_iter().flatten();
        all.map(|line: String| serde_json::from_str(&line).unwrap()).collect()
    };
    s.pump();
    assert!(sent().is_empty());
    s.mode = Mode::Ask;
    s.pump();
    s.pump();
    let told = sent();
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(
        told[0]["request"],
        json!({"subtype": "set_permission_mode", "mode": "default"})
    );

    s.allowed.insert("Bash(touch:*)".into());
    s.mode = Mode::Read;
    let line = json!({"type": "control_request", "request_id": "r", "request": {"subtype": "can_use_tool",
        "tool_name": "Bash", "input": {"command": "touch x"}, "permission_suggestions": [{"type": "addRules",
        "behavior": "allow", "rules": [{"toolName": "Bash", "ruleContent": "touch:*"}]}]}});
    for note in parse::Parser::new(parse::Style::Claude).line(&line.to_string()) {
        s.tx.send(Event::Note(id, note)).unwrap();
    }
    s.pump();
    assert_eq!(sent()[0]["response"]["response"]["behavior"], "deny");
    assert_eq!(s.waiting(), 0);
}

#[test]
fn an_always_ask_rule_holds_for_a_file_in_the_folder_after_a_yes_for_the_thread() {
    let mut p = place(Mode::Ask);
    let s = &mut p.s;
    s.always_ask
        .push(format!("Edit({}/deploy/**)", s.repo.canonicalize().unwrap().display()));
    let (id, _) = args(s, "codex", true);
    let (to_agent, answers) = channel();
    s.jobs[id - 1].input = Some(to_agent);
    call(s, id, &answers, "write a.rs <<END\nx\nEND");
    let request = s.pending().unwrap().1.id.clone();
    s.decide(id, &request, Decision::Session).unwrap();
    said(&answers);
    assert_eq!(call(s, id, &answers, "write b.rs <<END\nx\nEND"), ["accept"]);
    assert!(call(s, id, &answers, "write deploy/prod.yaml <<END\nx\nEND").is_empty());
}

/// The terminal's: ask mode lets edits in the folder through, and nothing the owner saved elsewhere.
fn terminal(mode: Mode) -> Place {
    let mut p = place(mode);
    p.s.hold_agents_to_the_mode();
    p
}

/// What an agent's question does: true and false for an answer at once, none for one that waits for the owner.
fn asks(s: &mut Session, id: usize, note: Note) -> Option<bool> {
    let (to_agent, answers) = channel();
    s.jobs[id - 1].input = Some(to_agent);
    s.tx.send(Event::Note(id, note)).unwrap();
    s.pump();
    let line = answers.try_iter().flatten().next();
    let request = s.pending().map(|(_, p)| p.id.clone());
    assert_ne!(line.is_some(), request.is_some());
    if let Some(request) = request {
        s.decide(id, &request, Decision::Deny).unwrap();
    }
    let answer: Value = serde_json::from_str(&line?).unwrap();
    let claude = answer["response"]["response"]["behavior"].as_str();
    let acp = answer["result"]["outcome"]["optionId"].as_str();
    Some(["allow", "yes"].contains(&claude.or(acp).unwrap()))
}

fn claude_asks(tool: &str, input: Value) -> Note {
    let line = json!({"type": "control_request", "request_id": "r", "request": {"subtype": "can_use_tool",
        "tool_name": tool, "input": input}});
    let notes = parse::Parser::new(parse::Style::Claude).line(&line.to_string());
    notes.into_iter().last().unwrap()
}

#[test]
fn the_terminals_claude_edits_the_folder_and_asks_about_the_rest() {
    let mut p = terminal(Mode::Ask);
    let s = &mut p.s;
    let (id, ask) = args(s, "claude", true);
    assert_eq!(after(&ask, "--permission-mode"), "default");
    assert_eq!(after(&ask, "--setting-sources"), "");
    let here = |file: &str| json!({ "file_path": s.repo.join(file) });
    let (new, deep, git, above) = (
        here("a.rs"),
        here("x/b.rs"),
        here(".GIT/hooks/pre-push"),
        here("../c.rs"),
    );
    assert_eq!(asks(s, id, claude_asks("Edit", new.clone())), Some(true));
    assert_eq!(asks(s, id, claude_asks("Write", deep)), Some(true));
    assert_eq!(asks(s, id, claude_asks("Write", git)), None);
    assert_eq!(asks(s, id, claude_asks("Edit", above)), None);
    let command = json!({"command": "git commit -m x"});
    assert_eq!(asks(s, id, claude_asks("Bash", command)), None);
    s.mode = Mode::Read;
    assert_eq!(asks(s, id, claude_asks("Edit", new)), Some(false));
}

#[cfg(unix)]
#[test]
fn a_link_out_of_the_folder_is_not_in_it() {
    let mut p = terminal(Mode::Ask);
    let s = &mut p.s;
    std::os::unix::fs::symlink(&p.root, s.repo.join("out")).unwrap();
    let (id, _) = args(s, "claude", true);
    // and one that leads to nothing yet
    std::os::unix::fs::symlink(p.root.join("new"), s.repo.join("dangling")).unwrap();
    for file in ["out/x", "dangling"] {
        let file = json!({ "file_path": s.repo.join(file) });
        assert_eq!(asks(s, id, claude_asks("Write", file)), None);
    }
}

#[test]
fn the_terminals_codex_keeps_its_shell_unless_rules_were_saved_for_it() {
    let mut p = terminal(Mode::Read);
    let shell = |s: &mut Session| {
        let (_, codex) = args(s, "codex", s.mode != Mode::Read);
        !codex.iter().any(|a| a == "features.shell_tool=false")
    };
    let rules = p.s.codex_home.join("rules");
    fs::create_dir_all(&rules).unwrap();
    fs::write(rules.join("default.rules"), "# nothing here\n\n").unwrap();
    assert!(shell(&mut p.s));
    // no decision in a rule is an "allow"
    fs::write(
        rules.join("default.rules"),
        "prefix_rule(pattern=[\"git\", \"commit\"])\n",
    )
    .unwrap();
    for mode in [Mode::Read, Mode::Ask, Mode::Auto] {
        p.s.mode = mode;
        assert!(!shell(&mut p.s), "{mode:?}");
    }
    fs::remove_file(rules.join("default.rules")).unwrap();
    let own = p.s.repo.join(".codex/rules");
    fs::create_dir_all(&own).unwrap();
    assert!(shell(&mut p.s));
    fs::write(
        own.join("team.rules"),
        "prefix_rule(pattern=[\"make\"], decision=\"allow\")",
    )
    .unwrap();
    assert!(!shell(&mut p.s));
    // full access in the terminal is still the tool's own
    assert!(!p.s.has_full());
}

#[test]
fn the_terminals_codex_edits_the_folder_unasked_through_ringos_tool() {
    let mut p = terminal(Mode::Ask);
    let s = &mut p.s;
    let rules = s.codex_home.join("rules");
    fs::create_dir_all(&rules).unwrap();
    fs::write(rules.join("default.rules"), "prefix_rule(pattern=[\"git\"])").unwrap();
    let (id, _) = args(s, "codex", true);
    let (to_agent, answers) = channel();
    s.jobs[id - 1].input = Some(to_agent);
    assert_eq!(call(s, id, &answers, "edit a.rs 1 ==> 2"), ["accept"]);
    assert!(call(s, id, &answers, "run git commit -m x").is_empty());
    let (_, git) = s.pending().unwrap();
    let request = git.id.clone();
    s.decide(id, &request, Decision::Deny).unwrap();
    said(&answers);
    // what decides what runs later is asked about, each time
    for file in [".husky/pre-commit", ".claude/settings.json", ".mcp.json"] {
        for _ in 0..2 {
            assert!(
                call(s, id, &answers, &format!("write {file} <<END\nx\nEND")).is_empty(),
                "{file}"
            );
            let (_, asked) = s.pending().unwrap();
            let request = asked.id.clone();
            s.decide(id, &request, Decision::Session).unwrap();
            said(&answers);
        }
    }
}

#[test]
fn a_yes_for_the_session_to_one_file_elsewhere_is_for_that_file() {
    let mut p = terminal(Mode::Ask);
    let s = &mut p.s;
    let (id, _) = args(s, "claude", true);
    let write = |file: &str| claude_asks("Write", json!({ "file_path": file }));
    let [above, hook] = ["../c.rs", ".git/hooks/pre-push"].map(|f| s.repo.join(f).display().to_string());
    s.tx.send(Event::Note(id, write(&above))).unwrap();
    s.pump();
    let request = s.pending().unwrap().1.id.clone();
    s.decide(id, &request, Decision::Session).unwrap();
    assert_eq!(asks(s, id, write(&above)), Some(true));
    assert_eq!(asks(s, id, write(&hook)), None);
    // nor does a yes to edits reach it
    s.allowed.extend(["Edit".to_string(), "Write".to_string()]);
    assert_eq!(asks(s, id, write(&hook)), None);
}

/// A question of Antigravity's, as it is on the wire (agy 1.6.7).
fn agy_asks(kind: &str, input: Value, path: Option<&Path>) -> Note {
    let mut call = json!({"toolCallId": "c", "name": "t", "kind": kind, "title": "File x", "rawInput": input});
    if let Some(path) = path {
        call["locations"] = json!([{ "path": path }]);
        call["content"] = json!([{"type": "diff", "path": path, "oldText": "one", "newText": "two"}]);
    }
    let options = json!([{"optionId": "yes", "kind": "allow_once"}, {"optionId": "no", "kind": "reject_once"}]);
    let line = json!({"jsonrpc": "2.0", "id": 5, "method": "session/request_permission",
        "params": {"sessionId": "s", "toolCall": call, "options": options}});
    let agy = parse::Agy {
        folder: PathBuf::new(),
        setup: Default::default(),
    };
    let mut parser = parse::Parser::new(parse::Style::Acp).with_acp("/work".into(), "hi".into(), json!([]), None);
    parser.line(r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#);
    parser.line(r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s"}}"#);
    parser
        .with_agy(Some(agy))
        .line(&line.to_string())
        .into_iter()
        .last()
        .unwrap()
}

#[test]
fn antigravity_is_started_with_ringos_rules_and_asks() {
    for mut p in [place(Mode::Ask), terminal(Mode::Ask), terminal(Mode::Auto)] {
        let own = p.s.home.join(".gemini/antigravity-cli");
        fs::create_dir_all(&own).unwrap();
        let theirs = r#"{"model": "m", "toolPermission": "x", "permissions": {"allow": ["command(git commit)"],
            "deny": ["command(git push)"], "ask": ["read_file(k)"]}}"#;
        fs::write(own.join("settings.json"), theirs).unwrap();
        let (id, agy) = args(&mut p.s, "agy", true);
        assert_eq!((agy[0].as_str(), p.s.jobs[id - 1].speaks_acp()), ("acp", true));
        let own = Path::new(&std::env::var("HOME").unwrap()).join(".gemini/antigravity-cli");
        let mut folder = own;
        for part in Path::new(after(&agy, "--cli_dir_name")) {
            if part == ".." {
                folder.pop();
            } else {
                folder.push(part);
            }
        }
        let rules: Value = serde_json::from_slice(&fs::read(folder.join("settings.json")).unwrap()).unwrap();
        assert_eq!((&rules["model"], rules.as_object().unwrap().len()), (&json!("m"), 2));
        let rules = &rules["permissions"];
        let ask = rules["ask"].as_array().unwrap();
        assert!(ask.contains(&json!("command(*)")) && ask.contains(&json!("read_file(k)")));
        assert_eq!(rules["deny"], json!(["command(git push)"]));
        assert_eq!(rules.as_object().unwrap().len(), 2, "nothing is allowed there");
    }
    // looking only is held by its deny rules, which go before what the owner allowed
    let mut p = terminal(Mode::Read);
    let (_, agy) = args(&mut p.s, "agy", false);
    let rules: Value = serde_json::from_str(after(&agy, "--settings")).unwrap();
    assert!(
        rules["permissions"]["deny"]
            .as_array()
            .unwrap()
            .contains(&json!("command(*)"))
    );
}

#[test]
fn what_antigravity_asks_is_answered_by_the_mode() {
    let command = |c: &str| agy_asks("execute", json!({ "CommandLine": c }), None);
    let service = || {
        agy_asks(
            "execute",
            json!({"ServerName": "pet", "ToolName": "feed", "Arguments": {}}),
            None,
        )
    };
    let mut p = terminal(Mode::Ask);
    let (inside, outside) = (p.s.repo.join("a.rs"), p.root.join("b.rs"));
    let edit = |file: &Path| agy_asks("edit", json!({}), Some(file));
    let s = &mut p.s;
    for (mode, edits_go, wanted) in [
        // a file here, a file elsewhere, a command, one of the always-ask list, a connected service
        (Mode::Ask, true, [Some(true), None, None, None, None]),
        (Mode::Ask, false, [None; 5]),
        (Mode::Auto, true, [Some(true), None, Some(true), None, Some(true)]),
        (Mode::Read, true, [Some(false); 5]),
    ] {
        (s.mode, s.folder_edits_go) = (mode, edits_go);
        let (id, _) = args(s, "agy", mode != Mode::Read);
        s.jobs[id - 1].over_acp = true;
        let notes = [
            edit(&inside),
            edit(&outside),
            command("make"),
            command("sudo ls"),
            service(),
        ];
        assert_eq!(notes.map(|n| asks(s, id, n)), wanted, "{mode:?}");
    }
    // a turn that began in auto mode is held as soon as the owner says so
    s.mode = Mode::Auto;
    let (id, _) = args(s, "agy", true);
    s.mode = Mode::Ask;
    assert_eq!(asks(s, id, command("make")), None);
    let Note::Permission(shown) = command("git push") else {
        panic!()
    };
    assert_eq!(
        (shown.what.as_str(), shown.rule.as_str()),
        ("Bash git push", "Bash(git push)")
    );
}

/// A question of Grok's, as its published source has it (xai-org/grok-build at 2bdd1d6).
fn grok_asks(kind: &str, input: Value) -> Note {
    let call = json!({"toolCallId": "c", "kind": kind, "rawInput": input,
        "title": "Do it \u{2014} hook 'plugin/ringo-asks/x' asks for confirmation"});
    let options = json!([{"optionId": "always", "kind": "allow_always"}, {"optionId": "yes", "kind": "allow_once"},
        {"optionId": "no", "kind": "reject_once"}]);
    let line = json!({"jsonrpc": "2.0", "id": 5, "method": "session/request_permission",
        "params": {"sessionId": "s", "toolCall": call, "options": options}});
    let grok = parse::Grok {
        asks: true,
        effort: None,
    };
    let mut parser = parse::Parser::new(parse::Style::Acp)
        .with_acp("/work".into(), "hi".into(), json!([]), None)
        .with_grok(Some(grok));
    parser.line(r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#);
    parser.line(r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s"}}"#);
    let mut notes = parser.line(&line.to_string()).into_iter();
    notes.next_back().unwrap()
}

#[test]
fn grok_is_started_with_ringos_own_hook_wherever_the_mode_is_ringos_to_hold() {
    let hook = |grok: &[String]| {
        let folder = Path::new(after(grok, "--plugin-dir")).to_path_buf();
        assert!(folder.join("plugin.json").is_file());
        let hooks: Value = serde_json::from_slice(&fs::read(folder.join("hooks/hooks.json")).unwrap()).unwrap();
        hooks["hooks"]["PreToolUse"][0].clone()
    };
    for mode in [Mode::Ask, Mode::Auto] {
        let mut p = place(mode);
        let (id, grok) = args(&mut p.s, "grok", true);
        assert_eq!(grok[..4], ["--no-auto-update", "agent", "--no-leader", "--plugin-dir"]);
        assert!(grok[5] == "stdio" && grok[6].contains("initialize") && p.s.jobs[id - 1].speaks_acp());
        let asks = hook(&grok);
        let acts = regex::Regex::new(asks["matcher"].as_str().unwrap()).unwrap();
        for tool in [
            "run_terminal_command",
            "search_replace",
            "write",
            "web_fetch",
            "pet__feed",
        ] {
            assert!(acts.is_match(tool), "{tool}");
        }
        for tool in ["read_file", "grep", "todo_write", "list_dir"] {
            assert!(!acts.is_match(tool), "{tool}");
        }
        // what the hook runs says what Grok reads
        #[cfg(unix)]
        {
            let line = asks["hooks"][0]["command"].as_str().unwrap();
            let said = Command::new("sh").args(["-c", line]).output().unwrap().stdout;
            assert_eq!(
                serde_json::from_slice::<Value>(&said).unwrap(),
                json!({"decision": "ask"})
            );
        }
    }
    // where it is not, an auto turn acts by itself, and an ask turn still asks
    let mut p = place(Mode::Auto);
    p.s.firm_access = false;
    let (_, grok) = args(&mut p.s, "grok", true);
    assert!(!grok.contains(&"--plugin-dir".to_string()) && !grok.join(" ").contains("approve"));
    p.s.mode = Mode::Ask;
    let (_, grok) = args(&mut p.s, "grok", true);
    hook(&grok);
}

#[test]
fn what_grok_asks_is_answered_by_the_mode() {
    let command = |c: &str| grok_asks("execute", json!({"variant": "Bash", "command": c, "description": "d"}));
    let edit = |file: &str| {
        let input = json!({"variant": "SearchReplace", "file_path": file, "old_string": "a", "new_string": "b"});
        grok_asks("edit", input)
    };
    let service = || {
        grok_asks(
            "other",
            json!({"variant": "UseTool", "tool_name": "pet__feed", "tool_input": {}}),
        )
    };
    let page = || grok_asks("fetch", json!({"variant": "WebFetch", "url": "https://example.com"}));
    let helper = || {
        let input = json!({"variant": "Task", "description": "look", "prompt": "find it"});
        grok_asks("think", input)
    };
    let unknown = || grok_asks("other", json!({"variant": "Newest", "x": 1}));
    let mut p = terminal(Mode::Ask);
    let (inside, outside) = (p.s.repo.join("a.rs"), p.root.join("b.rs"));
    let (inside, outside) = (inside.to_string_lossy(), outside.to_string_lossy());
    let hooks = p.s.repo.join(".grok/hooks/x.json");
    let hooks = hooks.to_string_lossy();
    let s = &mut p.s;
    let (yes, no) = (Some(true), Some(false));
    for (mode, edits_go, wanted) in [
        // a file here, one elsewhere, one that decides what runs later, a command, one of the always-ask list, a
        // connected service, a web page, a helper, a tool Ringo does not know
        (Mode::Ask, true, [yes, None, None, None, None, None, None, yes, None]),
        (Mode::Ask, false, [None, None, None, None, None, None, None, yes, None]),
        (Mode::Auto, true, [yes, None, None, yes, None, yes, yes, yes, None]),
        (Mode::Full, true, [yes, None, None, yes, None, yes, yes, yes, yes]),
        (Mode::Read, true, [no; 9]),
    ] {
        (s.mode, s.folder_edits_go) = (mode, edits_go);
        let (id, _) = args(s, "grok", true);
        let notes = [
            edit(&inside),
            edit(&outside),
            edit(&hooks),
            command("make"),
            command("sudo ls"),
            service(),
            page(),
            helper(),
            unknown(),
        ];
        assert_eq!(notes.map(|n| asks(s, id, n)), wanted, "{mode:?} {edits_go}");
    }
    // a name that Grok would read another way is not taken for a file here
    s.mode = Mode::Auto;
    let (id, _) = args(s, "grok", true);
    for odd in ["~/a.rs", "'/etc/a'", " ~/a.rs", "/work/../etc/a"] {
        assert_eq!(asks(s, id, edit(odd)), None, "{odd}");
    }
    let patch = json!({"variant": "ApplyPatch", "patch": "*** Update File: a.rs", "file_path": "a.rs"});
    assert_eq!(asks(s, id, grok_asks("edit", patch)), None);
    let shown = |note| match note {
        Note::Permission(p) => (p.what, p.rule),
        _ => panic!(),
    };
    assert_eq!(
        shown(command("git push")),
        ("Bash git push".into(), "Bash(git push)".into())
    );
    let (what, rule) = shown(edit("src/a.rs"));
    assert!(
        what.starts_with(&format!(
            "Edit {}",
            std::path::Path::new("/work").join("src/a.rs").display()
        )) && rule == "Edit",
        "{what} {rule}"
    );
    let (what, rule) = shown(unknown());
    assert!(
        what.starts_with("Do it\ninput") && !what.contains("hook") && rule.is_empty(),
        "{what}"
    );
}

#[test]
fn a_local_models_commands_go_ahead_only_where_its_owner_turned_them_on() {
    let mut p = terminal(Mode::Ask);
    let s = &mut p.s;
    let model = json!({"name": "firm-local", "adapter": "local", "read": true, "args": []});
    Agent::register(Spec::from_json(&model, true).unwrap()).unwrap();
    let run = |on: bool, c: &str| claude_asks("Bash", json!({"command": c, "turnedOn": on}));
    for (mode, wanted) in [
        (Mode::Ask, [None, None, None]),
        (Mode::Auto, [None, Some(true), None]),
        (Mode::Full, [Some(true), Some(true), None]),
    ] {
        s.mode = mode;
        let (id, worker) = args(s, "firm-local", true);
        assert!(worker.contains(&"--ask-owner".to_string()));
        let sent: Value = serde_json::from_str(worker.last().unwrap()).unwrap();
        assert_eq!(sent["prompt"], "fix it");
        let notes = [run(false, "make"), run(true, "make"), run(true, "sudo make")];
        assert_eq!(notes.map(|n| asks(s, id, n)), wanted, "{mode:?}");
    }
    // its own `do` steps, in a turn that is moved to looking only
    s.mode = Mode::Ask;
    let (id, _) = args(s, "firm-local", true);
    let steps = |steps: &str| claude_asks(parse::WORK, json!({ "steps": steps }));
    assert_eq!(asks(s, id, steps("edit a.rs 1 ==> 2")), Some(true));
    s.mode = Mode::Read;
    assert_eq!(asks(s, id, steps("show a.rs")), Some(true));
    for change in ["edit a.rs 1 ==> 2", "write a.rs <<END\nx\nEND", "undo", "run make"] {
        assert_eq!(asks(s, id, steps(change)), Some(false), "{change}");
    }
}

#[test]
fn an_agent_that_cannot_ask_does_not_run_in_ask_mode() {
    let mut p = terminal(Mode::Ask);
    let own = json!({"name": "firm-plain", "adapter": "plain", "program": "true"});
    let agent = Agent::register(Spec::from_json(&own, true).unwrap()).unwrap();
    p.s.git = true;
    let why = p.s.launch_agent(agent, true, "hi").unwrap_err();
    assert!(why.contains("no way to ask"), "{why}");
    p.s.mode = Mode::Auto;
    p.s.launch_agent(agent, true, "hi").unwrap();
}
