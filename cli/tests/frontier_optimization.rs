//! Offline integration tests for Track B frontier optimization:
//! - Automatic `ringo_tools` MCP mounting on staged `/task` turns for Claude and Codex
//! - Strict preservation of read-only permissions across Claude, Codex, and Antigravity (`agy`)
//! - Zero MCP overhead on non-task turns
//! - Host-side deterministic `select_read` + validator reuse across turns for all three providers
//! - Activation telemetry persistence (`optimization-telemetry.json` and `usage.jsonl`)

use ringo_cli::{Agent, Mode, Session, Status};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

struct TestDir(PathBuf);
impl TestDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("ringo-frontier-test-{}-{}-{n}", tag, std::process::id()));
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

fn write_fake_agent(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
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
fn claude_read_only_staged_task_mounts_ringo_tools_mcp_preserves_read_only_and_logs_telemetry() {
    let tmp = TestDir::new("claude");
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");
    let home = tmp.path().join("home");
    let bin = tmp.path().join("bin");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&bin).unwrap();

    let args_log = tmp.path().join("claude_args.txt");
    let fake_claude = write_fake_agent(
        &bin,
        "claude",
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$@" > "{}"
read -r _line
printf '%s\n' '{{"type":"system","subtype":"init","session_id":"sess-claude-1","model":"claude-sonnet"}}'
printf '%s\n' '{{"type":"result","subtype":"success","session_id":"sess-claude-1","result":"ok","usage":{{"input_tokens":120,"cache_read_input_tokens":400,"cache_creation_input_tokens":50,"output_tokens":30}}}}'
"#,
            args_log.display()
        ),
    );

    let mut session = Session::with_state_home(&repo, &state, &home).unwrap();
    session.mode = Mode::Read;
    let claude = Agent::from_name("claude").unwrap();
    session.programs.insert(claude, fake_claude);

    // 1. Non-task turn: must stay in --safe-mode and NOT mount ringo_tools.
    let j0 = session.launch_agent(claude, false, "plain question").unwrap();
    wait_for_job(&mut session, j0);
    let args0 = fs::read_to_string(&args_log).unwrap();
    assert!(
        args0.contains("--safe-mode"),
        "non-task turn should stay in --safe-mode: {args0}"
    );
    assert!(
        !args0.contains("ringo_tools"),
        "non-task turn must not mount ringo_tools: {args0}"
    );
    assert!(session.job(j0).unwrap().optimization_telemetry.is_none());

    // 2. Select a persistent task: staged task turn mounts ringo_tools MCP while preserving read-only denies.
    let task = session
        .task_store()
        .unwrap()
        .create("req-claude-1", "Verify MCP mounting and validator reuse")
        .unwrap();
    session.select_task(&task.id).unwrap();

    let j1 = session.launch_agent(claude, false, "inspect task state").unwrap();
    wait_for_job(&mut session, j1);
    assert_eq!(session.job(j1).unwrap().status, Status::Done);
    let args1 = fs::read_to_string(&args_log).unwrap();
    assert!(
        args1.contains("ringo_tools"),
        "staged task turn must mount ringo_tools: {args1}"
    );
    assert!(
        args1.contains("--task") && args1.contains(&task.id),
        "ringo_tools MCP must be bound to the authorized task: {args1}"
    );
    assert!(
        args1.contains("--assignment") && args1.contains("--usage-log"),
        "ringo_tools MCP must be bound to the assignment and usage log: {args1}"
    );
    assert!(
        args1.contains("--strict-mcp-config"),
        "must keep strict MCP isolation: {args1}"
    );
    assert!(args1.contains("mcp__ringo_tools__select_read"));
    assert!(args1.contains("mcp__ringo_tools__batch_read"));
    assert!(
        args1.contains("Bash"),
        "read-only mode must still disallow Bash: {args1}"
    );
    assert!(
        args1.contains("Edit"),
        "read-only mode must still disallow Edit: {args1}"
    );
    assert!(
        args1.contains("Write"),
        "read-only mode must still disallow Write: {args1}"
    );

    let t1 = session
        .job(j1)
        .unwrap()
        .optimization_telemetry
        .as_ref()
        .expect("telemetry on j1");
    assert!(t1.mcp_mounted);
    assert!(t1.assignment_id.is_some());
    assert!(t1.context_delivery_confirmed);
    assert!(t1.tokens_complete);
    assert!(!t1.validator_reused);
    assert!(t1.executed_operations.contains(&"select_read(task_read)".to_string()));
    assert_eq!(t1.tokens.as_ref().map(|tk| tk.total), Some(600));
    assert!(
        session
            .job(j1)
            .unwrap()
            .dir
            .join("optimization-telemetry.json")
            .is_file()
    );

    let usage = fs::read_to_string(state.join("usage.jsonl")).unwrap();
    assert!(
        usage.contains("\"optimization_telemetry\""),
        "usage.jsonl should carry additive telemetry"
    );
    assert!(usage.contains("\"mcp_mounted\":true"));

    // 3. Second turn on the same unchanged task must reuse the validator.
    let j2 = session.launch_agent(claude, false, "follow-up check").unwrap();
    wait_for_job(&mut session, j2);
    assert_eq!(session.job(j2).unwrap().status, Status::Done);
    let t2 = session
        .job(j2)
        .unwrap()
        .optimization_telemetry
        .as_ref()
        .expect("telemetry on j2");
    assert!(t2.validator_reused, "unchanged task on turn 2 must reuse validator");
}

#[test]
fn codex_read_only_staged_task_mounts_ringo_tools_mcp_and_preserves_sandbox() {
    let tmp = TestDir::new("codex");
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");
    let home = tmp.path().join("home");
    let bin = tmp.path().join("bin");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&bin).unwrap();

    let args_log = tmp.path().join("codex_args.txt");
    let fake_codex = write_fake_agent(
        &bin,
        "codex",
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$@" > "{}"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"id":1,"result":{{"userAgent":"codex-cli 0.177.1"}}}}'
      ;;
    *'"method":"thread/start"'*)
      printf '%s\n' '{{"id":2,"result":{{"thread":{{"id":"thr-1"}},"model":"gpt-5.4"}}}}'
      ;;
    *'"method":"turn/start"'*)
      printf '%s\n' '{{"id":3,"result":{{"turn":{{"id":"turn-1"}}}}}}'
      printf '%s\n' '{{"method":"item/agentMessage/delta","params":{{"delta":"ok"}}}}'
      printf '%s\n' '{{"method":"item/completed","params":{{"threadId":"thr-1","item":{{"type":"agentMessage","text":"ok"}}}}}}'
      printf '%s\n' '{{"method":"thread/tokenUsage/updated","params":{{"tokenUsage":{{"total":{{"inputTokens":200,"cachedInputTokens":100,"outputTokens":20}}}}}}}}'
      printf '%s\n' '{{"method":"turn/completed","params":{{"turn":{{"id":"turn-1","status":"completed"}}}}}}'
      exit 0
      ;;
  esac
done
"#,
            args_log.display()
        ),
    );

    let mut session = Session::with_state_home(&repo, &state, &home).unwrap();
    session.mode = Mode::Read;
    let codex = Agent::from_name("codex").unwrap();
    session.programs.insert(codex, fake_codex);

    let task = session
        .task_store()
        .unwrap()
        .create("req-codex-1", "Verify Codex MCP mount in read-only sandbox")
        .unwrap();
    session.select_task(&task.id).unwrap();

    let j1 = session.launch_agent(codex, false, "inspect task").unwrap();
    wait_for_job(&mut session, j1);
    assert_eq!(session.job(j1).unwrap().status, Status::Done);
    let args1 = fs::read_to_string(&args_log).unwrap();
    assert!(
        args1.contains("mcp_servers.ringo_tools.command="),
        "Codex must mount ringo_tools: {args1}"
    );
    assert!(args1.contains("mcp_servers.ringo_tools.default_tools_approval_mode=\"approve\""));
    let t1 = session
        .job(j1)
        .unwrap()
        .optimization_telemetry
        .as_ref()
        .expect("telemetry on codex");
    assert!(t1.mcp_mounted);
    assert_eq!(t1.mode, "read");
    assert!(t1.executed_operations.contains(&"select_read(task_read)".to_string()));
}

#[test]
fn agy_read_only_staged_task_keeps_mcp_denied_and_uses_host_orchestrator() {
    let tmp = TestDir::new("agy");
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");
    let home = tmp.path().join("home");
    let bin = tmp.path().join("bin");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&bin).unwrap();

    let args_log = tmp.path().join("agy_args.txt");
    let fake_agy = write_fake_agent(
        &bin,
        "agy",
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$@" > "{}"
read -r _line
printf '%s\n' '{{"event":"init","conversation_id":"agy-1"}}'
printf '%s\n' '{{"event":"result","result":{{"status":"SUCCESS","response":"ok","usage":{{"input_tokens":80,"cache_read_tokens":20,"output_tokens":15}}}}}}'
"#,
            args_log.display()
        ),
    );

    let mut session = Session::with_state_home(&repo, &state, &home).unwrap();
    session.mode = Mode::Read;
    let agy = Agent::from_name("agy").unwrap();
    session.programs.insert(agy, fake_agy);

    let task = session
        .task_store()
        .unwrap()
        .create(
            "req-agy-1",
            "Verify host orchestration without weakening Agy read-only deny rules",
        )
        .unwrap();
    session.select_task(&task.id).unwrap();

    let j1 = session.launch_agent(agy, false, "inspect task").unwrap();
    wait_for_job(&mut session, j1);
    assert_eq!(session.job(j1).unwrap().status, Status::Done);
    let args1 = fs::read_to_string(&args_log).unwrap();
    assert!(
        !args1.contains("ringo_tools"),
        "read-only agy must not mount MCP: {args1}"
    );
    let t1 = session
        .job(j1)
        .unwrap()
        .optimization_telemetry
        .as_ref()
        .expect("telemetry on agy");
    assert!(!t1.mcp_mounted);
    assert_eq!(t1.mcp_mount_reason, "read_only_agy_host_orchestrated");
    assert!(t1.context_delivery_confirmed);
    assert!(t1.tokens_complete);
    assert!(t1.executed_operations.contains(&"select_read(task_read)".to_string()));
    assert_eq!(t1.tokens.as_ref().map(|tk| tk.total), Some(115));
}

#[test]
fn failed_turn_leaves_context_delivery_unconfirmed_and_marks_tokens_incomplete() {
    let tmp = TestDir::new("fail");
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");
    let home = tmp.path().join("home");
    let bin = tmp.path().join("bin");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&bin).unwrap();

    // Fake claude exits immediately with error before reading input or reporting tokens.
    let fake_claude = write_fake_agent(&bin, "claude", "#!/bin/sh\necho 'auth error' >&2\nexit 1\n");
    let mut session = Session::with_state_home(&repo, &state, &home).unwrap();
    session.mode = Mode::Read;
    let claude = Agent::from_name("claude").unwrap();
    session.programs.insert(claude, fake_claude);

    let task = session
        .task_store()
        .unwrap()
        .create("req-fail-1", "Confirm unacknowledged delivery on crash")
        .unwrap();
    session.select_task(&task.id).unwrap();

    let j1 = session.launch_agent(claude, false, "inspect task").unwrap();
    wait_for_job(&mut session, j1);
    assert!(matches!(session.job(j1).unwrap().status, Status::Failed(_)));
    let t1 = session
        .job(j1)
        .unwrap()
        .optimization_telemetry
        .as_ref()
        .expect("telemetry on failed turn");
    assert!(!t1.context_delivery_confirmed);
    assert_eq!(t1.context_delivery_reason, "failed_before_delivery");
    assert!(!t1.tokens_complete);
}
