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
    for tool in ["Bash", "Monitor", "Edit", "Write", "NotebookEdit", "mcp__*"] {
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
    for tool in ["Bash", "Edit", "Write", "Monitor"] {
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
        [mcp_servers."node_repl".tools.js]
        approval_mode = "approve"
        # [mcp_servers.off]
    "#;
    fs::write(p.s.codex_home.join("config.toml"), config).unwrap();
    // a project's own settings count only where the owner trusts it, and Codex refuses a server it knows nothing else of
    let own = p.s.repo.join(".codex");
    fs::create_dir_all(&own).unwrap();
    fs::write(own.join("config.toml"), "[mcp_servers.project]\ncommand = \"x\"\n").unwrap();
    let asked = |s: &mut Session| -> Vec<String> {
        let (_, all) = args(s, "codex", true);
        all.into_iter()
            .filter(|a| a.starts_with("mcp_servers.") && a.ends_with("=\"prompt\"") && !a.contains("ringo_work"))
            .map(|a| {
                a.trim_start_matches("mcp_servers.")
                    .trim_end_matches("=\"prompt\"")
                    .into()
            })
            .collect()
    };
    let mut wanted = vec![
        "dotted.default_tools_approval_mode",
        "github.default_tools_approval_mode",
        "node_repl.default_tools_approval_mode",
        "node_repl.tools.js.approval_mode",
    ];
    assert_eq!(asked(&mut p.s), wanted);
    let trust = format!(
        "{config}\n[projects.\"{}\"]\ntrust_level = \"trusted\"\n",
        p.s.repo.display()
    );
    fs::write(p.s.codex_home.join("config.toml"), trust).unwrap();
    wanted.push("project.default_tools_approval_mode");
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
    // a command, an edit and an undo of one do, and a no is a no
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
