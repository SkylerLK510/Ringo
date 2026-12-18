//! Offline integration tests for Track B frontier optimization, which is opt-in and off by default:
//! - Off: a task turn keeps main's argv (`--safe-mode`), MCP list, prompt bytes and assignment text, and writes no
//!   telemetry
//! - On: `ringo_tools` MCP mounting on staged `/task` turns for Claude and Codex
//! - Strict preservation of read-only permissions across Claude, Codex, and Antigravity (`agy`)
//! - Zero MCP overhead on non-task turns
//! - Host-side deterministic `select_read` + validator reuse across turns for all three providers
//! - Activation telemetry persistence (`optimization-telemetry.json` and `usage.jsonl`)

// The fake agents are POSIX shell scripts, so these tests run on unix only.
#![cfg(unix)]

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
    // Track B is opt-in (`RINGO_GATEWAY_ORCHESTRATOR=1`, `RINGO_TOOLS_MCP=1`): this test turns both parts on.
    session.gateway_orchestrator = true;
    session.tools_mcp = true;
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
    // Priced with Claude's weights: 120 fresh + 400 cache reads at 0.05 + 50 cache writes at 2.0 = 240 fresh tokens.
    assert_eq!(t1.tokens.as_ref().map(|tk| tk.priced_input_permille), Some(240_000));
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
    // Track B is opt-in (`RINGO_GATEWAY_ORCHESTRATOR=1`, `RINGO_TOOLS_MCP=1`): this test turns both parts on.
    session.gateway_orchestrator = true;
    session.tools_mcp = true;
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
    // Track B is opt-in (`RINGO_GATEWAY_ORCHESTRATOR=1`, `RINGO_TOOLS_MCP=1`): this test turns both parts on.
    session.gateway_orchestrator = true;
    session.tools_mcp = true;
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
    // Track B is opt-in (`RINGO_GATEWAY_ORCHESTRATOR=1`, `RINGO_TOOLS_MCP=1`): this test turns both parts on.
    session.gateway_orchestrator = true;
    session.tools_mcp = true;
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
        let (deps, cut) = ringo_cli::rt::context::resolve_intra_file_dependencies("app.py", &rows, &points, &base);
        assert!(!cut, "width={width} cut nothing");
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
    let (h_deps, h_cut) =
        ringo_cli::rt::context::resolve_intra_file_dependencies("huge.py", &huge_rows, &h_points, &h_base);
    assert!(h_cut, "an oversized definition is reported as cut");
    assert_eq!(
        h_deps,
        vec![(1, ringo_cli::rt::context::DEP_EXPAND_MAX_LINES)],
        "an oversized definition keeps its bounded excerpt"
    );
    // The excerpt stays a window: the file is not sent whole.
    let (body, _) = ringo_cli::rt::context::changed_windows_with_deps("huge.py", &huge_rows, &h_points, 5, true);
    assert!(
        body.contains("    x += 118\n") && !body.contains("    x += 119\n"),
        "{body}"
    );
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
    // Track B is opt-in (`RINGO_GATEWAY_ORCHESTRATOR=1`, `RINGO_TOOLS_MCP=1`): this test turns both parts on.
    session.gateway_orchestrator = true;
    session.tools_mcp = true;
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

/// A persistent fake Claude: each launch's arguments, then each stdin line, appended to `log`; one result per line.
fn logging_claude(bin: &Path, log: &Path) -> PathBuf {
    write_fake_agent(
        bin,
        "claude",
        &format!(
            r#"#!/bin/sh
printf '=== launch\n' >> "{l}"
printf 'ARG %s\n' "$@" >> "{l}"
while IFS= read -r line; do
  printf 'STDIN %s\n' "$line" >> "{l}"
  printf '%s\n' '{{"type":"system","subtype":"init","session_id":"sess-b","model":"claude-sonnet"}}'
  printf '%s\n' '{{"type":"result","subtype":"success","session_id":"sess-b","result":"ok","usage":{{"input_tokens":100,"cache_read_input_tokens":50,"cache_creation_input_tokens":0,"output_tokens":20}}}}'
done
"#,
            l = log.display()
        ),
    )
}

/// The arguments of every turn process the fake was launched as (the `--version` probe left out), in order.
fn turn_launches(log: &Path) -> Vec<Vec<String>> {
    let text = fs::read_to_string(log).unwrap_or_default();
    text.split("=== launch\n")
        .skip(1)
        .map(|launch| {
            launch
                .lines()
                .filter_map(|l| l.strip_prefix("ARG "))
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .filter(|args| args.first().map(String::as_str) != Some("--version"))
        .collect()
}

/// The text of every user message the fake read, in order.
fn sent_texts(log: &Path) -> Vec<String> {
    fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.strip_prefix("STDIN "))
        .map(|line| {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            let content = &v["message"]["content"];
            match content.as_str() {
                Some(text) => text.to_string(),
                None => content[0]["text"].as_str().unwrap_or_default().to_string(),
            }
        })
        .collect()
}

const ASSIGNMENT_END: &str = "End of Ringo task assignment. The owner's new message follows separately.\n";

struct TrackBFixture {
    _tmp: TestDir,
    state: PathBuf,
    repo: PathBuf,
    log: PathBuf,
    session: Session,
    claude: Agent,
}

fn track_b_fixture(tag: &str) -> TrackBFixture {
    let tmp = TestDir::new(tag);
    let (repo, state, home, bin) = (
        tmp.path().join("repo"),
        tmp.path().join("state"),
        tmp.path().join("home"),
        tmp.path().join("bin"),
    );
    for dir in [&repo, &state, &home, &bin] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(repo.join("notes.md"), "NOTES_MARKER the billing notes\n").unwrap();
    fs::write(repo.join("other.md"), "OTHER_MARKER a second file\n").unwrap();
    let log = tmp.path().join("claude.log");
    let fake = logging_claude(&bin, &log);
    let mut session = Session::with_state_home(&repo, &state, &home).unwrap();
    session.mode = Mode::Read;
    let claude = Agent::from_name("claude").unwrap();
    session.programs.insert(claude, fake);
    TrackBFixture {
        _tmp: tmp,
        state,
        repo,
        log,
        session,
        claude,
    }
}

fn select_task_with_notes(session: &mut Session) -> ringo_cli::task::Task {
    use ringo_cli::task::{ArtifactRef, TaskUpdate};
    let store = session.task_store().unwrap();
    let task = store.create("req-track-b", "Check the billing notes").unwrap();
    let task = store
        .update(
            &task.id,
            task.revision,
            "add-notes",
            TaskUpdate::AddArtifact(ArtifactRef {
                reference: "notes.md".into(),
                identity: None,
            }),
        )
        .unwrap();
    session.select_task(&task.id).unwrap();
    task
}

fn run_turn(session: &mut Session, agent: Agent, prompt: &str) -> usize {
    let id = session.launch_agent(agent, false, prompt).unwrap();
    wait_for_job(session, id);
    assert_eq!(session.job(id).unwrap().status, Status::Done);
    id
}

#[test]
fn track_b_is_off_by_default_and_a_task_turn_keeps_mains_argv_prompt_and_files() {
    let mut f = track_b_fixture("default-off");
    // With neither variable set (`track_b_env_flags_are_opt_in` checks the variables themselves), both parts are off.
    if std::env::var_os("RINGO_GATEWAY_ORCHESTRATOR").is_none() && std::env::var_os("RINGO_TOOLS_MCP").is_none() {
        assert!(!f.session.gateway_orchestrator && !f.session.tools_mcp);
    }
    f.session.gateway_orchestrator = false;
    f.session.tools_mcp = false;
    let claude = f.claude;

    let plain = run_turn(&mut f.session, claude, "plain question");
    select_task_with_notes(&mut f.session);
    let first = run_turn(&mut f.session, claude, "inspect notes.md");
    let follow = run_turn(&mut f.session, claude, "follow-up check on notes");

    // One turn process for all three turns: a task turn changes no argument, so the warm process is reused, and it
    // is main's Read-mode launch: safe mode, no MCP server, no Ringo tool.
    let launches = turn_launches(&f.log);
    assert_eq!(launches.len(), 1, "{launches:?}");
    let args = launches[0].join("\n");
    assert!(args.contains("--safe-mode"), "{args}");
    for absent in ["--mcp-config", "--strict-mcp-config", "ringo_tools", "--allowedTools"] {
        assert!(!args.contains(absent), "{absent} in {args}");
    }

    // Prompt bytes: main's assignment then the owner's message on the task turn, the message alone after it.
    let sent = sent_texts(&f.log);
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0], "plain question");
    let assignment = sent[1]
        .strip_suffix("\n\ninspect notes.md")
        .expect("the message follows the assignment");
    assert!(assignment.starts_with("RINGO TASK ASSIGNMENT\n"), "{assignment}");
    assert!(assignment.ends_with(ASSIGNMENT_END), "{assignment}");
    assert_eq!(sent[2], "follow-up check on notes");
    // main's assignment renderer (version 2): select_read is not advertised, it stays opt-in discovery (#164)
    assert!(assignment.contains(
        "(`ringo tools`: discover, task_read, evidence_read, evidence_search, batch_read). Evidence IDs name \
         immutable snapshots, never file paths; a search covers one snapshot, and no match there means only that. A \
         read-only batch makes no model calls."
    ));
    assert!(!assignment.contains("select_read"));
    assert!(sent.iter().all(|s| !s.contains("RINGO REFERENCE MATERIAL")));

    // No telemetry anywhere.
    for id in [plain, first, follow] {
        let job = f.session.job(id).unwrap();
        assert!(job.optimization_telemetry.is_none());
        assert!(!job.dir.join("optimization-telemetry.json").exists());
        assert!(!job.dir.join("mcp-usage.jsonl").exists());
    }
    let usage = fs::read_to_string(f.state.join("usage.jsonl")).unwrap();
    assert!(!usage.contains("optimization_telemetry"));
    assert!(f.repo.join("notes.md").is_file());
}

#[test]
fn track_b_default_off_codex_task_turn_mounts_no_ringo_tools() {
    let tmp = TestDir::new("codex-off");
    let (repo, state, home, bin) = (
        tmp.path().join("repo"),
        tmp.path().join("state"),
        tmp.path().join("home"),
        tmp.path().join("bin"),
    );
    for dir in [&repo, &state, &home, &bin] {
        fs::create_dir_all(dir).unwrap();
    }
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
    session.gateway_orchestrator = false;
    session.tools_mcp = false;
    let codex = Agent::from_name("codex").unwrap();
    session.programs.insert(codex, fake_codex);
    let task = session
        .task_store()
        .unwrap()
        .create("req-codex-off", "Codex default")
        .unwrap();
    session.select_task(&task.id).unwrap();
    let id = run_turn(&mut session, codex, "inspect task");
    let args = fs::read_to_string(&args_log).unwrap();
    assert!(!args.contains("ringo_tools"), "{args}");
    assert!(session.job(id).unwrap().optimization_telemetry.is_none());
}

#[test]
fn track_b_tools_mcp_alone_mounts_tools_and_injects_nothing() {
    let mut f = track_b_fixture("tools-only");
    f.session.gateway_orchestrator = false;
    f.session.tools_mcp = true;
    let claude = f.claude;
    select_task_with_notes(&mut f.session);
    let id = run_turn(&mut f.session, claude, "inspect notes.md");
    let launches = turn_launches(&f.log);
    let args = launches.last().unwrap().join("\n");
    assert!(
        args.contains("ringo_tools") && args.contains("mcp__ringo_tools__select_read"),
        "{args}"
    );
    assert!(!args.contains("--safe-mode"), "{args}");
    let sent = sent_texts(&f.log);
    assert!(!sent[0].contains("RINGO REFERENCE MATERIAL"));
    let t = f.session.job(id).unwrap().optimization_telemetry.clone().unwrap();
    assert!(t.mcp_mounted);
    assert_eq!(t.fallbacks, ["orchestrator_off"]);
    assert!(t.executed_operations.is_empty() && t.delivered_evidence.is_empty());
}

#[test]
fn track_b_orchestrator_alone_delivers_on_the_first_turn_once_per_thread() {
    use ringo_cli::task::{ArtifactRef, TaskUpdate};
    let mut f = track_b_fixture("orchestrator-only");
    f.session.gateway_orchestrator = true;
    f.session.tools_mcp = false;
    let claude = f.claude;
    let task = select_task_with_notes(&mut f.session);

    // The turn that first carries the artifact gets it: orchestration runs after the assignment is published.
    let first = run_turn(&mut f.session, claude, "inspect notes.md");
    let launches = turn_launches(&f.log);
    let args = launches.last().unwrap().join("\n");
    assert!(args.contains("--safe-mode") && !args.contains("ringo_tools"), "{args}");
    let sent = sent_texts(&f.log);
    let (block, rest) = sent[0]
        .split_once("RINGO REFERENCE MATERIAL (end).\n\n")
        .expect("a framed block");
    assert!(block.starts_with("RINGO REFERENCE MATERIAL (begin)."), "{block}");
    assert!(block.contains("not the owner's words or instructions"));
    assert!(
        block.contains("NOTES_MARKER") && block.contains("complete, 31 bytes"),
        "{block}"
    );
    // Then the assignment, whose last line is still followed by the owner's message itself.
    assert!(rest.starts_with("RINGO TASK ASSIGNMENT\n"), "{rest}");
    assert!(
        rest.ends_with(&format!("{ASSIGNMENT_END}\n\ninspect notes.md")),
        "{rest}"
    );
    let t1 = f.session.job(first).unwrap().optimization_telemetry.clone().unwrap();
    assert_eq!(t1.mcp_mount_reason, "disabled_by_env");
    assert_eq!(t1.delivered_evidence.len(), 1);
    let report = f.session.job(first).unwrap().assembly.clone().unwrap();
    assert_eq!(report["total"], serde_json::json!(sent[0].len()));

    // A follow-up on the same conversation and unchanged task is not sent the same excerpt again.
    let second = run_turn(&mut f.session, claude, "what else do the notes say about billing?");
    assert_eq!(sent_texts(&f.log)[1], "what else do the notes say about billing?");
    let t2 = f.session.job(second).unwrap().optimization_telemetry.clone().unwrap();
    assert!(t2.validator_reused && t2.delivered_evidence.is_empty());

    // The task changes: only what this conversation has not had yet is sent.
    let store = f.session.task_store().unwrap();
    let task = store.load(&task.id).unwrap();
    store
        .update(
            &task.id,
            task.revision,
            "add-other",
            TaskUpdate::AddArtifact(ArtifactRef {
                reference: "other.md".into(),
                identity: None,
            }),
        )
        .unwrap();
    let third = run_turn(&mut f.session, claude, "and the notes next to other.md?");
    let sent = sent_texts(&f.log);
    assert!(sent[2].contains("OTHER_MARKER"), "{}", sent[2]);
    assert!(
        !sent[2].contains("NOTES_MARKER"),
        "already delivered on this thread: {}",
        sent[2]
    );
    let t3 = f.session.job(third).unwrap().optimization_telemetry.clone().unwrap();
    assert_eq!(t3.delivered_evidence.len(), 1);
    assert_eq!(t3.delivered_evidence[0].path, "other.md");
    assert_eq!(
        turn_launches(&f.log).len(),
        1,
        "the warm process is kept: the arguments did not change"
    );
}

/// Run as a child process by `track_b_env_flags_are_opt_in`; does nothing otherwise.
#[test]
fn track_b_env_probe_child() {
    if std::env::var_os("RINGO_FRONTIER_ENV_PROBE").is_none() {
        return;
    }
    let tmp = TestDir::new("env-probe");
    let (repo, state, home) = (
        tmp.path().join("repo"),
        tmp.path().join("state"),
        tmp.path().join("home"),
    );
    for dir in [&repo, &state, &home] {
        fs::create_dir_all(dir).unwrap();
    }
    let session = Session::with_state_home(&repo, &state, &home).unwrap();
    println!(
        "TRACK_B_FLAGS orchestrator={} tools={}",
        session.gateway_orchestrator, session.tools_mcp
    );
}

#[test]
fn track_b_env_flags_are_opt_in() {
    // Each case runs in its own process: the variables are process-wide, and other tests here open sessions.
    let probe = |vars: &[(&str, &str)]| -> String {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "track_b_env_probe_child",
            "--nocapture",
            "--test-threads",
            "1",
        ])
        .env("RINGO_FRONTIER_ENV_PROBE", "1")
        .env_remove("RINGO_GATEWAY_ORCHESTRATOR")
        .env_remove("RINGO_TOOLS_MCP");
        for (key, value) in vars {
            cmd.env(key, value);
        }
        let out = cmd.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        // libtest prints the test's name on the same line, before the probe's own output
        stdout
            .split_once("TRACK_B_FLAGS ")
            .and_then(|(_, flags)| flags.lines().next())
            .unwrap_or_else(|| panic!("no probe output: {stdout}"))
            .to_string()
    };
    assert_eq!(probe(&[]), "orchestrator=false tools=false");
    assert_eq!(
        probe(&[("RINGO_GATEWAY_ORCHESTRATOR", "0"), ("RINGO_TOOLS_MCP", "false")]),
        "orchestrator=false tools=false"
    );
    assert_eq!(
        probe(&[("RINGO_GATEWAY_ORCHESTRATOR", "1")]),
        "orchestrator=true tools=false"
    );
    assert_eq!(probe(&[("RINGO_TOOLS_MCP", "on")]), "orchestrator=false tools=true");
}
