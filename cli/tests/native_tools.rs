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

struct Place(PathBuf, bool);

impl Place {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("ringo-native-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for sub in ["repo", "state", "home", "bin"] {
            fs::create_dir_all(dir.join(sub)).unwrap();
        }
        fs::write(dir.join("repo/calc.py"), "def f(x):\n    return x + 1\n").unwrap();
        Self(fs::canonicalize(dir).unwrap(), false)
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
        session.adaptive_do = self.1;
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
    assert!(why.contains("settings.json has permission rules or hooks"), "{why}");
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

#[test]
fn choice_guides_both_agents_without_replacing_their_tools() {
    let place = Place::new("choice");
    for name in ["codex", "logging"] {
        let args = place.launch(name, Mode::Read, false, false, false, true).unwrap();
        let server = if name == "logging" {
            assert!(!args.iter().any(|a| a == "Grep" || a == "Glob"));
            assert!(args.iter().any(|a| a == "Edit"));
            let edit = place.launch(name, Mode::Ask, false, false, false, true).unwrap();
            assert!(edit.iter().any(|a| a == "mcp__ringo_work__do"), "{edit:?}");
            // a denied tool is an argument of its own after --disallowed-tools
            assert!(edit.iter().any(|a| a == "--disallowed-tools"));
            assert!(
                !edit
                    .iter()
                    .any(|a| matches!(a.as_str(), "Read" | "Bash" | "Grep" | "Glob" | "Edit" | "Write")),
                "{edit:?}"
            );
            let cfg: Value = serde_json::from_str(after(&args, "--mcp-config")).unwrap();
            strings(&cfg["mcpServers"]["ringo_work"]["args"])
        } else {
            let given = |args: &[String]| {
                let raw = args.iter().find_map(|a| a.strip_prefix("mcp_servers.ringo_work.args="));
                strings(&serde_json::from_str(raw.unwrap()).unwrap())
            };
            // a benchmark turn runs in ask mode: Codex keeps every setting it has without the tool, its shell included
            let edit = place.launch(name, Mode::Ask, false, false, false, true).unwrap();
            let settings = |args: &[String]| {
                let own = args.iter().filter(|a| *a != "-c" && !a.contains("ringo_work"));
                own.cloned().collect::<Vec<_>>()
            };
            assert_eq!(settings(&edit), settings(&place.args(name, Mode::Ask, false, false)));
            let server = given(&edit);
            assert!(server.iter().any(|a| a == "--edit"), "{server:?}");
            assert!(after(&server, "--note").contains("Choose per operation"));
            given(&args)
        };
        let (tool, _) = place.call(&server, "show f");
        let description = tool["description"].as_str().unwrap();
        assert!(description.contains("Choose per operation") && description.contains("provider tools"));
        assert_eq!(tool["annotations"]["readOnlyHint"], true);
        let plain = place.args(name, Mode::Read, true, false);
        assert!(!plain.iter().any(|a| a.contains("Choose per operation")));
    }
}

#[test]
fn adaptive_claude_choice_defers_only_instructions() {
    let mut place = Place::new("adaptive");
    let server = |args: &[String]| {
        let cfg: Value = serde_json::from_str(after(args, "--mcp-config")).unwrap();
        strings(&cfg["mcpServers"]["ringo_work"]["args"])
    };
    for mode in [Mode::Read, Mode::Ask] {
        place.1 = false;
        let default = server(&place.launch("logging", mode, false, false, false, true).unwrap());
        assert!(!default.iter().any(|a| a == "--adaptive-do"));
        let (original, _) = place.call(&default, "show f");
        place.1 = true;
        let adaptive = server(&place.launch("logging", mode, false, false, false, true).unwrap());
        assert!(adaptive.iter().any(|a| a == "--adaptive-do"));
        let (mut tool, help) = place.call(&adaptive, "");
        let short = tool["description"].as_str().unwrap();
        assert!(short.contains("empty steps") && short.contains("Choose per operation"));
        assert_eq!(short.contains("edit TARGET"), mode == Mode::Ask);
        assert_eq!(help.contains("delete TARGET"), mode == Mode::Ask);
        assert!(short.len() < help.len());
        tool["description"] = Value::String(help);
        assert_eq!(original, tool);
        assert!(place.call(&adaptive, "show f").1.contains("return x + 1"));
    }
    let codex = place.launch("codex", Mode::Read, false, false, false, true).unwrap();
    let additive = place.args("logging", Mode::Read, true, false);
    let strict = place.strict("logging", Mode::Read).unwrap();
    assert!(
        codex
            .iter()
            .chain(&additive)
            .chain(&strict)
            .all(|a| !a.contains("--adaptive-do"))
    );
}
