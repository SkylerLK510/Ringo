//! Offline end-to-end tests for question cards, Codex ask-mode approvals,
//! /plan approve & build, /fork (native thread/fork + usage baselines), and talk restart survival.

use ringo_cli::parse::{Note, Parser, PermissionKind, Style};
use ringo_cli::plan::{self, BuildCheck};
use ringo_cli::{Agent, Decision, KeptTalk, Kind, Mode, Session, Status};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn temp_root(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ringo-pbf-{name}-{}-{}",
        std::process::id(),
        ringo_cli::task::request_id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn init_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    let status = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(status.success());
    fs::write(dir.join("README.md"), "# demo\n").unwrap();
    for args in [
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test"][..],
        &["add", "."][..],
        &["commit", "-q", "-m", "init"][..],
    ] {
        let s = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap();
        assert!(s.success());
    }
}

#[cfg(unix)]
fn fake_bin(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn wait_for_ask(s: &mut Session) -> (usize, String) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        s.pump();
        if let Some((id, p)) = s.pending() {
            return (id, p.id.clone());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for a pending request");
}

fn wait_done(s: &mut Session, id: usize) -> Status {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        s.pump();
        let st = s.job(id).unwrap().status.clone();
        if st != Status::Running {
            return st;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for job #{id}");
}

fn read_json_lines(path: &Path) -> Vec<serde_json::Value> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(base: &Path, cur: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(cur).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                walk(base, &path, out);
            } else {
                let rel = path.strip_prefix(base).unwrap().to_path_buf();
                out.insert(rel, fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

#[cfg(unix)]
#[test]
fn claude_question_card_answers_late_repeated_and_never_grants_permission() {
    let root = temp_root("claude-q");
    let repo = root.join("repo");
    let state = root.join("state");
    init_repo(&repo);
    let claude = fake_bin(
        &root,
        "fake-claude",
        r###"#!/bin/sh
out="$0.answers"
rm -f "$out"
for a in "$@"; do printf '%s\n' "$a"; done > "$0.argv"
head -n 1 > /dev/null
printf '%s\n' '{"type":"system","subtype":"init","session_id":"c-plan-1","apiKeySource":"none"}'
printf '%s\n' '{"type":"control_request","request_id":"q1","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","input":{"questions":[{"header":"Action","question":"Delete temp files?","multiSelect":false,"options":[{"label":"Yes, delete it","description":"Remove temp files"},{"label":"No","description":"Keep them"}]}]}}}'
head -n 1 >> "$out"
printf '%s\n' '{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"## Goal\nPlan ready"}]}}'
printf '%s\n' '{"type":"result","subtype":"success","result":"## Goal\nPlan ready","usage":{"input_tokens":10,"output_tokens":5}}'
"###,
    );
    let mut s = Session::with_state(&repo, &state).unwrap();
    s.programs.insert(Agent::from_name("claude").unwrap(), claude.clone());

    let id = s
        .launch_plan_turn(
            Agent::from_name("claude").unwrap(),
            "Plan cleanup",
            Some("Plan cleanup".into()),
        )
        .unwrap();
    let (ask_id, req_id) = wait_for_ask(&mut s);
    assert_eq!((ask_id, req_id.as_str()), (id, "q1"));

    // Wrong request id does nothing.
    assert!(
        s.answer_question(id, "q0", Some(vec![vec!["Yes, delete it".into()]]))
            .is_err()
    );
    assert_eq!(s.waiting(), 1);

    // Question cannot be answered as a permission allow.
    assert!(s.decide(id, "q1", Decision::Once).is_err());
    assert!(s.decide(id, "q1", Decision::Session).is_err());
    assert_eq!(s.waiting(), 1);

    // Answering supplies updatedInput.answers and adds no permission rule.
    s.answer_question(id, "q1", Some(vec![vec!["Yes, delete it".into()]]))
        .unwrap();
    assert!(s.allowed.is_empty());

    // Repeated/late answer does nothing.
    assert!(s.answer_question(id, "q1", Some(vec![vec!["No".into()]])).is_err());

    assert_eq!(wait_done(&mut s, id), Status::Done);
    let argv = fs::read_to_string(format!("{}.argv", claude.display())).unwrap();
    assert!(argv.contains("--permission-prompt-tool\nstdio\n"), "{argv}");
    assert!(
        !argv.contains("AskUserQuestion"),
        "AskUserQuestion must not be denied in /plan: {argv}"
    );
    assert!(
        argv.contains("EnterPlanMode") && argv.contains("ExitPlanMode"),
        "{argv}"
    );
    let answers = read_json_lines(&PathBuf::from(format!("{}.answers", claude.display())));
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0]["response"]["response"]["behavior"], "allow");
    assert_eq!(
        answers[0]["response"]["response"]["updatedInput"]["answers"]["Delete temp files?"],
        "Yes, delete it"
    );

    // Normal non-plan turns still deny AskUserQuestion.
    let id2 = s
        .launch_agent(Agent::from_name("claude").unwrap(), false, "hello")
        .unwrap();
    let _ = wait_done(&mut s, id2);
    let argv2 = fs::read_to_string(format!("{}.argv", claude.display())).unwrap();
    assert!(
        argv2.contains("AskUserQuestion"),
        "non-plan turn must keep AskUserQuestion denied: {argv2}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn codex_question_card_handles_version_gate_secrets_and_withdrawal() {
    let root = temp_root("codex-q");
    let repo = root.join("repo");
    let state = root.join("state");
    init_repo(&repo);

    // Unsupported version keeps tool off and refuses requestUserInput.
    let old_codex = fake_bin(
        &root,
        "fake-codex-old",
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "codex-cli 0.160.0"; exit 0; fi
for a in "$@"; do printf '%s\n' "$a"; done > "$0.argv"
IFS= read -r _
IFS= read -r _
IFS= read -r _
printf '%s\n' '{"id":1,"result":{"userAgent":"codex_cli_rs/0.160.0 (macOS)"}}'
printf '%s\n' '{"id":2,"result":{"thread":{"id":"t-old"},"model":"gpt-5"}}'
IFS= read -r _
printf '%s\n' '{"id":3,"result":{"turn":{"id":"turn-1"}}}'
printf '%s\n' '{"id":9,"method":"item/tool/requestUserInput","params":{"threadId":"t-old","turnId":"turn-1","itemId":"i1","isBlocking":true,"questions":[{"id":"q","header":"H","question":"Pick","isOther":true,"isSecret":false,"options":[{"label":"A","description":""}]}]}}'
IFS= read -r reply; printf '%s\n' "$reply" > "$0.reply"
printf '%s\n' '{"method":"item/completed","params":{"item":{"type":"agentMessage","text":"done"}}}'
printf '%s\n' '{"method":"turn/completed","params":{"turn":{"id":"turn-1","status":"completed"}}}'
"#,
    );
    let mut s = Session::with_state(&repo, &state).unwrap();
    s.programs.insert(Agent::from_name("codex").unwrap(), old_codex.clone());
    let id = s
        .launch_plan_turn(Agent::from_name("codex").unwrap(), "plan it", Some("plan it".into()))
        .unwrap();
    assert_eq!(wait_done(&mut s, id), Status::Done);
    let argv = fs::read_to_string(format!("{}.argv", old_codex.display())).unwrap();
    assert!(
        argv.contains("tools.experimental_request_user_input.enabled=false"),
        "{argv}"
    );
    let reply = read_json_lines(&PathBuf::from(format!("{}.reply", old_codex.display())));
    assert!(reply[0]["error"].is_object(), "expected refusal error: {reply:?}");

    // Supported version (0.179.0) accepts question, refuses isSecret, and handles serverRequest/resolved withdrawal.
    let mut parser = Parser::new(Style::Codex).with_questions(true);
    let init = serde_json::json!({"id": 1, "result": {"userAgent": "codex_cli_rs/0.179.0 (macOS)"}});
    let _ = parser.line(&init.to_string());
    let secret = serde_json::json!({
        "id": 11,
        "method": "item/tool/requestUserInput",
        "params": {
            "threadId": "t1", "turnId": "turn-1", "itemId": "i1", "isBlocking": true,
            "questions": [{"id": "s", "header": "Key", "question": "API key?", "isOther": true, "isSecret": true, "options": null}]
        }
    });
    let notes = parser.line(&secret.to_string());
    assert!(notes.iter().all(|n| !matches!(n, Note::Permission(_))));
    let written = parser.take_writes();
    assert!(written.iter().any(|w| w.contains("secret")));

    let valid = serde_json::json!({
        "id": 12,
        "method": "item/tool/requestUserInput",
        "params": {
            "threadId": "t1", "turnId": "turn-1", "itemId": "i2", "isBlocking": true,
            "questions": [{"id": "q1", "header": "Style", "question": "Which style?", "isOther": true, "isSecret": false, "options": [{"label": "Minimal", "description": "Short"}]}]
        }
    });
    let notes = parser.line(&valid.to_string());
    assert!(
        notes
            .iter()
            .any(|n| matches!(n, Note::Permission(p) if p.kind == PermissionKind::Question))
    );

    let resolved = serde_json::json!({
        "method": "serverRequest/resolved",
        "params": {"threadId": "t1", "requestId": 12}
    });
    let notes = parser.line(&resolved.to_string());
    assert!(notes.iter().any(|n| matches!(n, Note::Withdraw(id) if id == "12")));

    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn codex_ask_mode_serves_approvals_never_accept_for_session_and_keeps_always_ask() {
    let root = temp_root("codex-ask");
    let repo = root.join("repo");
    let state = root.join("state");
    init_repo(&repo);
    let codex = fake_bin(
        &root,
        "fake-codex-ask",
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "codex-cli 0.179.0"; exit 0; fi
out="$0.answers"
rm -f "$out"
IFS= read -r _init
IFS= read -r _initialized
IFS= read -r thread_req
printf '%s\n' "$thread_req" > "$0.thread"
printf '%s\n' '{"id":1,"result":{"userAgent":"codex_cli_rs/0.179.0 (macOS)"}}'
printf '%s\n' '{"id":2,"result":{"thread":{"id":"t-ask"},"model":"gpt-5"}}'
IFS= read -r _turn_req
printf '%s\n' '{"id":3,"result":{"turn":{"id":"turn-a"}}}'
printf '%s\n' '{"id":20,"method":"item/commandExecution/requestApproval","params":{"itemId":"c1","threadId":"t-ask","turnId":"turn-a","startedAtMs":1,"command":"cargo test a"}}'
IFS= read -r r1; printf '%s\n' "$r1" >> "$out"
printf '%s\n' '{"id":21,"method":"item/commandExecution/requestApproval","params":{"itemId":"c2","threadId":"t-ask","turnId":"turn-a","startedAtMs":2,"command":"cargo test a"}}'
IFS= read -r r2; printf '%s\n' "$r2" >> "$out"
printf '%s\n' '{"id":22,"method":"item/commandExecution/requestApproval","params":{"itemId":"c3","threadId":"t-ask","turnId":"turn-a","startedAtMs":3,"command":"sudo ls"}}'
IFS= read -r r3; printf '%s\n' "$r3" >> "$out"
printf '%s\n' '{"id":23,"method":"item/commandExecution/requestApproval","params":{"itemId":"c4","threadId":"t-ask","turnId":"turn-a","startedAtMs":4,"command":"sudo ls"}}'
IFS= read -r r4; printf '%s\n' "$r4" >> "$out"
printf '%s\n' '{"method":"item/started","params":{"item":{"id":"fc1","type":"fileChange","changes":[{"path":"/tmp/demo.rs","kind":{"type":"update"},"diff":"@@"}]}}}'
printf '%s\n' '{"id":24,"method":"item/fileChange/requestApproval","params":{"itemId":"fc1","threadId":"t-ask","turnId":"turn-a","startedAtMs":5}}'
IFS= read -r r5; printf '%s\n' "$r5" >> "$out"
printf '%s\n' '{"id":25,"method":"item/fileChange/requestApproval","params":{"itemId":"fc-missing","threadId":"t-ask","turnId":"turn-a","startedAtMs":6}}'
IFS= read -r r6; printf '%s\n' "$r6" >> "$out"
printf '%s\n' '{"method":"item/started","params":{"item":{"id":"fc-prot","type":"fileChange","changes":[{"path":"/tmp/protected.rs","kind":{"type":"update"},"diff":"@@"}]}}}'
printf '%s\n' '{"id":26,"method":"item/fileChange/requestApproval","params":{"itemId":"fc-prot","threadId":"t-ask","turnId":"turn-a","startedAtMs":7}}'
IFS= read -r r7; printf '%s\n' "$r7" >> "$out"
printf '%s\n' '{"id":27,"method":"item/fileChange/requestApproval","params":{"itemId":"fc-prot","threadId":"t-ask","turnId":"turn-a","startedAtMs":8}}'
IFS= read -r r8; printf '%s\n' "$r8" >> "$out"
printf '%s\n' '{"method":"item/completed","params":{"item":{"type":"agentMessage","text":"ok"}}}'
printf '%s\n' '{"method":"turn/completed","params":{"turn":{"id":"turn-a","status":"completed"}}}'
"#,
    );
    let mut s = Session::with_state(&repo, &state).unwrap();
    s.mode = Mode::Ask;
    s.always_ask.push("Edit(/tmp/protected.rs)".into());
    s.programs.insert(Agent::from_name("codex").unwrap(), codex.clone());

    let id = s
        .launch_agent(Agent::from_name("codex").unwrap(), false, "run checks")
        .unwrap();

    // First command: allow for this session.
    let (jid, rid) = wait_for_ask(&mut s);
    assert_eq!((jid, rid.as_str()), (id, "20"));
    s.decide(id, "20", Decision::Session).unwrap();

    // Second identical command is auto-answered by Ringo (`accept`), NOT prompted again!
    // Third command is `sudo ls` (always-ask): MUST prompt!
    let (_, rid) = wait_for_ask(&mut s);
    assert_eq!(rid, "22", "always-ask sudo must still prompt");
    s.decide(id, "22", Decision::Session).unwrap();

    // Fourth command is `sudo ls` again: MUST prompt AGAIN even after Decision::Session!
    let (_, rid) = wait_for_ask(&mut s);
    assert_eq!(rid, "23", "always-ask sudo must prompt every time");
    s.decide(id, "23", Decision::Deny).unwrap();

    // Fifth request is known fileChange fc1.
    let (_, rid) = wait_for_ask(&mut s);
    assert_eq!(rid, "24");
    s.decide(id, "24", Decision::Once).unwrap();

    // Missing fileChange fc-missing is declined automatically, then always-ask fileChange asks twice.
    let (_, rid) = wait_for_ask(&mut s);
    assert_eq!(rid, "26", "always-ask fileChange must prompt");
    s.decide(id, "26", Decision::Session).unwrap();
    let (_, rid) = wait_for_ask(&mut s);
    assert_eq!(
        rid, "27",
        "always-ask fileChange must prompt again after Decision::Session"
    );
    s.decide(id, "27", Decision::Deny).unwrap();
    assert_eq!(wait_done(&mut s, id), Status::Done);

    let thread_req: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(format!("{}.thread", codex.display())).unwrap()).unwrap();
    assert_eq!(thread_req["params"]["approvalPolicy"], "on-request");
    assert_eq!(thread_req["params"]["approvalsReviewer"], "user");

    let answers = read_json_lines(&PathBuf::from(format!("{}.answers", codex.display())));
    assert_eq!(answers.len(), 8, "{answers:?}");
    let decisions: Vec<&str> = answers
        .iter()
        .map(|a| a["result"]["decision"].as_str().unwrap())
        .collect();
    assert_eq!(
        decisions,
        vec![
            "accept", "accept", "accept", "decline", "accept", "decline", "accept", "decline"
        ]
    );
    for a in &answers {
        assert_ne!(a["result"]["decision"], "acceptForSession");
        assert!(a["result"].get("acceptWithExecpolicyAmendment").is_none());
        assert!(a["result"].get("applyNetworkPolicyAmendment").is_none());
    }
    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn fork_preserves_parent_byte_for_byte_and_tracks_exact_token_totals() {
    let root = temp_root("fork");
    let repo = root.join("repo");
    let state = root.join("state");
    init_repo(&repo);

    // Offline Codex stand-in that tracks turns and answers thread/fork.
    let codex = fake_bin(
        &root,
        "fake-codex-fork",
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "codex-cli 0.179.0"; exit 0; fi
count_file="$0.n"
n=$(cat "$count_file" 2>/dev/null || echo 0)
n=$((n + 1))
echo "$n" > "$count_file"
IFS= read -r _init
IFS= read -r _initialized
IFS= read -r req
if echo "$req" | grep -q '"method":"thread/fork"'; then
  printf '%s\n' "$req" >> "$0.forks"
  if [ -f "$0.fail_fork" ]; then
    printf '%s\n' '{"id":2,"error":{"code":-32000,"message":"simulated fork failure"}}'
    exit 0
  fi
  # a fork of a fork is a thread of its own; t-orig with .same_thread stands for a Codex that gives back the first
  made=t-forked
  echo "$req" | grep -q '"threadId":"t-forked"' && made=t-forked-2
  [ -f "$0.same_thread" ] && made=t-orig
  printf '%s\n' "{\"id\":2,\"result\":{\"thread\":{\"id\":\"$made\"}}}"
  exit 0
fi
printf '%s\n' '{"id":1,"result":{"userAgent":"codex_cli_rs/0.179.0 (macOS)"}}'
t=$(echo "$req" | grep -o 't-forked-*2*' | head -n 1)
if [ -n "$t" ]; then
  printf '%s\n' "{\"id\":2,\"result\":{\"thread\":{\"id\":\"$t\"},\"model\":\"gpt-5\"}}"
  IFS= read -r turn_req
  printf '%s\n' "$turn_req" > "$0.forked_turn"
  printf '%s\n' '{"id":3,"result":{"turn":{"id":"turn-f1"}}}'
  printf '%s\n' '{"method":"thread/tokenUsage/updated","params":{"threadId":"'"$t"'","turnId":"turn-f1","tokenUsage":{"total":{"inputTokens":37000,"cachedInputTokens":0,"outputTokens":0},"last":{"inputTokens":12000,"outputTokens":0}}}}'
  printf '%s\n' '{"method":"item/completed","params":{"item":{"type":"agentMessage","text":"fork reply"}}}'
  printf '%s\n' '{"method":"turn/completed","params":{"turn":{"id":"turn-f1","status":"completed"}}}'
else
  printf '%s\n' '{"id":2,"result":{"thread":{"id":"t-orig"},"model":"gpt-5"}}'
  IFS= read -r _turn_req
  if [ "$n" = "1" ]; then total=10000; tid="turn-1"; else total=25000; tid="turn-2"; fi
  printf '%s\n' "{\"id\":3,\"result\":{\"turn\":{\"id\":\"$tid\"}}}"
  printf '%s\n' "{\"method\":\"thread/tokenUsage/updated\",\"params\":{\"threadId\":\"t-orig\",\"turnId\":\"$tid\",\"tokenUsage\":{\"total\":{\"inputTokens\":$total,\"cachedInputTokens\":0,\"outputTokens\":0},\"last\":{\"inputTokens\":$total,\"outputTokens\":0}}}}"
  printf '%s\n' "{\"method\":\"item/completed\",\"params\":{\"item\":{\"type\":\"agentMessage\",\"text\":\"reply $n\"}}}"
  printf '%s\n' "{\"method\":\"turn/completed\",\"params\":{\"turn\":{\"id\":\"$tid\",\"status\":\"completed\"}}}"
fi
"#,
    );
    let claude = fake_bin(
        &root,
        "fake-claude-fork",
        r#"#!/bin/sh
for a in "$@"; do printf '%s\n' "$a"; done > "$0.argv"
head -n 1 > /dev/null
printf '%s\n' '{"type":"system","subtype":"init","session_id":"c-orig","apiKeySource":"none"}'
printf '%s\n' '{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"claude reply"}]}}'
printf '%s\n' '{"type":"result","subtype":"success","result":"claude reply","usage":{"input_tokens":50,"output_tokens":10}}'
"#,
    );

    let mut s = Session::with_state(&repo, &state).unwrap();
    s.programs.insert(Agent::from_name("codex").unwrap(), codex.clone());
    s.programs.insert(Agent::from_name("claude").unwrap(), claude.clone());
    s.allowed.insert("Bash(ls)".into());

    // Turn 1: Codex (10k cumulative)
    let t1 = s
        .launch_agent(Agent::from_name("codex").unwrap(), false, "first")
        .unwrap();
    assert_eq!(wait_done(&mut s, t1), Status::Done);
    assert_eq!(s.job(t1).unwrap().tokens.input, 10_000);
    assert_eq!(s.job(t1).unwrap().usage_after.unwrap().input, 10_000);

    // Turn 2: Claude (interleaved between Codex turns)
    let t2 = s
        .launch_agent(Agent::from_name("claude").unwrap(), false, "second")
        .unwrap();
    assert_eq!(wait_done(&mut s, t2), Status::Done);

    // Turn 3: Codex (25k cumulative -> delta 15k)
    let t3 = s
        .launch_agent(Agent::from_name("codex").unwrap(), false, "third")
        .unwrap();
    assert_eq!(wait_done(&mut s, t3), Status::Done);
    assert_eq!(s.job(t3).unwrap().tokens.input, 15_000);
    assert_eq!(s.job(t3).unwrap().usage_after.unwrap().input, 25_000);

    s.name = "big job".into();
    s.handoff_at = 77_000;
    let plan_paths = s.plan_paths().unwrap();
    let saved = plan::save_plan(&plan_paths, &repo, "## Goal\nShip it\n", "claude", None).unwrap();
    let digest = Some(saved.meta.digest.as_str());
    plan::check_and_approve(&plan_paths, &repo, Mode::Ask, digest, "s", None).unwrap();
    s.keep(None).unwrap();
    let parent_before = snapshot_tree(&s.dir);

    // A failed fork leaves the parent conversation untouched.
    let fail_marker = PathBuf::from(format!("{}.fail_fork", codex.display()));
    fs::write(&fail_marker, "").unwrap();
    assert!(s.fork_at(t3, false).is_err());
    fs::remove_file(&fail_marker).unwrap();
    // One that gives back the first conversation is no fork: the next turn would go into that one.
    let same_marker = PathBuf::from(format!("{}.same_thread", codex.display()));
    fs::write(&same_marker, "").unwrap();
    assert!(s.fork_at(t3, false).err().unwrap().contains("the first conversation"));
    fs::remove_file(&same_marker).unwrap();
    assert_eq!(snapshot_tree(&s.dir), parent_before);

    // Fork at middle turn (t2): Claude is at its last turn, Codex forks at its own last turn <= t2 (t1!).
    let mid = s.fork_at(t2, false).unwrap();
    assert_eq!(snapshot_tree(&s.dir), parent_before);
    assert!(mid.session.allowed.is_empty(), "session approvals must not transfer");
    assert!(mid.session.source.is_none(), "fork must never adopt parent resume.json");
    assert_eq!(mid.session.name, "big job (fork)");
    assert_eq!(mid.session.handoff_at, 77_000, "what the owner set goes along");
    let forked_plan = plan::load_plan(&mid.session.plan_paths().unwrap()).unwrap().unwrap();
    assert_eq!(
        (forked_plan.text.as_str(), forked_plan.meta.state),
        ("## Goal\nShip it\n", plan::PlanStatus::Draft),
        "an approval does not come along"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&mid.session.dir).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o077,
            0,
            "a fork's folder is the owner's alone, as any session's"
        );
    }

    // Fork at last turn (t3) and run one more Codex turn: 37k cumulative - 25k baseline = 12k.
    let mut last = s.fork_at(t3, false).unwrap();
    // What was said came along as the fork's own, so writing there changes nothing here.
    for job in &last.session.jobs {
        assert!(job.dir.starts_with(&last.session.dir), "{}", job.dir.display());
        assert!(!job.reply().is_empty());
        fs::write(job.dir.join("later.txt"), "the fork's").unwrap();
    }
    assert_eq!(snapshot_tree(&s.dir), parent_before);
    let tf = last
        .session
        .launch_agent(Agent::from_name("codex").unwrap(), false, "continue fork")
        .unwrap();
    assert_eq!(wait_done(&mut last.session, tf), Status::Done);
    let turn_req_text = fs::read_to_string(format!("{}.forked_turn", codex.display())).unwrap();
    assert!(
        turn_req_text.contains(ringo_cli::fork::FORK_FILES_NOTICE),
        "fork notice missing from agent prompt: {turn_req_text}"
    );
    let sum_tokens: u64 = last
        .session
        .jobs
        .iter()
        .filter(|j| matches!(j.kind, Kind::Agent { agent, write: false } if agent.name() == "codex"))
        .map(|j| j.tokens.input)
        .sum();
    assert_eq!(last.session.job(tf).unwrap().tokens.input, 12_000);
    assert_eq!(sum_tokens, 37_000, "sum of turns must equal cumulative thread total");

    // Fork with edit at t2 ends before t2 and returns t2's message.
    let edited = s.fork_at(t2, true).unwrap();
    assert_eq!(edited.cutoff, 1);
    assert_eq!(edited.edit_text.as_deref(), Some("second"));
    assert_eq!(snapshot_tree(&s.dir), parent_before);

    // Check unknown usage baseline at fork point: first turn stays unknown (not zero!).
    let mut s_unknown = last.session;
    s_unknown.jobs[tf - 1].usage_after = None;
    let mut fork_u = s_unknown.fork_at(tf, false).unwrap();
    let tu = fork_u
        .session
        .launch_agent(Agent::from_name("codex").unwrap(), false, "after unknown")
        .unwrap();
    assert_eq!(wait_done(&mut fork_u.session, tu), Status::Done);
    assert!(
        !fork_u.session.job(tu).unwrap().counted,
        "unknown baseline must stay uncounted/unknown"
    );
    assert_eq!(fork_u.session.job(tu).unwrap().tokens.total(), 0);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn plan_paths_are_task_scoped_and_state_only() {
    let root = temp_root("plan-task");
    let repo = root.join("repo");
    let state = root.join("state");
    init_repo(&repo);
    let mut s = Session::with_state(&repo, &state).unwrap();
    let session_paths = s.plan_paths().unwrap();
    assert!(!session_paths.md.starts_with(&repo));

    let store = s.task_store().unwrap();
    let task = store.create("req-1", "Ship feature").unwrap();
    s.select_task(&task.id).unwrap();
    let task_paths = s.plan_paths().unwrap();
    assert_ne!(task_paths.md, session_paths.md);
    assert!(!task_paths.md.starts_with(&repo));

    let saved = plan::save_plan(
        &task_paths,
        &repo,
        "## Goal\nShip it\n\n## Files\n- `README.md` — docs\n",
        "claude",
        None,
    )
    .unwrap();
    assert_eq!(
        plan::check_and_approve(&task_paths, &repo, Mode::Read, Some(&saved.meta.digest), "s1", None).unwrap(),
        BuildCheck::ReadMode
    );
    assert!(matches!(
        plan::check_and_approve(&task_paths, &repo, Mode::Ask, Some(&saved.meta.digest), "s1", None).unwrap(),
        BuildCheck::Approved { .. }
    ));
    let _ = fs::remove_dir_all(&root);
}

/// A plan of no task's belongs to the conversation: it goes on with it, approval and all, and a fork has its text.
#[test]
fn a_plan_goes_on_with_its_conversation() {
    let root = temp_root("plan-resume");
    let (repo, state) = (root.join("repo"), root.join("state"));
    init_repo(&repo);
    let s = Session::with_state(&repo, &state).unwrap();
    let paths = s.plan_paths().unwrap();
    let saved = plan::save_plan(&paths, &repo, "## Goal\nShip it\n", "claude", None).unwrap();
    let digest = Some(saved.meta.digest.as_str());
    plan::check_and_approve(&paths, &repo, Mode::Ask, digest, "s", None).unwrap();
    let kept = s.keep(None).unwrap();

    let mut next = Session::with_state(&repo, &state).unwrap();
    next.go_on(&kept).unwrap();
    let there = plan::load_plan(&next.plan_paths().unwrap()).unwrap().unwrap();
    assert_eq!(there.text, "## Goal\nShip it\n");
    assert!(matches!(there.meta.state, plan::PlanStatus::Approved { .. }));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn kept_talk_round_trips_through_resume_json() {
    let root = temp_root("talk-resume");
    let repo = root.join("repo");
    let state = root.join("state");
    init_repo(&repo);
    let mut s = Session::with_state(&repo, &state).unwrap();
    s.kept_talk = Some(KeptTalk {
        order: vec!["claude".into(), "codex".into()],
        at: 1,
        job: 4,
        count: 3,
        limit: 6,
        passes: 1,
        said: vec!["focus on error paths".into()],
        was_running: true,
        elapsed_secs: 42,
    });
    let kept_path = s.keep(None).unwrap();

    let mut resumed = Session::with_state(&repo, &state).unwrap();
    resumed.go_on(&kept_path).unwrap();
    assert_eq!(resumed.kept_talk, s.kept_talk);
    assert_eq!(resumed.running(), 0, "restart must never auto-start a talk turn");
    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn claude_fork_uses_fork_session_only_at_last_turn_and_edit_at_first_turn_works() {
    let root = temp_root("claude-fork");
    let repo = root.join("repo");
    let state = root.join("state");
    init_repo(&repo);
    let claude = fake_bin(
        &root,
        "fake-claude-cf",
        r#"#!/bin/sh
for a in "$@"; do printf '%s\n' "$a"; done > "$0.argv"
head -n 1 > "$0.stdin"
printf '%s\n' '{"type":"system","subtype":"init","session_id":"c-forked","apiKeySource":"none"}'
printf '%s\n' '{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"claude ok"}]}}'
printf '%s\n' '{"type":"result","subtype":"success","result":"claude ok","usage":{"input_tokens":20,"output_tokens":5}}'
"#,
    );
    let codex = fake_bin(
        &root,
        "fake-codex-cf",
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "codex-cli 0.179.0"; exit 0; fi
IFS= read -r _init
IFS= read -r _initialized
IFS= read -r req
if echo "$req" | grep -q '"method":"thread/fork"'; then
  printf '%s\n' '{"id":2,"result":{"thread":{"id":"t-cf-fork"}}}'
  exit 0
fi
printf '%s\n' '{"id":1,"result":{"userAgent":"codex_cli_rs/0.179.0 (macOS)"}}'
printf '%s\n' '{"id":2,"result":{"thread":{"id":"t-cf"},"model":"gpt-5"}}'
IFS= read -r _turn_req
printf '%s\n' '{"id":3,"result":{"turn":{"id":"turn-cf"}}}'
printf '%s\n' '{"method":"thread/tokenUsage/updated","params":{"threadId":"t-cf","turnId":"turn-cf","tokenUsage":{"total":{"inputTokens":500,"cachedInputTokens":0,"outputTokens":0},"last":{"inputTokens":500,"outputTokens":0}}}}'
printf '%s\n' '{"method":"item/completed","params":{"item":{"type":"agentMessage","text":"codex ok"}}}'
printf '%s\n' '{"method":"turn/completed","params":{"turn":{"id":"turn-cf","status":"completed"}}}'
"#,
    );
    let mut s = Session::with_state(&repo, &state).unwrap();
    let claude_agent = Agent::from_name("claude").unwrap();
    let codex_agent = Agent::from_name("codex").unwrap();
    s.programs.insert(claude_agent, claude.clone());
    s.programs.insert(codex_agent, codex);

    let t1 = s.launch_agent(claude_agent, false, "first claude").unwrap();
    assert_eq!(wait_done(&mut s, t1), Status::Done);
    let t2 = s.launch_agent(codex_agent, false, "middle codex").unwrap();
    assert_eq!(wait_done(&mut s, t2), Status::Done);
    let t3 = s.launch_agent(claude_agent, false, "last claude").unwrap();
    assert_eq!(wait_done(&mut s, t3), Status::Done);

    // /fork 1 edit stops before turn 1 and puts turn 1's message in the input.
    let edit_first = s.fork_at(t1, true).unwrap();
    assert_eq!(edit_first.cutoff, 0);
    assert_eq!(edit_first.edit_text.as_deref(), Some("first claude"));

    // /fork 2: Claude spoke again at t3, so Claude starts fresh from Ringo's record (no --fork-session).
    let mut mid = s.fork_at(t2, false).unwrap();
    let tm = mid.session.launch_agent(claude_agent, false, "branch mid").unwrap();
    assert_eq!(wait_done(&mut mid.session, tm), Status::Done);
    let argv_mid = fs::read_to_string(format!("{}.argv", claude.display())).unwrap();
    assert!(
        !argv_mid.contains("--fork-session"),
        "earlier Claude turn must start fresh: {argv_mid}"
    );
    assert!(
        !argv_mid.contains("--resume"),
        "earlier Claude turn must not resume parent: {argv_mid}"
    );

    // /fork 3: Claude is at its last turn, so it passes --resume c-forked --fork-session.
    let mut last = s.fork_at(t3, false).unwrap();
    let tl = last.session.launch_agent(claude_agent, false, "branch last").unwrap();
    assert_eq!(wait_done(&mut last.session, tl), Status::Done);
    let argv_last = fs::read_to_string(format!("{}.argv", claude.display())).unwrap();
    assert!(argv_last.contains("--resume\nc-forked\n"), "{argv_last}");
    assert!(argv_last.contains("--fork-session\n"), "{argv_last}");
    let stdin_last = fs::read_to_string(format!("{}.stdin", claude.display())).unwrap();
    assert!(stdin_last.contains(ringo_cli::fork::FORK_FILES_NOTICE), "{stdin_last}");

    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn fork_after_restart_does_not_duplicate_history_and_unknown_multi_report_stays_unknown() {
    let root = temp_root("fork-restart");
    let repo = root.join("repo");
    let state = root.join("state");
    init_repo(&repo);
    let codex = fake_bin(
        &root,
        "fake-codex-mr",
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "codex-cli 0.179.0"; exit 0; fi
count_file="$0.n"
n=$(cat "$count_file" 2>/dev/null || echo 0)
n=$((n + 1))
echo "$n" > "$count_file"
IFS= read -r _init
IFS= read -r _initialized
IFS= read -r req
if echo "$req" | grep -q '"method":"thread/fork"'; then
  printf '%s\n' '{"id":2,"result":{"thread":{"id":"t-mr-fork"}}}'
  exit 0
fi
printf '%s\n' '{"id":1,"result":{"userAgent":"codex_cli_rs/0.179.0 (macOS)"}}'
if echo "$req" | grep -q 't-mr-fork'; then
  printf '%s\n' '{"id":2,"result":{"thread":{"id":"t-mr-fork"},"model":"gpt-5"}}'
  IFS= read -r _turn_req
  printf '%s\n' '{"id":3,"result":{"turn":{"id":"turn-mr-f"}}}'
  if [ "$n" = "3" ]; then
    # First forked turn emits TWO cumulative reports: whole turn must stay unknown, baseline becomes 35k.
    printf '%s\n' '{"method":"thread/tokenUsage/updated","params":{"threadId":"t-mr-fork","turnId":"turn-mr-f","tokenUsage":{"total":{"inputTokens":30000,"cachedInputTokens":0,"outputTokens":0},"last":{"inputTokens":5000,"outputTokens":0}}}}'
    printf '%s\n' '{"method":"thread/tokenUsage/updated","params":{"threadId":"t-mr-fork","turnId":"turn-mr-f","tokenUsage":{"total":{"inputTokens":35000,"cachedInputTokens":0,"outputTokens":0},"last":{"inputTokens":5000,"outputTokens":0}}}}'
  else
    # Second forked turn reaches 40k cumulative -> delta must be exactly 5k.
    printf '%s\n' '{"method":"thread/tokenUsage/updated","params":{"threadId":"t-mr-fork","turnId":"turn-mr-f","tokenUsage":{"total":{"inputTokens":40000,"cachedInputTokens":0,"outputTokens":0},"last":{"inputTokens":5000,"outputTokens":0}}}}'
  fi
  printf '%s\n' '{"method":"item/completed","params":{"item":{"type":"agentMessage","text":"mr reply"}}}'
  printf '%s\n' '{"method":"turn/completed","params":{"turn":{"id":"turn-mr-f","status":"completed"}}}'
else
  printf '%s\n' '{"id":2,"result":{"thread":{"id":"t-mr"},"model":"gpt-5"}}'
  IFS= read -r _turn_req
  printf '%s\n' '{"id":3,"result":{"turn":{"id":"turn-mr-1"}}}'
  printf '%s\n' '{"method":"item/completed","params":{"item":{"type":"agentMessage","text":"unique-alpha-marker"}}}'
  printf '%s\n' '{"method":"turn/completed","params":{"turn":{"id":"turn-mr-1","status":"completed"}}}'
fi
"#,
    );
    let claude = fake_bin(
        &root,
        "fake-claude-mr",
        r#"#!/bin/sh
head -n 1 > "$0.stdin"
printf '%s\n' '{"type":"system","subtype":"init","session_id":"c-mr","apiKeySource":"none"}'
printf '%s\n' '{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"seen"}]}}'
printf '%s\n' '{"type":"result","subtype":"success","result":"seen","usage":{"input_tokens":10,"output_tokens":5}}'
"#,
    );
    let codex_agent = Agent::from_name("codex").unwrap();
    let claude_agent = Agent::from_name("claude").unwrap();
    let mut s = Session::with_state(&repo, &state).unwrap();
    s.programs.insert(codex_agent, codex.clone());
    s.programs.insert(claude_agent, claude.clone());

    let t1 = s.launch_agent(codex_agent, false, "alpha question").unwrap();
    assert_eq!(wait_done(&mut s, t1), Status::Done);
    assert!(s.job(t1).unwrap().usage_after.is_none());
    let kept = s.keep(None).unwrap();

    // A copy between two turns is not kept with them, so the later ones move up, and the owner is told where to.
    let turns = fs::read_to_string(&kept).unwrap();
    let mut turns: serde_json::Value = serde_json::from_str(&turns).unwrap();
    let mut later = turns["fork_turns"][0].clone();
    for id in [3, 4, 6] {
        later["id"] = id.into();
        turns["fork_turns"].as_array_mut().unwrap().push(later.clone());
    }
    let moved = kept.with_file_name("moved.json");
    fs::write(&moved, turns.to_string()).unwrap();
    let mut after_copy = Session::with_state(&repo, &state).unwrap();
    after_copy.go_on(&moved).unwrap();
    assert_eq!(
        after_copy.renumbered_turns().as_deref(),
        Some("#3-#4 are #2-#3, #6 is #4")
    );

    // Restart, then fork at t1.
    let mut resumed = Session::with_state(&repo, &state).unwrap();
    resumed.programs.insert(codex_agent, codex);
    resumed.programs.insert(claude_agent, claude.clone());
    resumed.go_on(&kept).unwrap();
    assert!(resumed.jobs[0].restored && resumed.jobs[0].historical);
    assert_eq!(resumed.renumbered_turns(), None);

    let mut forked = resumed.fork_at(1, false).unwrap().session;
    // Fresh Claude turn must see unique-alpha-marker exactly once (no duplication from before + jobs).
    let tc = forked.launch_agent(claude_agent, false, "check history").unwrap();
    assert_eq!(wait_done(&mut forked, tc), Status::Done);
    let stdin = fs::read_to_string(format!("{}.stdin", claude.display())).unwrap();
    assert_eq!(
        stdin.matches("unique-alpha-marker").count(),
        1,
        "fork after restart duplicated history: {stdin}"
    );

    // Unknown-baseline Codex turn with TWO cumulative reports stays fully unknown, then next turn counts 5k.
    let tf1 = forked.launch_agent(codex_agent, false, "forked unknown").unwrap();
    assert_eq!(wait_done(&mut forked, tf1), Status::Done);
    assert!(!forked.job(tf1).unwrap().counted);
    assert_eq!(forked.job(tf1).unwrap().tokens.total(), 0);

    let tf2 = forked.launch_agent(codex_agent, false, "forked known").unwrap();
    assert_eq!(wait_done(&mut forked, tf2), Status::Done);
    assert!(forked.job(tf2).unwrap().counted);
    assert_eq!(forked.job(tf2).unwrap().tokens.input, 5_000);

    let _ = fs::remove_dir_all(&root);
}
