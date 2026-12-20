//! Frontier-parity gate tests for Slice 7 (`feat/local-model-perf`).
//!
//! Verifies that local-model optimizations remain strictly isolated to `local_agent.rs` and
//! never alter Claude, Codex, or Antigravity (agy) agent specs, argv, or prompt bytes.

use ringo_cli::{Adapter, Agent, Mode, Session, Status};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

struct TestDir(PathBuf);
impl TestDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("ringo-parity-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_fake_agent(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    let status = std::process::Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .arg("--edition=2024")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/frontier_provider.rs"))
        .arg("-o")
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success(), "could not compile provider fixture");
    path
}

fn wait_for_job(session: &mut Session, id: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        session.pump();
        if !session.job(id).unwrap().running() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("job #{id} did not finish in time");
}

#[test]
fn frontier_agent_specs_and_adapters_are_unchanged() {
    let claude = Agent::from_name("claude").expect("claude agent");
    assert_eq!(claude.name(), "claude");
    assert_eq!(claude.spec().adapter, Adapter::Claude);
    assert_eq!(claude.spec().program, "claude");

    let codex = Agent::from_name("codex").expect("codex agent");
    assert_eq!(codex.name(), "codex");
    assert_eq!(codex.spec().adapter, Adapter::Codex);
    assert_eq!(codex.spec().program, "codex");

    let agy = Agent::from_name("agy").expect("agy agent");
    assert_eq!(agy.name(), "agy");
    assert_eq!(agy.spec().adapter, Adapter::Agy);
}

#[test]
fn frontier_claude_argv_and_prompt_bytes_contain_no_local_injections() {
    let tmp = TestDir::new("claude-bytes");
    let (repo, state, home, bin) = (
        tmp.path().join("repo"),
        tmp.path().join("state"),
        tmp.path().join("home"),
        tmp.path().join("bin"),
    );
    for dir in [&repo, &state, &home, &bin] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(repo.join("calc.py"), "def f(x):\n    return x + 1\n").unwrap();

    let log = tmp.path().join("claude.log");
    let fake_claude = write_fake_agent(&bin, "logging");
    let mut session = Session::with_state_home(&repo, &state, &home).unwrap();
    session.mode = Mode::Read;
    session.gateway_orchestrator = false;
    session.tools_mcp = false;
    let claude = Agent::from_name("claude").unwrap();
    session.programs.insert(claude, fake_claude);

    let prompt = "Inspect calc.py and tell me what f(2) returns.";
    let id = session.launch_agent(claude, false, prompt).unwrap();
    wait_for_job(&mut session, id);
    assert_eq!(session.job(id).unwrap().status, Status::Done);

    let raw_log = fs::read_to_string(&log).unwrap();
    // Argv must be standard Claude read-mode argv with zero local-worker flags.
    assert!(raw_log.contains("ARG --safe-mode"), "{raw_log}");
    assert!(!raw_log.contains("local-worker"), "{raw_log}");
    // Prompt bytes sent on stdin must be exact, with zero local preloading or reminder tags.
    let sent: Vec<String> = raw_log
        .lines()
        .filter_map(|l| l.strip_prefix("STDIN "))
        .map(|line| {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            let content = &v["message"]["content"];
            match content.as_str() {
                Some(t) => t.to_string(),
                None => content[0]["text"].as_str().unwrap_or_default().to_string(),
            }
        })
        .collect();
    assert_eq!(sent, vec![prompt.to_string()]);
    assert!(!sent[0].contains("preloaded_file_"));
    assert!(!sent[0].contains("[ringo:preloaded]"));
    assert!(!sent[0].contains("[ringo:reminder]"));
}

#[test]
fn frontier_codex_and_agy_argv_contain_no_local_injections() {
    for (name, log_name) in [("codex", "codex_args.txt"), ("agy", "agy_args.txt")] {
        let tmp = TestDir::new(name);
        let (repo, state, home, bin) = (
            tmp.path().join("repo"),
            tmp.path().join("state"),
            tmp.path().join("home"),
            tmp.path().join("bin"),
        );
        for dir in [&repo, &state, &home, &bin] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(repo.join("calc.py"), "def f(x):\n    return x + 1\n").unwrap();

        let args_log = tmp.path().join(log_name);
        let fake = write_fake_agent(&bin, name);
        let mut session = Session::with_state_home(&repo, &state, &home).unwrap();
        session.mode = Mode::Read;
        session.gateway_orchestrator = false;
        session.tools_mcp = false;
        let agent = Agent::from_name(name).unwrap();
        session.programs.insert(agent, fake);

        let prompt = "Inspect calc.py and tell me what f(2) returns.";
        let id = session.launch_agent(agent, false, prompt).unwrap();
        wait_for_job(&mut session, id);
        assert_eq!(session.job(id).unwrap().status, Status::Done);

        let args = fs::read_to_string(&args_log).unwrap();
        assert!(!args.contains("local-worker"), "{name}: {args}");
        assert!(!args.contains("preloaded_file_"), "{name}: {args}");
        assert!(!args.contains("[ringo:reminder]"), "{name}: {args}");
        assert!(!args.contains("--raw-user-prompt"), "{name}: {args}");

        // The prompt the agent got is the owner's message, byte for byte: Codex's turn/start text input, agy's one
        // stream-json stdin message.
        let stdin = fs::read_to_string(tmp.path().join(format!("{name}_stdin.txt"))).unwrap();
        let mut texts = Vec::new();
        for line in stdin.lines() {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            if name == "codex" && v["method"] != "turn/start" {
                continue;
            }
            collect_strings(&v, &mut texts);
        }
        assert!(
            texts.iter().any(|t| t == prompt),
            "{name}: the prompt was not sent as is: {stdin}"
        );
        for t in &texts {
            assert!(
                !t.contains("[ringo:preloaded]") && !t.contains("[ringo:reminder]"),
                "{name}: {t}"
            );
        }
    }
}

/// Every string in a JSON value, depth first.
fn collect_strings(v: &serde_json::Value, out: &mut Vec<String>) {
    match v {
        serde_json::Value::String(s) => out.push(s.clone()),
        serde_json::Value::Array(a) => a.iter().for_each(|x| collect_strings(x, out)),
        serde_json::Value::Object(o) => o.values().for_each(|x| collect_strings(x, out)),
        _ => {}
    }
}
