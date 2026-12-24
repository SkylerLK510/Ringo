//! ACP adapter, MCP list, and billing against stand-in agents.
#![cfg(unix)]

use ringo_cli::{Agent, Mode, Session, Status};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Once;
use std::time::{Duration, Instant};

fn root() -> PathBuf {
    static ONCE: Once = Once::new();
    let root = std::env::temp_dir().join(format!("ringo-acp-test-{}", std::process::id()));
    ONCE.call_once(|| {
        fs::create_dir_all(&root).unwrap();
        unsafe { std::env::set_var("RINGO_RELEASE_HOME", root.join("state")) };
    });
    root
}

fn fake(name: &str, script: &str) -> PathBuf {
    let path = root().join(format!("fake-{name}"));
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn repo(name: &str) -> PathBuf {
    let dir = root().join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    Command::new("git")
        .args(["init", "-q"])
        .current_dir(&dir)
        .status()
        .unwrap();
    fs::write(dir.join("a.txt"), "a\n").unwrap();
    Command::new("git")
        .args(["add", "."])
        .current_dir(&dir)
        .status()
        .unwrap();
    Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"])
        .current_dir(&dir)
        .status()
        .unwrap();
    dir
}

fn wait(s: &mut Session, id: usize) -> Status {
    let deadline = Instant::now() + Duration::from_secs(15);
    while s.job(id).unwrap().running() && Instant::now() < deadline {
        s.pump();
        std::thread::sleep(Duration::from_millis(10));
    }
    s.job(id).unwrap().status.clone()
}

const ACP_OK: &str = r#"#!/bin/sh
env > "$0.env"
read -r init
echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}'
read -r session
echo '{"jsonrpc":"2.0","id":3,"result":{"sessionId":"s-acp"}}'
read -r prompt
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-acp","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hello from acp"}}}}'
echo '{"jsonrpc":"2.0","id":4,"result":{"stopReason":"end_turn"}}'
"#;

#[test]
fn an_acp_agent_runs_in_a_copy_and_reports_unknown_tokens() {
    let r = repo("acp-ok");
    let program = fake("acp-ok", ACP_OK);
    let spec = ringo_cli::Spec::from_json(
        &serde_json::json!({"name":"acpbot","adapter":"acp","program": program.to_string_lossy(), "args":[]}),
        true,
    )
    .unwrap();
    let agent = Agent::register(spec).unwrap();
    let mut s = Session::new(&r).unwrap();
    s.programs.insert(agent, program.clone());
    s.mode = Mode::Auto;
    assert!(s.launch_agent(agent, false, "hi").is_err(), "ACP stays in a copy");
    let id = s.launch_agent(agent, true, "hi").unwrap();
    assert_eq!(wait(&mut s, id), Status::Done);
    assert_eq!(s.job(id).unwrap().reply(), "hello from acp");
    assert!(!s.job(id).unwrap().counted, "ACP tokens stay unknown");
    let env = fs::read_to_string(format!("{}.env", program.display())).unwrap();
    assert!(env.lines().any(|l| l == "RINGO_CHILD=1"));
    assert!(!env.contains("API_KEY"));
}

#[test]
fn mcp_refuses_secrets_and_a_project_server_stays_off() {
    let r = repo("mcp");
    fs::write(
        r.join(".mcp.json"),
        r#"{"mcpServers":{"fromproj":{"command":"npx","args":["-y","demo"]}}}"#,
    )
    .unwrap();
    let err = ringo_cli::mcp_list::add_command("linear", "npx", &["sk-secret-token-value".into()], &[]).unwrap_err();
    assert!(err.contains("secret"), "{err}");
    let listed = ringo_cli::mcp_list::list_text(&r, &[], &[]);
    assert!(listed.contains("fromproj"), "{listed}");
    assert!(listed.contains("off until you say yes"), "{listed}");
    let loaded = ringo_cli::mcp_list::for_turn("ask fromproj", "claude", false, &[], &r);
    assert!(loaded.is_empty(), "a cloned project cannot start a server");
}

#[test]
fn billing_stays_on_the_plan_until_chosen() {
    assert!(!ringo_cli::billing::claude_api());
    assert!(!ringo_cli::billing::codex_api());
    assert!(ringo_cli::billing::typed_key(
        "here is sk-ant-abcdefghijklmnopqrstuvwxyz"
    ));
}
