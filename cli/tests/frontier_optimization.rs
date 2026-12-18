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
    let assignment_id = t1.assignment_id.clone();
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
    assert!(t2.context_delivery_confirmed);
    assert_eq!(t2.assignment_id, assignment_id);
    assert!(t2.mcp_mounted);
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
    assert!(!t1.provider_activity_observed);
    assert_eq!(t1.context_delivery_reason, "failed_before_delivery");
    assert!(!t1.tokens_complete);
}

#[test]
fn rust_context_retains_transitive_deps_inside_base_spans_and_oversized_excerpt() {
    let mut rows = vec!["def leaf():".to_string(), "    return 42".to_string()];
    for i in 0..300 {
        rows.push(format!("x_{i} = {i}"));
    }
    rows.push("def mid():".to_string());
    rows.push("    return leaf()".to_string());
    rows.push("def entry():".to_string());
    rows.push("    return mid()".to_string());

    let point = rows.len() as u64;
    let points = std::collections::BTreeSet::from([point]);
    for width in [5_i64, 20_i64] {
        let base = ringo_cli::rt::context::spans_around(rows.len() as i64, &points, width);
        let (deps, expand) = ringo_cli::rt::context::resolve_intra_file_dependencies("app.py", &rows, &points, &base);
        assert!(!expand, "width={width} should not escalate");
        assert!(
            deps.iter().any(|&(a, _)| a == 1),
            "width={width} must retain leaf() via already-displayed mid(): {deps:?}"
        );
    }

    let mut huge_rows = vec!["def huge_helper(x):".to_string()];
    for i in 0..135 {
        huge_rows.push(format!("    x += {i}"));
    }
    huge_rows.push("    return x".to_string());
    for i in 0..200 {
        huge_rows.push(format!("pad_{i} = {i}"));
    }
    huge_rows.push("def caller(v):".to_string());
    huge_rows.push("    return huge_helper(v)".to_string());
    let h_points = std::collections::BTreeSet::from([huge_rows.len() as u64]);
    let h_base = ringo_cli::rt::context::spans_around(huge_rows.len() as i64, &h_points, 5);
    let (h_deps, h_expand) =
        ringo_cli::rt::context::resolve_intra_file_dependencies("huge.py", &huge_rows, &h_points, &h_base);
    assert!(h_expand);
    assert!(!h_deps.is_empty(), "oversized definition must retain bounded excerpt");
    assert_eq!(h_deps[0].0, 1);
}

#[test]
fn scoped_gateway_enforces_assignment_grant_and_fails_closed_on_invalid_scope() {
    use ringo_cli::gateway::{GATEWAY_PROTOCOL, Gateway, GatewayScope, mcp};
    use ringo_cli::task::{ArtifactRef, RepositoryBinding, TaskStore, TaskUpdate};
    use ringo_cli::task_assignment::{AssignmentStore, ContextPolicy, Section};
    use serde_json::{Value, json};
    use std::io::Cursor;

    let tmp = TestDir::new("scoped-gw");
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("allowed.txt"), "allowed secret").unwrap();
    fs::write(repo.join("later.txt"), "later secret").unwrap();

    let binding = RepositoryBinding {
        path: fs::canonicalize(&repo).unwrap(),
        git: false,
    };
    let tasks = TaskStore::new(&state, binding.path.clone(), binding.git).unwrap();
    let task1 = tasks.create("req-scope-1", "Scoped task").unwrap();
    let task1 = tasks
        .update(
            &task1.id,
            task1.revision,
            "add-allowed",
            TaskUpdate::AddArtifact(ArtifactRef {
                reference: "allowed.txt".into(),
                identity: None,
            }),
        )
        .unwrap();
    let task2 = tasks.create("req-scope-2", "Other task").unwrap();

    let assignments = AssignmentStore::new(&state, &binding).unwrap();
    let full = assignments
        .prepare(&task1, "claude", None, ContextPolicy::bounded())
        .unwrap()
        .unwrap();
    let allowed_id = match full.manifest.required.artifacts.as_ref().unwrap() {
        Section::Complete(rs) => rs[0].evidence_id.clone().unwrap(),
        _ => panic!("expected complete artifacts"),
    };

    // Register a second artifact AFTER `full` was prepared so it is NOT in `full`'s grant.
    let task1_later = tasks
        .update(
            &task1.id,
            task1.revision,
            "add-later",
            TaskUpdate::AddArtifact(ArtifactRef {
                reference: "later.txt".into(),
                identity: None,
            }),
        )
        .unwrap();
    let later_asgn = assignments
        .prepare(&task1_later, "claude", None, ContextPolicy::bounded())
        .unwrap()
        .unwrap();
    let later_id = match later_asgn.manifest.required.artifacts.as_ref().unwrap() {
        Section::Complete(rs) => rs
            .iter()
            .find(|r| r.reference == "later.txt")
            .unwrap()
            .evidence_id
            .clone()
            .unwrap(),
        _ => panic!("expected complete artifacts"),
    };

    // 1. Fail closed on unknown assignment or mismatched (task, assignment).
    assert!(
        Gateway::new_scoped(
            &state,
            &binding,
            GatewayScope {
                task_id: None,
                assignment_id: Some("a-000000000000000000000000".into()),
            },
        )
        .is_err()
    );
    assert!(
        Gateway::new_scoped(
            &state,
            &binding,
            GatewayScope {
                task_id: Some(task2.id.clone()),
                assignment_id: Some(full.manifest.assignment_id.clone()),
            },
        )
        .is_err()
    );

    // 2. Assignment-only scope resolves its authorized task_id automatically.
    let scoped = Gateway::new_scoped(
        &state,
        &binding,
        GatewayScope {
            task_id: None,
            assignment_id: Some(full.manifest.assignment_id.clone()),
        },
    )
    .unwrap();
    assert_eq!(scoped.scope().task_id.as_deref(), Some(task1.id.as_str()));

    // 3. Gateway enforces assignment grant on evidence_read AND batch_read even when caller omits assignment_id!
    let ok_read = scoped.dispatch(&json!({
        "protocol": GATEWAY_PROTOCOL,
        "request_id": "r1",
        "op": "evidence_read",
        "params": {"evidence_id": allowed_id}
    }));
    assert_eq!(ok_read["ok"], json!(true));
    assert_eq!(ok_read["result"]["content"], json!("allowed secret"));

    let denied_read = scoped.dispatch(&json!({
        "protocol": GATEWAY_PROTOCOL,
        "request_id": "r2",
        "op": "evidence_read",
        "params": {"evidence_id": later_id}
    }));
    assert_eq!(denied_read["ok"], json!(false));
    assert_eq!(denied_read["error"]["code"], json!("unknown_evidence"));

    let batch = scoped.dispatch(&json!({
        "protocol": GATEWAY_PROTOCOL,
        "request_id": "r3",
        "op": "batch_read",
        "params": {"steps": [
            {"tool": "evidence_read", "params": {"evidence_id": allowed_id}},
            {"tool": "evidence_read", "params": {"evidence_id": later_id}},
            {"tool": "task_read", "params": {"task_id": task2.id}}
        ]}
    }));
    assert_eq!(batch["ok"], json!(true));
    let steps = batch["result"]["results"].as_array().unwrap();
    assert_eq!(steps[0]["status"], json!("ok"));
    assert_eq!(steps[1]["status"], json!("error"));
    assert_eq!(steps[1]["error"]["code"], json!("unknown_evidence"));
    assert_eq!(steps[2]["status"], json!("error"));
    assert_eq!(steps[2]["error"]["code"], json!("unauthorized_task_scope"));

    // 4. MCP select_read over the scoped gateway also enforces the assignment grant.
    let mcp_binding = mcp::McpBinding {
        task_id: scoped.scope().task_id.clone(),
        assignment_id: scoped.scope().assignment_id.clone(),
        usage_log: None,
    };
    let reqs = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
            "name": "select_read",
            "arguments": {"evidence_id": allowed_id, "offset": 0}
        }}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "select_read",
            "arguments": {"evidence_id": later_id, "offset": 0}
        }}),
    ];
    let input = reqs.iter().map(|r| format!("{r}\n")).collect::<String>();
    let mut out = Vec::new();
    mcp::serve_mcp_bound(&scoped, &mcp_binding, Cursor::new(input), &mut out).unwrap();
    let replies: Vec<Value> = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(replies[0]["result"]["isError"], json!(false));
    assert_eq!(replies[1]["result"]["isError"], json!(true));
    assert!(
        replies[1]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("unknown_evidence")
    );
}

#[test]
fn validator_requires_confirmed_delivery_and_thread_continuity_and_scoped_gateway_fails_closed() {
    use ringo_cli::gateway::{GATEWAY_PROTOCOL, Gateway, GatewayScope};
    use ringo_cli::task::{RepositoryBinding, TaskStore};
    use serde_json::json;

    let tmp = TestDir::new("val-continuity");
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");
    let home = tmp.path().join("home");
    let bin = tmp.path().join("bin");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&bin).unwrap();

    // Fake claude that fails on turn 1 (marker absent) and succeeds on turns 2+.
    let marker = tmp.path().join("turn_counter");
    let fake_claude = write_fake_agent(
        &bin,
        "claude",
        &format!(
            r#"#!/bin/sh
if [ ! -f "{0}" ]; then
  touch "{0}"
  echo 'transient error' >&2
  exit 1
fi
read -r _line
printf '%s\n' '{{"type":"system","subtype":"init","session_id":"sess-cont-1","model":"claude-sonnet"}}'
printf '%s\n' '{{"type":"result","subtype":"success","session_id":"sess-cont-1","result":"ok","usage":{{"input_tokens":100,"cache_read_input_tokens":50,"cache_creation_input_tokens":0,"output_tokens":20}}}}'
"#,
            marker.display()
        ),
    );

    let mut session = Session::with_state_home(&repo, &state, &home).unwrap();
    session.mode = Mode::Read;
    let claude = Agent::from_name("claude").unwrap();
    session.programs.insert(claude, fake_claude);

    let task = session
        .task_store()
        .unwrap()
        .create("req-cont-1", "Verify validator continuity and scope enforcement")
        .unwrap();
    let task2 = session
        .task_store()
        .unwrap()
        .create("req-cont-2", "Unrelated task")
        .unwrap();
    session.select_task(&task.id).unwrap();

    // Turn 1 fails before delivery -> must NOT persist a validator.
    let j1 = session.launch_agent(claude, false, "inspect task").unwrap();
    wait_for_job(&mut session, j1);
    assert!(matches!(session.job(j1).unwrap().status, Status::Failed(_)));
    let t1 = session.job(j1).unwrap().optimization_telemetry.as_ref().unwrap();
    assert!(!t1.context_delivery_confirmed);

    // Turn 2 succeeds -> must NOT reuse unconfirmed validator from Turn 1.
    let j2 = session.launch_agent(claude, false, "inspect task").unwrap();
    wait_for_job(&mut session, j2);
    assert_eq!(session.job(j2).unwrap().status, Status::Done);
    let t2 = session.job(j2).unwrap().optimization_telemetry.as_ref().unwrap();
    assert!(!t2.validator_reused, "must not reuse validator from failed Turn 1");
    assert!(t2.context_delivery_confirmed);

    // Turn 3 on the same thread reuses the confirmed validator.
    let j3 = session.launch_agent(claude, false, "follow-up check").unwrap();
    wait_for_job(&mut session, j3);
    assert_eq!(session.job(j3).unwrap().status, Status::Done);
    let t3 = session.job(j3).unwrap().optimization_telemetry.as_ref().unwrap();
    assert!(
        t3.validator_reused,
        "same thread after confirmed delivery reuses validator"
    );

    // Resetting the thread (`start_over`) invalidates validator reuse on Turn 4.
    session.start_over(claude);
    let j4 = session.launch_agent(claude, false, "follow-up check").unwrap();
    wait_for_job(&mut session, j4);
    assert_eq!(session.job(j4).unwrap().status, Status::Done);
    let t4 = session.job(j4).unwrap().optimization_telemetry.as_ref().unwrap();
    assert!(
        !t4.validator_reused,
        "fresh thread after start_over must not reuse validator"
    );

    // Verify Gateway::new_scoped fails closed on unknown assignment and enforces task scope in task_read & batch_read.
    let binding = RepositoryBinding {
        path: fs::canonicalize(&repo).unwrap(),
        git: false,
    };
    let _ = TaskStore::new(&state, binding.path.clone(), binding.git).unwrap();
    assert!(
        Gateway::new_scoped(
            &state,
            &binding,
            GatewayScope {
                task_id: None,
                assignment_id: Some("a-000000000000000000000000".into()),
            },
        )
        .is_err()
    );
    let scoped = Gateway::new_scoped(
        &state,
        &binding,
        GatewayScope {
            task_id: Some(task.id.clone()),
            assignment_id: None,
        },
    )
    .unwrap();
    let denied = scoped.dispatch(&json!({
        "protocol": GATEWAY_PROTOCOL,
        "request_id": "scope-deny",
        "op": "task_read",
        "params": {"task_id": task2.id}
    }));
    assert_eq!(denied["ok"], json!(false));
    assert_eq!(denied["error"]["code"], json!("unauthorized_task_scope"));
    let batch = scoped.dispatch(&json!({
        "protocol": GATEWAY_PROTOCOL,
        "request_id": "scope-batch",
        "op": "batch_read",
        "params": {"steps": [
            {"tool": "task_read", "params": {"task_id": task.id}},
            {"tool": "task_read", "params": {"task_id": task2.id}}
        ]}
    }));
    assert_eq!(batch["ok"], json!(true));
    let steps = batch["result"]["results"].as_array().unwrap();
    assert_eq!(steps[0]["status"], json!("ok"));
    assert_eq!(steps[1]["status"], json!("error"));
    assert_eq!(steps[1]["error"]["code"], json!("unauthorized_task_scope"));
}
