//! Ringo's own file tool given to Claude and Codex (`RINGO_NATIVE_TOOLS=1`), offline: what each CLI is started with,
//! and the server that command line starts, spoken to as the CLI would.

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
        (session.mode, session.native_tools) = (mode, native);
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
            let id = session.launch_agent(agent, false, "Look at calc.py.").unwrap();
            let until = Instant::now() + Duration::from_secs(20);
            while session.job(id).unwrap().running() {
                assert!(Instant::now() < until, "the turn did not end");
                session.pump();
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let log = fs::read_to_string(&log).unwrap();
        log.lines()
            .filter(|l| !l.starts_with("STDIN "))
            .map(|l| l.strip_prefix("ARG ").unwrap_or(l).to_string())
            .collect()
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
