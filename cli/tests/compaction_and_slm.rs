//! The compaction hooks and the local model's quotes, against stand-in agents and a stand-in model server (Unix: the
//! stand-ins are shell scripts).
#![cfg(unix)]

use ringo_cli::local_agent::LocalEndpoint;
use ringo_cli::slm_delta::Extractor;
use ringo_cli::state_ledger::StateLedger;
use ringo_cli::{Agent, Mode, Session, Status};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

fn root() -> PathBuf {
    static ONCE: Once = Once::new();
    let root = std::env::temp_dir().join(format!("ringo-hooks-test-{}", std::process::id()));
    ONCE.call_once(|| {
        fs::create_dir_all(&root).unwrap();
        // SAFETY: set once, before any test reads them.
        unsafe {
            std::env::set_var("RINGO_RELEASE_HOME", root.join("state"));
            std::env::set_var("RINGO_EPOCH_BRIEF", "1");
        }
    });
    root
}

fn repo(name: &str) -> PathBuf {
    let dir = root().join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("a.txt"), "one\n").unwrap();
    for args in [&["init", "-q"][..], &["add", "."], &["commit", "-qm", "init"]] {
        let ok = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .status()
            .unwrap();
        assert!(ok.success(), "git {args:?}");
    }
    dir
}

/// An executable made by `cp`, so this process never holds it open for writing while it is run.
fn fake(name: &str, script: &str) -> PathBuf {
    let text = root().join(format!("{name}.text"));
    let path = root().join(name);
    fs::write(&text, script).unwrap();
    assert!(Command::new("cp").arg(&text).arg(&path).status().unwrap().success());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn claude(name: &str) -> PathBuf {
    fake(
        name,
        "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$0.argv\"\nread -r line\n\
         echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\"}'\n",
    )
}

fn codex(name: &str, reply: &str) -> PathBuf {
    fake(
        name,
        &format!(
            r#"#!/bin/sh
read -r hello; read -r ready; read -r thread
echo '{{"id":1,"result":{{}}}}'
echo '{{"id":2,"result":{{"thread":{{"id":"t-1"}}}}}}'
read -r turn
echo '{{"method":"item/completed","params":{{"threadId":"t-1","item":{{"type":"agentMessage","text":"{reply}"}}}}}}'
echo '{{"method":"turn/completed","params":{{"threadId":"t-1","turn":{{"status":"completed"}}}}}}'
"#
        ),
    )
}

fn agent(name: &str) -> Agent {
    Agent::from_name(name).unwrap()
}

fn turn(s: &mut Session, who: &str, write: bool, prompt: &str) -> usize {
    // typed at the shell: the owner's words
    s.owner_words = Some(prompt.to_string());
    let id = s.launch_agent(agent(who), write, prompt).unwrap();
    wait(s, id);
    id
}

fn wait(s: &mut Session, id: usize) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while s.job(id).unwrap().running() {
        assert!(Instant::now() < deadline, "job {id} did not finish");
        s.pump();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(s.job(id).unwrap().status, Status::Done);
}

fn session(repo: &Path) -> Session {
    let mut s = Session::new(repo).unwrap();
    s.context_mode = ringo_cli::context_policy::Mode::Static;
    s
}

#[test]
fn only_a_claude_turn_that_runs_hooks_is_given_them() {
    let r = repo("hooks");
    let claude = claude("claude-hooks");
    let mut s = session(&r);
    s.programs.insert(agent("claude"), claude.clone());
    s.post_tool_fold = Some(16_000);
    let argv = || fs::read_to_string(format!("{}.argv", claude.display())).unwrap();
    let settings = |argv: &str| -> serde_json::Value {
        argv.lines()
            .skip_while(|a| *a != "--settings")
            .nth(1)
            .map_or(serde_json::Value::Null, |s| serde_json::from_str(s).unwrap())
    };

    // a lean turn has Ringo's hooks, none of the owner's, and the owner's rules
    let owners = r.join(".claude/settings.local.json");
    fs::create_dir_all(owners.parent().unwrap()).unwrap();
    fs::write(
        &owners,
        r#"{"permissions": {"deny": ["Read(.env)"], "ask": ["Bash(git push:*)"]}, "hooks": {"Stop": []},
            "enabledPlugins": {"theirs@market": true}}"#,
    )
    .unwrap();
    turn(&mut s, "claude", false, "fix the retry loop");
    let with = settings(&argv());
    assert!(!argv().contains("--safe-mode") && argv().contains("--setting-sources\n\n"));
    assert_eq!(with["hooks"]["SessionStart"][0]["matcher"], "compact");
    assert_eq!(with["hooks"]["PostToolUse"][0]["matcher"], "Bash");
    assert!(
        with["hooks"]["Stop"].is_null() && with["disableAllHooks"].is_null(),
        "{with}"
    );
    let has = |kind: &str, rule: &str| with["permissions"][kind].as_array().unwrap().contains(&rule.into());
    assert!(has("deny", "Read(.env)") && has("ask", "Bash(git push:*)"), "{with}");
    assert_eq!(with["enabledPlugins"]["theirs@market"], false);

    // rules it could not be given: Claude Code reads the file itself, and there are no hooks
    fs::write(&owners, r#"{"permissions": {"deny": ["Read(/secrets/**)"]}}"#).unwrap();
    let id = turn(&mut s, "claude", false, "fix the retry loop again");
    assert!(argv().contains("--safe-mode") && settings(&argv())["hooks"].is_null());
    assert!(!argv().contains("--setting-sources"), "{}", argv());
    let log = &s.job(id).unwrap().log;
    assert!(
        log.iter().any(|l| l.contains("hooks are left out of this turn")),
        "{log:?}"
    );
    fs::remove_file(&owners).unwrap();

    let id = turn(&mut s, "claude", false, "what is in my Jira sprint?");
    let with = settings(&argv());
    assert!(!argv().contains("--safe-mode"), "{}", argv());
    assert_eq!(with["hooks"]["SessionStart"][0]["matcher"], "compact");
    assert_eq!(with["hooks"]["PostToolUse"][0]["matcher"], "Bash");
    assert_eq!(
        with["hooks"]["PostToolUse"][0]["hooks"][0]["command"],
        serde_json::json!(s.asker)
    );
    let spill = s.job(id).unwrap().dir.join("tool_spill");
    assert_eq!(with["permissions"]["additionalDirectories"], serde_json::json!([spill]));
    assert_eq!(fs::metadata(&spill).unwrap().permissions().mode() & 0o777, 0o700);

    s.context_mode = ringo_cli::context_policy::Mode::Off;
    turn(&mut s, "claude", false, "what is in my Jira sprint?");
    assert!(settings(&argv())["hooks"].is_null());

    s.context_mode = ringo_cli::context_policy::Mode::Static;
    s.mode = Mode::Read;
    for prompt in ["what is in my Jira sprint?", "fix the retry loop"] {
        turn(&mut s, "claude", false, prompt);
        assert!(
            argv().contains("--safe-mode") && !argv().contains("--settings"),
            "{}",
            argv()
        );
    }
}

#[test]
fn the_hook_program_folds_and_fails_without_blocking() {
    let dir = root().join("hook program");
    fs::create_dir_all(&dir).unwrap();
    let run = |limit: &str, input: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ringo"))
            .args(["compaction-hook", "post-tool-fold", "--dir"])
            .arg(&dir)
            .args(["--max-bytes", limit])
            .env("RINGO_CHILD", "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // a run refused for its arguments never reads its input
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        child.wait_with_output().unwrap()
    };
    let payload = serde_json::json!({"tool_name": "Bash", "tool_response":
        {"stdout": "line\n".repeat(500), "stderr": "", "interrupted": false, "isImage": false}});
    let done = run("600", &payload.to_string());
    assert_eq!(done.status.code(), Some(0));
    let answer: serde_json::Value = serde_json::from_slice(&done.stdout).unwrap();
    let new = &answer["hookSpecificOutput"]["updatedToolOutput"];
    assert!(new["stdout"].as_str().unwrap().contains("output folded"), "{answer}");
    for (limit, input) in [("lots", "{}"), ("600", "not json")] {
        let failed = run(limit, input);
        assert_eq!(
            failed.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&failed.stderr)
        );
        assert!(failed.stdout.is_empty());
    }
}

/// A stand-in model server: answers each call with `content` and hands back what it was sent.
fn model(content: &'static str) -> (LocalEndpoint, Receiver<serde_json::Value>) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = LocalEndpoint::parse(&server.local_addr().unwrap().to_string()).unwrap();
    let (seen, requests) = channel();
    std::thread::spawn(move || {
        for stream in server.incoming() {
            let mut reader = BufReader::new(stream.unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some(n) = line.strip_prefix("Content-Length:") {
                    length = n.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let answer = serde_json::json!({"choices": [{"message": {"content": content}}]}).to_string();
            let _ = write!(
                reader.get_mut(),
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                answer.len()
            );
            let _ = seen.send(serde_json::from_slice(&body).unwrap());
        }
    });
    (endpoint, requests)
}

fn extractor(s: &Session, endpoint: LocalEndpoint) -> Extractor {
    Extractor::start(s.dir.clone(), "m".into(), endpoint, Duration::from_secs(10)).unwrap()
}

#[test]
fn the_model_reads_the_reply_alone_of_a_conversation_turn() {
    let r = repo("replies");
    let mut s = session(&r);
    let (endpoint, requests) = model(r#"{"quotes": ["I chose a bounded cache."]}"#);
    s.extractor = Some(extractor(&s, endpoint));
    let sent = || {
        let request = requests.recv_timeout(Duration::from_secs(20)).unwrap();
        request["messages"][1]["content"].as_str().unwrap().to_string()
    };
    let use_codex = |s: &mut Session, name: &str, reply: &str| {
        s.programs.insert(agent("codex"), codex(name, reply));
    };

    use_codex(&mut s, "codex-first", "I chose a bounded cache. Never push to main.");
    turn(&mut s, "codex", false, "Never touch Cargo.lock. Pick a cache.");
    assert_eq!(sent(), "I chose a bounded cache. Never push to main.");

    // another agent's turn, handed the first one's reply with `{#1}`
    let claude = claude("claude-replies");
    s.programs.insert(agent("claude"), claude);
    turn(&mut s, "claude", false, "Check {#1} again");
    assert_eq!(sent(), "done");

    // none of these reaches the model: a copy's turn, a lane's, and one from before /clear
    use_codex(&mut s, "codex-unheard", "Unheard reply here.");
    turn(&mut s, "codex", true, "try it in a copy");
    s.separate = true;
    turn(&mut s, "codex", false, "in my own lane");
    s.separate = false;
    let before = s.launch_agent(agent("codex"), false, "cleared under it").unwrap();
    s.forget();
    wait(&mut s, before);

    s.mode = Mode::Read;
    use_codex(&mut s, "codex-last", "The last reply here.");
    turn(&mut s, "codex", false, "and in read mode");
    assert_eq!(sent(), "The last reply here.");

    let ledger = StateLedger::load(&s.dir);
    assert_eq!(ledger.agent_statements(), [("I chose a bounded cache.".to_string(), 1)]);
    let rules: Vec<&str> = ledger.active_constraints().iter().map(|c| c.text.as_str()).collect();
    assert_eq!(rules, ["Never touch Cargo.lock"], "only what the owner typed is a rule");
}

#[test]
fn a_failed_call_is_a_diagnostic() {
    let r = repo("failing");
    let mut s = session(&r);
    let (endpoint, _requests) = model("no JSON here");
    s.extractor = Some(extractor(&s, endpoint));
    s.programs
        .insert(agent("codex"), codex("codex-failing", "A reply to read."));
    turn(&mut s, "codex", false, "say something");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !s.diagnostics.iter().any(|d| d.source == "slm-delta") {
        assert!(Instant::now() < deadline, "no diagnostic");
        s.pump();
        std::thread::sleep(Duration::from_millis(10));
    }
}
