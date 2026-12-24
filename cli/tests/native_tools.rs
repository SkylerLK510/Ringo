//! Ringo's own file tool given to Claude and Codex (`RINGO_NATIVE_TOOLS=1`), offline: what each CLI is started with,
//! and the server that command line starts, spoken to as the CLI would.

use ringo_cli::workbench::{cage, gate};
use ringo_cli::{Agent, Mode, Session};
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

struct Place(PathBuf);

impl Place {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("ringo-native-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for sub in ["repo", "state", "home", "bin"] {
            fs::create_dir_all(dir.join(sub)).unwrap();
        }
        fs::write(dir.join("repo/calc.py"), "def f(x):\n    return x + 1\n").unwrap();
        Self(fs::canonicalize(dir).unwrap())
    }

    /// The arguments an agent was started with for one turn.
    fn args(&self, name: &str, mode: Mode, native: bool, resume: bool) -> Vec<String> {
        self.launch(name, mode, native, false, resume, false).unwrap()
    }

    /// The same in strict mode, or why the turn was refused.
    fn strict(&self, name: &str, mode: Mode) -> Result<Vec<String>, String> {
        self.launch(name, mode, true, true, false, false)
    }

    fn launch(
        &self,
        name: &str,
        mode: Mode,
        native: bool,
        strict: bool,
        resume: bool,
        choice: bool,
    ) -> Result<Vec<String>, String> {
        let fake = self
            .0
            .join("bin")
            .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        if !fake.exists() {
            let built = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
                .arg("--edition=2024")
                .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/frontier_provider.rs"))
                .arg("-o")
                .arg(&fake)
                .status()
                .unwrap();
            assert!(built.success());
        }
        let mut session =
            Session::with_state_home(&self.0.join("repo"), &self.0.join("state"), &self.0.join("home")).unwrap();
        session.native_choice = choice;
        (session.mode, session.native_tools, session.native_strict) = (mode, native, strict);
        (session.gateway_orchestrator, session.tools_mcp) = (false, false);
        let agent = Agent::from_name(if name == "logging" { "claude" } else { name }).unwrap();
        session.programs.insert(agent, fake);
        session.allowed.insert("Bash(echo:*)".into());
        let log = self.0.join(if name == "logging" {
            "claude.log"
        } else {
            "codex_args.txt"
        });
        for _ in 0..if resume { 2 } else { 1 } {
            let _ = fs::remove_file(&log);
            let id = session.launch_agent(agent, false, "Look at calc.py.")?;
            let until = Instant::now() + Duration::from_secs(20);
            while session.job(id).unwrap().running() {
                assert!(Instant::now() < until, "the turn did not end");
                session.pump();
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let log = fs::read_to_string(&log).unwrap();
        Ok(log
            .lines()
            .filter(|l| !l.starts_with("STDIN "))
            .map(|l| l.strip_prefix("ARG ").unwrap_or(l).to_string())
            .collect())
    }

    /// What Codex was sent on its stdin with this method, a message a turn.
    fn sent(&self, method: &str) -> Vec<Value> {
        let stdin = fs::read_to_string(self.0.join("codex_stdin.txt")).unwrap();
        let all = stdin.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok());
        all.filter(|v| v["method"] == method).collect()
    }

    /// Starts the server a CLI was told of and makes one call.
    fn call(&self, args: &[String], steps: &str) -> (Value, String) {
        let mut server = Command::new(env!("CARGO_BIN_EXE_ringo"))
            .args(args)
            .env("HOME", self.0.join("home"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = server.stdin.take().unwrap();
        for msg in [
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "do", "arguments": {"steps": steps}}}),
        ] {
            writeln!(input, "{msg}").unwrap();
        }
        drop(input);
        let lines: Vec<Value> = BufReader::new(server.stdout.take().unwrap())
            .lines()
            .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
            .collect();
        assert!(server.wait().unwrap().success());
        let text = lines[2]["result"]["content"][0]["text"].as_str().unwrap().to_string();
        (lines[1]["result"]["tools"][0].clone(), text)
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Place {
    /// A call the owner said yes to, of which Ringo leaves a note for the tool.
    fn allowed(&self, server: &[String], steps: &str) -> (Value, String) {
        gate::allow(Path::new(after(server, "--state")), steps).unwrap();
        self.call(server, steps)
    }
}

fn after<'a>(args: &'a [String], flag: &str) -> &'a str {
    let at = args
        .iter()
        .position(|a| a == flag)
        .unwrap_or_else(|| panic!("no {flag} in {args:?}"));
    &args[at + 1]
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_string())
        .collect()
}

/// The owner's rule reaches the server though the CLI keeps its environment to itself.
#[test]
fn an_always_ask_rule_holds_for_the_tool_too() {
    let place = Place::new("rules");
    let file = place.0.join("repo/calc.py");
    let rule = json!({"ask": [format!("Edit({})", file.display())]});
    fs::write(place.0.join("state/permissions.json"), rule.to_string()).unwrap();
    let on = place.args("codex", Mode::Auto, true, false);
    let args = on.iter().find_map(|a| a.strip_prefix("mcp_servers.ringo_work.args="));
    let args = strings(&serde_json::from_str(args.unwrap()).unwrap());
    let (_, said) = place.call(&args, "edit calc.py x + 1 ==> x + 3");
    assert!(said.contains("always-ask rule"), "{said}");
    assert!(fs::read_to_string(&file).unwrap().contains("x + 1"));
}

#[test]
fn claude_keeps_its_own_tools_when_project_rules_apply() {
    let place = Place::new("claude-rules");
    let dir = place.0.join("repo/.claude");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("settings.json"), r#"{"permissions":{"deny":["Read(.env)"]}}"#).unwrap();
    assert!(
        !place
            .args("logging", Mode::Auto, true, false)
            .iter()
            .any(|a| a.contains("ringo_work"))
    );
}

#[test]
fn claude_is_given_the_tool_only_when_it_is_on_and_only_what_the_turn_may_do() {
    let place = Place::new("claude");
    let off = place.args("logging", Mode::Read, false, false);
    assert!(
        off.iter().any(|a| a == "--safe-mode") && !off.iter().any(|a| a.contains("ringo_work")),
        "{off:?}"
    );

    let read = place.args("logging", Mode::Read, true, false);
    assert!(
        read.iter().any(|a| a == "mcp__ringo_work__do") && read.iter().any(|a| a == "Grep"),
        "{read:?}"
    );
    let server: Value = serde_json::from_str(after(&read, "--mcp-config")).unwrap();
    let server = &server["mcpServers"]["ringo_work"];
    assert_eq!(server["alwaysLoad"], true);
    let args = strings(&server["args"]);
    assert!(!args.iter().any(|a| a == "--edit" || a == "--allow"), "{args:?}");
    let (tool, said) = place.call(&args, "show f\nedit calc.py x + 1 ==> x + 2\nrun echo hi");
    assert!(
        tool["annotations"]["readOnlyHint"] == true && !tool["description"].as_str().unwrap().contains("write PATH")
    );
    assert!(
        said.contains("2     return x + 1") && said.contains("may read, not edit"),
        "{said}"
    );
    assert!(
        fs::read_to_string(place.0.join("repo/calc.py"))
            .unwrap()
            .contains("x + 1")
    );

    let auto = place.args("logging", Mode::Auto, true, false);
    let server: Value = serde_json::from_str(after(&auto, "--mcp-config")).unwrap();
    let args = strings(&server["mcpServers"]["ringo_work"]["args"]);
    let (_, said) = place.call(
        &args,
        "edit calc.py x + 1 ==> x + 2\nrun echo hi\nrun ls\nwrite ../out.txt <<END\nx\nEND",
    );
    assert!(
        fs::read_to_string(place.0.join("repo/calc.py"))
            .unwrap()
            .contains("x + 2"),
        "{said}"
    );
    assert!(
        said.contains("exit 0") && said.contains("has not allowed this command ahead"),
        "{said}"
    );
    assert!(
        !place.0.join("out.txt").exists() && said.contains("!! write ../out.txt"),
        "{said}"
    );
}

#[test]
fn codex_is_given_the_tool_only_when_it_is_on_and_never_its_commands() {
    let place = Place::new("codex");
    let off = place.args("codex", Mode::Auto, false, false);
    assert!(!off.iter().any(|a| a.contains("ringo_work")), "{off:?}");
    let on = place.args("codex", Mode::Auto, true, false);
    // with it on, only its own settings are added
    let rest: Vec<&String> = on.iter().filter(|a| !a.contains("ringo_work")).collect();
    let settings = |args: &[String]| args.iter().filter(|a| *a != "-c").cloned().collect::<Vec<_>>();
    assert_eq!(
        rest.into_iter().filter(|a| *a != "-c").cloned().collect::<Vec<_>>(),
        settings(&off)
    );
    let args = on
        .iter()
        .find_map(|a| a.strip_prefix("mcp_servers.ringo_work.args="))
        .unwrap();
    let args = strings(&serde_json::from_str(args).unwrap());
    let (_, said) = place.call(&args, "edit calc.py x + 1 ==> x + 3\nrun echo hi");
    assert!(
        said.contains("== edited calc.py") && said.contains("commands are not offered here"),
        "{said}"
    );
}

#[test]
fn strict_claude_has_no_file_tool_or_shell_of_its_own_and_every_call_that_may_run_something_is_asked_about() {
    let place = Place::new("strict-claude");
    let server_args = |list: &[String]| -> Vec<String> {
        let server: Value = serde_json::from_str(after(list, "--mcp-config")).unwrap();
        strings(&server["mcpServers"]["ringo_work"]["args"])
    };
    for mode in [Mode::Ask, Mode::Auto] {
        let args = place.strict("logging", mode).unwrap();
        // only what Ringo's tool has no answer to
        assert_eq!(after(&args, "--tools"), "WebSearch,WebFetch");
        // not allowed ahead, and named in an ask rule: that is what brings each call to Ringo in auto mode too
        assert!(!args.iter().any(|a| a == "mcp__ringo_work__do"), "{args:?}");
        let settings: Value = serde_json::from_str(after(&args, "--settings")).unwrap();
        assert!(strings(&settings["permissions"]["ask"]).contains(&"mcp__ringo_work__do".to_string()));
        let server = server_args(&args);
        assert!(server.iter().any(|a| a == "--asked") && !server.iter().any(|a| a == "--allow"));
        // the tool sees for itself whether the owner said yes: a call that has no note of it does not run in ask mode
        let (_, said) = place.call(&server, "run echo unseen");
        assert_eq!(
            said.contains("exit 0"),
            mode == Mode::Auto && cage::available(),
            "{said}"
        );
        let (_, said) = place.allowed(&server, "run echo asked");
        assert!(said.contains("exit 0"), "{said}");
    }
    // a read turn can ask nobody: the tool is allowed ahead and can only look
    let read = place.strict("logging", Mode::Read).unwrap();
    assert_eq!(after(&read, "--tools"), "WebSearch,WebFetch");
    assert!(read.iter().any(|a| a == "mcp__ringo_work__do"));
    let server = server_args(&read);
    assert!(!server.iter().any(|a| a == "--asked" || a == "--edit"), "{server:?}");
    let (_, said) = place.call(
        &server,
        "run echo x > made; cat calc.py\nrun! echo no\nedit calc.py 1 ==> 2",
    );
    match cage::available() {
        // in the sandbox it may run what writes nothing
        true => assert!(
            said.contains("return x + 1")
                && said.contains("no leave to run outside")
                && said.contains("may read, not edit"),
            "{said}"
        ),
        false => assert!(said.contains("commands are not offered here"), "{said}"),
    }
    assert!(!place.0.join("repo/made").exists());
}

/// Ringo's own sandbox, the same for both agents, and every call of a turn that edits is put to Ringo.
#[cfg(target_os = "macos")]
#[test]
fn a_strict_turn_runs_commands_in_ringos_sandbox_and_says_how_to_ask_for_more() {
    let place = Place::new("strict-cage");
    let claude = |mode| {
        let args = place.strict("logging", mode).unwrap();
        let server: Value = serde_json::from_str(after(&args, "--mcp-config")).unwrap();
        strings(&server["mcpServers"]["ringo_work"]["args"])
    };
    let codex = |mode| {
        let args = place.strict("codex", mode).unwrap();
        let server = args.iter().find_map(|a| a.strip_prefix("mcp_servers.ringo_work.args="));
        strings(&serde_json::from_str(server.unwrap()).unwrap())
    };
    // a folder outside the project and outside the temporary one
    let out = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("target/strict-cage-{}", std::process::id()));
    fs::create_dir_all(&out).unwrap();
    let out = out.canonicalize().unwrap();
    for server in [claude(Mode::Auto), codex(Mode::Auto), codex(Mode::Ask)] {
        let steps = format!(
            "run echo in > made && cat made\nrun echo x > {}/f\nrun! echo y > {0}/g",
            out.display()
        );
        let (tool, said) = place.allowed(&server, &steps);
        assert!(
            said.contains("\nin\n") && said.contains("asks the owner to let it run outside"),
            "{said}"
        );
        // the owner allowed the third, and once
        assert!(!out.join("f").exists() && out.join("g").exists());
        fs::remove_file(out.join("g")).unwrap();
        // a yes to a command an always-ask rule names is not one to run it outside the sandbox: it was not shown so
        let named = format!("run sudo -h > {0}/g; echo x > {0}/f", out.display());
        let (_, said) = place.call(&server, &format!("run! echo y > {}/g\n{named}", out.display()));
        assert!(said.matches("needs the owner's yes").count() == 2, "{said}");
        place.allowed(&server, &named);
        assert!(!out.join("f").exists() && !out.join("g").exists());
        let told = tool["description"].as_str().unwrap();
        assert!(
            told.contains("Ringo's sandbox") && told.contains("\nrun! COMMAND"),
            "{told}"
        );
        // files elsewhere are read and changed by their full path
        fs::write(out.join("n.txt"), "one\n").unwrap();
        let file = out.join("n.txt");
        let steps = format!("show {0}\nedit {0} one ==> two", file.display());
        let (_, said) = place.call(&server, &steps);
        assert!(said.contains("the owner has not allowed this call"), "{said}");
        let (_, said) = place.allowed(&server, &steps);
        assert_eq!(fs::read_to_string(&file).unwrap(), "two\n", "{said}");
        // what the owner lets the session change is open to commands from the next one on
        let access = Path::new(after(&server, "--sandbox"));
        let mut now: Value = serde_json::from_slice(&fs::read(access).unwrap()).unwrap();
        now["write"] = json!([out]);
        fs::write(access, now.to_string()).unwrap();
        let (_, said) = place.call(&server, &format!("run echo x > {}/f", out.display()));
        assert!(out.join("f").exists(), "{said}");
        fs::remove_file(out.join("f")).unwrap();
        // the owner switches to read mode: from the next step on it only looks, whatever was allowed
        now["edit"] = json!(false);
        fs::write(access, now.to_string()).unwrap();
        let (_, said) = place.allowed(&server, "edit calc.py x ==> y\nrun echo x > late\nrun! echo x > late");
        assert!(said.contains("switched to read mode"), "{said}");
        let (_, said) = place.allowed(&server, "run cat calc.py; echo x > late\nrun! echo x > late");
        assert!(said.contains("return x + 1") && said.contains("only reads"), "{said}");
        assert!(!place.0.join("repo/late").exists());
        // without Ringo's word on it nothing runs
        fs::remove_file(access).unwrap();
        let (_, said) = place.call(&server, "run echo x > late");
        assert!(
            said.contains("Ringo's word") && !place.0.join("repo/late").exists(),
            "{said}"
        );
    }
    // each of Claude's commands waits for the owner in ask mode, and then runs as it would have
    assert!(!claude(Mode::Ask).iter().any(|a| a == "--sandbox"));
    fs::remove_dir_all(&out).unwrap();
}

#[test]
fn strict_refuses_a_turn_it_cannot_hold_to_instead_of_falling_back() {
    let place = Place::new("strict-rules");
    let dir = place.0.join("repo/.claude");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("settings.json"), r#"{"permissions":{"deny":["Read(.env)"]}}"#).unwrap();
    let why = place.strict("logging", Mode::Auto).unwrap_err();
    assert!(
        why.contains("settings.json has permission rules, which it would not follow"),
        "{why}"
    );
}

#[cfg(unix)]
#[test]
fn strict_codex_has_no_shell_cannot_patch_and_runs_commands_in_a_sandbox() {
    let place = Place::new("strict-codex");
    for (mode, sandbox) in [(Mode::Auto, "workspace-write"), (Mode::Read, "read-only")] {
        let args = place.strict("codex", mode).unwrap();
        for must in [
            "features.shell_tool=false",
            "agents.enabled=false",
            "features.view_image=false",
            "features.code_mode.direct_only_tool_namespaces=[\"mcp__ringo_work\"]",
            "mcp_servers.ringo_work.tool_timeout_sec=1800",
        ] {
            assert!(args.iter().any(|a| a == must), "{must} in {args:?}");
        }
        let server = args.iter().find_map(|a| a.strip_prefix("mcp_servers.ringo_work.args="));
        let server = strings(&serde_json::from_str(server.unwrap()).unwrap());
        assert_eq!(server.iter().any(|a| a == "--edit"), mode == Mode::Auto);
        let (tool, said) = place.call(&server, "run echo in\nrun echo x > made");
        assert!(tool["description"].as_str().unwrap().contains("Commands run in"));
        if cage::available() {
            assert!(said.contains("\nin\n"), "{said}");
            let made = place.0.join("repo/made");
            assert_eq!(made.exists(), mode == Mode::Auto, "{said}");
            let _ = fs::remove_file(made);
            continue;
        }
        let wrap = strings(&serde_json::from_str(after(&server, "--wrap")).unwrap());
        assert_eq!(wrap[1], "sandbox");
        assert!(wrap.contains(&format!("sandbox_mode=\"{sandbox}\"")), "{wrap:?}");
        assert_eq!(wrap.last().unwrap(), "--");
        // no `--asked`: nobody was, so what an always-ask rule names is refused
        let mut server = server;
        let at = server.iter().position(|a| a == "--wrap").unwrap() + 1;
        server[at] = r#"["/usr/bin/env","IN=sandbox"]"#.into();
        let (_, said) = place.call(&server, "run echo $IN\nrun sudo ls");
        assert!(said.contains("sandbox\n") && said.contains("always-ask rule"), "{said}");
    }
    let threads = place.sent("thread/start");
    assert_eq!(threads.len(), 2, "{threads:?}");
    for (thread, edits) in threads.iter().zip([true, false]) {
        let params = &thread["params"];
        // of its own nothing may write, and all it can ask for is a call of Ringo's tool
        assert_eq!(params["sandbox"], "read-only");
        match edits && cage::available() {
            true => assert_eq!(params["approvalPolicy"]["granular"]["mcp_elicitations"], true),
            false => assert_eq!(params["approvalPolicy"], "never", "{params}"),
        }
    }
}

/// Codex brings a sandbox of its own, but nobody has seen it hold on Windows with Ringo's tool: the owner is asked
/// there, and a turn that only reads runs nothing.
#[cfg(windows)]
#[test]
fn strict_codex_on_windows_has_its_commands_put_to_the_owner() {
    let place = Place::new("strict-codex");
    for mode in [Mode::Auto, Mode::Read] {
        let args = place.strict("codex", mode).unwrap();
        assert!(args.iter().any(|a| a == "features.shell_tool=false"), "{args:?}");
        let server = args.iter().find_map(|a| a.strip_prefix("mcp_servers.ringo_work.args="));
        let server = strings(&serde_json::from_str(server.unwrap()).unwrap());
        let has = |name: &str| server.iter().any(|a| a == name);
        let edits = mode == Mode::Auto;
        assert!(has("--helpers") && !has("--wrap") && !has("--sandbox"), "{server:?}");
        assert_eq!(
            [has("--edit"), has("--asked"), has("--access")],
            [edits; 3],
            "{server:?}"
        );
        let (tool, said) = place.call(&server, "run echo x > made");
        let told = tool["description"].as_str().unwrap();
        assert_eq!(told.contains("the owner is asked first"), edits, "{told}");
        assert!(!place.0.join("repo/made").exists(), "{said}");
    }
    let threads = place.sent("thread/start");
    let asks = |t: &Value| t["params"]["approvalPolicy"]["granular"]["mcp_elicitations"] == true;
    assert_eq!(
        threads.iter().map(asks).collect::<Vec<_>>(),
        [true, false],
        "{threads:?}"
    );
}

/// Full access goes to Ringo's tool and not to Codex: its commands run in no sandbox and each call is put to Ringo
/// first, while everything of Codex's own stays as locked as in the other modes.
#[cfg(unix)]
#[test]
fn full_mode_gives_codex_commands_through_ringo_and_nothing_of_its_own() {
    let place = Place::new("full-codex");
    let args = place.strict("codex", Mode::Full).unwrap();
    for must in [
        "features.shell_tool=false",
        "agents.enabled=false",
        "features.view_image=false",
        "include_permissions_instructions=false",
        "mcp_servers.ringo_work.default_tools_approval_mode=\"prompt\"",
        "mcp_servers.ringo_work.tools.do.approval_mode=\"prompt\"",
    ] {
        assert!(args.iter().any(|a| a == must), "{must} in {args:?}");
    }
    let env = args
        .iter()
        .find_map(|a| a.strip_prefix("mcp_servers.ringo_work.env_vars="));
    let env = strings(&serde_json::from_str(env.unwrap()).unwrap());
    assert!(
        ["PATH", "RINGO_CHILD"].iter().all(|n| env.contains(&n.to_string())),
        "{env:?}"
    );

    let server = args.iter().find_map(|a| a.strip_prefix("mcp_servers.ringo_work.args="));
    let server = strings(&serde_json::from_str(server.unwrap()).unwrap());
    assert!(server.iter().any(|a| a == "--asked") && !server.iter().any(|a| a == "--wrap"));
    let (tool, said) = place.call(&server, "run echo out > ../outside.txt\nrun cat ../outside.txt");
    assert!(said.contains("out\n") && place.0.join("outside.txt").exists(), "{said}");
    let told = tool["description"].as_str().unwrap();
    assert!(
        told.contains("full access") && told.contains("apply_patch is refused"),
        "{told}"
    );

    // full access that ends holds back the rest of a call, and one that was let through before it ended and comes
    // after, but nothing the owner allowed
    let access = Path::new(after(&server, "--access"));
    let word = fs::read_to_string(access).unwrap();
    assert!(word.contains(r#""unasked":true"#), "{word}");
    let less = format!("sed -i.old s/unasked.:true/unasked\\\":false/ {}", access.display());
    let (_, said) = place.call(&server, &format!("run {less}\nrun echo later"));
    assert!(said.contains("changed the mode") && !said.contains("later\n"), "{said}");
    let (_, said) = place.call(&server, "run echo queued");
    assert!(!said.contains("queued\n"), "{said}");
    let (_, said) = place.allowed(&server, "run echo asked");
    assert!(said.contains("asked\n"), "{said}");

    let hello = place.sent("initialize");
    assert_eq!(hello[0]["params"]["capabilities"]["experimentalApi"], true);
    let thread = &place.sent("thread/start")[0]["params"];
    assert_eq!(thread["sandbox"], "read-only");
    let may_ask = thread["approvalPolicy"]["granular"].as_object().unwrap();
    let on: Vec<&String> = may_ask.iter().filter(|(_, on)| **on == true).map(|(k, _)| k).collect();
    assert_eq!(on, ["mcp_elicitations"]);
}

#[test]
fn full_mode_starts_claude_as_auto_mode_does_and_says_what_commands_reach() {
    let place = Place::new("full-claude");
    let auto = place.strict("logging", Mode::Auto).unwrap();
    let full = place.strict("logging", Mode::Full).unwrap();
    let servers = |list: &[String]| {
        let server: Value = serde_json::from_str(after(list, "--mcp-config")).unwrap();
        strings(&server["mcpServers"]["ringo_work"]["args"])
    };
    let differ: Vec<_> = auto.iter().zip(&full).filter(|(a, b)| a != b).collect();
    assert!(
        auto.len() == full.len() && differ.len() == 1,
        "only the server's: {differ:?}"
    );
    let (auto, full) = (servers(&auto), servers(&full));
    let notes = [&auto, &full].map(|args| after(args, "--note").contains("full access"));
    assert_eq!(notes, [false, true]);
    let (tool, _) = place.call(&full, "show calc.py");
    assert!(!tool["description"].as_str().unwrap().contains("apply_patch"));
}

#[test]
fn a_resumed_conversation_keeps_the_numbers_it_was_shown_and_a_new_one_starts_without() {
    let place = Place::new("resume");
    let args_of = |list: &[String]| -> Vec<String> {
        let server: Value = serde_json::from_str(after(list, "--mcp-config")).unwrap();
        strings(&server["mcpServers"]["ringo_work"]["args"])
    };
    let args = args_of(&place.args("logging", Mode::Auto, true, false));
    place.call(&args, "show calc.py");
    let file = place.0.join("repo/calc.py");
    fs::write(&file, "import os\n\ndef f(x):\n    return x + 1\n").unwrap();
    let (_, said) = place.call(&args, "edit calc.py:2 <<END\n    return x\nEND");
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "import os\n\ndef f(x):\n    return x\n",
        "{said}"
    );
    ringo_cli::workbench::forget(Path::new(after(&args, "--state")));
    let (_, said) = place.call(&args, "edit calc.py:1 <<END\nimport sys\nEND");
    assert!(
        fs::read_to_string(&file)
            .unwrap()
            .starts_with("import sys\n\ndef f(x):"),
        "{said}"
    );
}

#[cfg(unix)]
#[test]
fn terminating_do_stops_the_command_group() {
    let place = Place::new("stop");
    let root = place.0.join("repo");
    let mut process = Command::new(env!("CARGO_BIN_EXE_ringo"))
        .current_dir(&root)
        .args(["do", "--run", "--state"])
        .arg(place.0.join("state"))
        .arg("run echo ready > started; sleep 1; echo late > finished")
        .spawn()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    while !root.join("started").exists() {
        assert!(process.try_wait().unwrap().is_none() && Instant::now() < until);
        std::thread::sleep(Duration::from_millis(10));
    }
    // SAFETY: this is our unreaped child.
    assert_eq!(unsafe { libc::kill(process.id() as i32, libc::SIGTERM) }, 0);
    assert_eq!(process.wait().unwrap().code(), Some(128 + libc::SIGTERM));
    std::thread::sleep(Duration::from_millis(1100));
    assert!(!root.join("finished").exists());
}

#[test]
fn a_read_only_handoff_opens_just_its_record_without_a_sandbox() {
    let place = Place::new("archive");
    let record = place.0.join("state/record.md");
    let other = place.0.join("state/other.md");
    fs::write(&record, "handoff detail").unwrap();
    fs::write(&other, "private neighbor").unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_ringo"))
        .args(["do", "--repo"])
        .arg(place.0.join("repo"))
        .arg("--state")
        .arg(place.0.join("tool"))
        .arg("--record")
        .arg(&record)
        .arg(format!("show {}\nshow {}", record.display(), other.display()))
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&result.stdout);
    assert!(
        said.contains("handoff detail") && !said.contains("private neighbor"),
        "{said}"
    );
}

/// The server a CLI was told of, from its arguments.
fn server_of(name: &str, args: &[String]) -> Vec<String> {
    if name == "codex" {
        let raw = args.iter().find_map(|a| a.strip_prefix("mcp_servers.ringo_work.args="));
        return strings(&serde_json::from_str(raw.unwrap()).unwrap());
    }
    let config: Value = serde_json::from_str(after(args, "--mcp-config")).unwrap();
    strings(&config["mcpServers"]["ringo_work"]["args"])
}

fn denied(args: &[String]) -> Vec<&String> {
    let from = args.iter().position(|a| a == "--disallowed-tools").unwrap() + 1;
    args[from..].iter().take_while(|a| !a.starts_with("--")).collect()
}

/// `RINGO_NATIVE_TOOLS=1` and `choice`: the whole tool in few words, beside the file tools and shell each agent has.
#[test]
fn the_standard_mode_adds_the_whole_tool_and_keeps_the_agents_own() {
    let place = Place::new("standard");
    for name in ["codex", "logging"] {
        for (mode, native) in [(Mode::Read, true), (Mode::Ask, true), (Mode::Auto, false)] {
            let args = place.launch(name, mode, native, false, false, true).unwrap();
            let has = |what: &str| args.iter().any(|a| a == what);
            // without a sandbox of Ringo's, Codex runs commands in its own shell and keeps its own helpers
            let whole = name == "logging" || cage::available();
            if name == "codex" {
                assert!(!has("features.shell_tool=false"), "{args:?}");
                assert_eq!(has("agents.enabled=false"), whole, "{args:?}");
                assert!(!has("include_permissions_instructions=false"), "{args:?}");
            } else {
                assert!(!has("--tools") && !has("--safe-mode"), "{args:?}");
                let off = denied(&args);
                assert!(off.iter().any(|t| *t == "Agent"), "{off:?}");
                for own in ["Bash", "Edit", "Write", "Read", "Grep", "Glob"] {
                    let kept = !off.iter().any(|t| *t == own);
                    let looks = matches!(own, "Read" | "Grep" | "Glob");
                    assert_eq!(kept, looks || mode != Mode::Read, "{own} in {off:?}");
                }
            }
            let server = server_of(name, &args);
            assert!(server.iter().any(|a| a == "--beside"), "{server:?}");
            assert_eq!(server.iter().any(|a| a == "--helpers"), whole, "{server:?}");
            let (tool, said) = place.call(&server, "show f\nmore");
            let told = tool["description"].as_str().unwrap();
            // it is in every request beside the agent's own tools: half the size of the full list
            assert!(told.starts_with("Take this first to read"), "{told}");
            assert!(
                told.len() < 2300 && !told.contains("press [@N]"),
                "{} {told}",
                told.len()
            );
            assert_eq!(told.contains("edit TARGET"), mode != Mode::Read, "{told}");
            // of commands only what is so: a turn that looks has them in a sandbox or not at all
            let runs = whole && (mode != Mode::Read || cage::available());
            assert_eq!(told.contains("run COMMAND"), runs, "{told}");
            assert_eq!(
                told.contains("What commands reach"),
                whole && mode != Mode::Read,
                "{told}"
            );
            // and the rest is there for the asking
            assert!(
                said.contains("return x + 1") && said.contains("\ndiff ") && said.contains("start COMMAND") == runs,
                "{said}"
            );
        }
    }
}

/// The tool is at the front of what a provider caches: were it described in other words after Shift-Tab, the whole
/// conversation would be paid for in full again.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn a_change_of_the_mode_leaves_the_tool_as_it_was_described() {
    if !cage::available() {
        return;
    }
    let place = Place::new("standard-words");
    for name in ["codex", "logging"] {
        let mut tools = [Mode::Ask, Mode::Auto, Mode::Full].map(|mode| {
            let args = place.launch(name, mode, true, false, false, true).unwrap();
            let (tool, _) = place.call(&server_of(name, &args), "more");
            if name == "logging" {
                let off = denied(&args).into_iter().cloned().collect();
                return (tool, off);
            }
            (tool, Vec::new())
        });
        let first = std::mem::take(&mut tools[0]);
        assert!(first.0["description"].as_str().unwrap().contains("the owner's choice"));
        assert!(tools[1] == first && tools[2] == first, "{first:?}\n{:?}", &tools[1..]);
    }
}

/// Each call that may change something or run a command is put to Ringo, but for Codex in auto mode: its one channel for
/// questions goes to its own reviewer there, which its shell needs, so the tool gets the sandbox and no more.
#[cfg(target_os = "macos")]
#[test]
fn beside_the_agents_own_tools_ringo_still_holds_the_tool_to_the_mode() {
    let place = Place::new("standard-asks");
    // a folder outside the project and outside the temporary one
    let out = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("target/standard-cage-{}", std::process::id()));
    fs::create_dir_all(&out).unwrap();
    let out = out.canonicalize().unwrap();
    fs::write(out.join("n.txt"), "one\n").unwrap();
    for mode in [Mode::Ask, Mode::Auto, Mode::Full] {
        let args = place.launch("logging", mode, true, false, false, true).unwrap();
        assert!(!args.iter().any(|a| a == "mcp__ringo_work__do"), "{args:?}");
        let settings: Value = serde_json::from_str(after(&args, "--settings")).unwrap();
        assert!(strings(&settings["permissions"]["ask"]).contains(&"mcp__ringo_work__do".to_string()));
        assert!(server_of("logging", &args).iter().any(|a| a == "--asked"));

        let args = place.launch("codex", mode, true, false, false, true).unwrap();
        let server = server_of("codex", &args);
        let judged = mode != Mode::Auto;
        assert_eq!(server.iter().any(|a| a == "--asked"), judged, "{server:?}");
        assert_eq!(
            server.iter().any(|a| a == "--sandbox"),
            mode != Mode::Full,
            "{server:?}"
        );
        let approval = if judged { "prompt" } else { "approve" };
        let want = format!("mcp_servers.ringo_work.default_tools_approval_mode=\"{approval}\"");
        assert!(args.contains(&want), "{want} in {args:?}");
        let thread = &place.sent("thread/start").pop().unwrap()["params"];
        // its own shell keeps the sandbox it has without the tool, in full mode too
        assert_eq!(thread["sandbox"], "workspace-write");
        if judged {
            assert_eq!(thread["approvalPolicy"]["granular"]["mcp_elicitations"], true);
            assert_eq!(thread["approvalPolicy"]["granular"]["sandbox_approval"], false);
            assert!(thread.get("approvalsReviewer").is_none(), "{thread}");
        } else {
            assert_eq!(thread["approvalPolicy"], "on-request");
            assert_eq!(thread["approvalsReviewer"], "auto_review");
            // held to the folder, and told of the way out it has
            let steps = format!(
                "run echo x > made\nrun echo x > {0}/f\nedit {0}/n.txt one ==> two\nshow {0}/n.txt",
                out.display()
            );
            let (_, said) = place.call(&server, &steps);
            assert!(place.0.join("repo/made").exists() && !out.join("f").exists(), "{said}");
            assert!(said.contains("your own shell can ask for more"), "{said}");
            assert_eq!(fs::read_to_string(out.join("n.txt")).unwrap(), "one\n", "{said}");
        }
    }
    fs::remove_dir_all(&out).unwrap();
}

/// Only what holds Claude's own tools back keeps Ringo's out of a turn.
#[test]
fn settings_that_only_allow_things_do_not_cost_claude_the_tool() {
    let place = Place::new("standard-settings");
    let dir = place.0.join("repo/.claude");
    fs::create_dir_all(&dir).unwrap();
    let given = |settings: Value| {
        fs::write(dir.join("settings.json"), settings.to_string()).unwrap();
        let args = place.launch("logging", Mode::Auto, true, false, false, true).unwrap();
        let on = args.iter().any(|a| a.contains("ringo_work"));
        (on, after(&args, "--settings").to_string())
    };
    let open = json!({"permissions": {"allow": ["Bash(ls:*)"], "deny": []}, "hooks": {"PreToolUse": []},
                      "enabledPlugins": {"tools@market": true}});
    let (on, settings) = given(open);
    let settings: Value = serde_json::from_str(&settings).unwrap();
    assert!(on && settings["disableAllHooks"] == true, "{settings}");
    // a plugin's agents would be described in every request; without the tool safe mode drops them too
    assert_eq!(settings["enabledPlugins"]["tools@market"], false);
    for rules in [json!({"deny": ["Read(.env)"]}), json!({"ask": ["Edit"]}), json!("odd")] {
        assert!(!given(json!({"permissions": rules})).0);
    }
}
