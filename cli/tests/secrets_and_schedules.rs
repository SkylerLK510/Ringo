//! Integration tests covering `5-SECRETS-AND-SCHEDULES.md` and prerequisite `3.1`.

use ringo_cli::parse::Permission;
use ringo_cli::schedules::{
    self, Cadence, ClaimOutcome, ClaimRequest, DEFAULT_CLOSED_TIMEOUT_SECS, Schedule, ScheduleMode, ScheduleStatus,
    SystemTz, acquire_shell_lock, add_schedule, claim_next_due, is_shell_open, load_store, run_check_probe,
};
#[cfg(unix)]
use ringo_cli::secrets::SecretBroker;
use ringo_cli::secrets::{
    self, ApprovedSecret, BrokerRequest, SecretInput, SecretRef, SecretValue, request_via_socket, resolve_ref_with,
    run_secret_command,
};
use ringo_cli::workbench::{self, Config, Workbench};
use ringo_cli::{Decision, Mode, Session};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

fn temp_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ringo-ss-{label}-{}", ringo_cli::task::request_id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn scan_dir_for(dir: &Path, needle: &str) -> Vec<String> {
    let mut hits = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return hits;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            hits.extend(scan_dir_for(&path, needle));
        } else if let Ok(bytes) = fs::read(&path) {
            let text = String::from_utf8_lossy(&bytes);
            if text.contains(needle) {
                hits.push(path.display().to_string());
            }
        }
    }
    hits
}

#[test]
fn stale_request_id_cannot_answer_newer_question_3_1() {
    let root = temp_dir("decide31");
    let repo = root.join("repo");
    let state = root.join("state");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&state).unwrap();
    let mut s = Session::with_state(&repo, &state).unwrap();
    let id = s
        .register_closed_copy(
            ringo_cli::Agent::from_name("claude").unwrap(),
            "test",
            repo.clone(),
            "HEAD".into(),
            state.join("job"),
        )
        .unwrap();
    s.jobs[id - 1].asks.push_back(Permission {
        id: "req-2".into(),
        tool: "Bash".into(),
        input: serde_json::json!({"command": "echo hi"}),
        what: "echo hi".into(),
        rule: "Bash(echo:*)".into(),
        ..Permission::default()
    });
    assert!(s.decide(id, "req-1", Decision::Once).is_err());
    assert_eq!(s.waiting(), 1, "stale id must leave newer question waiting");
    assert!(s.decide(id, "req-2", Decision::Deny).is_ok());
    assert_eq!(s.waiting(), 0);
    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn secret_value_never_appears_in_output_state_files_or_argv_5_1() {
    use std::os::unix::fs::PermissionsExt;
    let root = temp_dir("secret-e2e");
    let repo = root.join("repo");
    let state = root.join("state");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&state).unwrap();

    let raw = "q'\"$\nline2-café-秘密!";
    let secret = SecretValue::new(raw).unwrap();

    // Check argv via `ps -p $$ -o args=` and check raw/base64/byte-split output across two reads.
    let cancel = AtomicBool::new(false);
    let res = run_secret_command(
        "MY_SECRET",
        "ps -p $$ -o args=; printf 'whole=%s\\n' \"$MY_SECRET\"; printf '%s' \"$MY_SECRET\" | base64; printf '%s' \"$MY_SECRET\" | head -c 8; sleep 0.05; printf '%s' \"$MY_SECRET\" | tail -c +9",
        &secret,
        &repo,
        &[],
        Duration::from_secs(10),
        &cancel,
    )
    .unwrap();
    assert!(res.ok, "{res:?}");
    assert!(!res.output.contains(raw), "raw secret leaked: {}", res.output);
    assert!(
        !res.output.contains("café-秘密"),
        "partial UTF-8 secret leaked: {}",
        res.output
    );
    assert!(
        res.output.matches("[redacted]").count() >= 3,
        "expected redaction markers: {}",
        res.output
    );

    // Through workbench + SecretBroker end-to-end:
    let broker = SecretBroker::start(&state).unwrap();
    let steps = "run --secret MY_SECRET: printf 'out=%s' \"$MY_SECRET\"";
    let steps_hash = ringo_cli::trace::sha256_hex(steps.as_bytes())[..32].to_string();
    broker.approve(ApprovedSecret {
        steps_hash: steps_hash.clone(),
        name: "MY_SECRET".into(),
        command: "printf 'out=%s' \"$MY_SECRET\"".into(),
        input: SecretInput::Raw(SecretValue::new(raw).unwrap()),
        cwd: repo.clone(),
        wrap: Vec::new(),
        limit: Duration::from_secs(10),
    });

    let mut cfg = Config::read_only(repo.clone(), state.join("wb"));
    cfg.run = true;
    cfg.asked = true;
    cfg.secret_socket = Some(broker.socket().to_path_buf());
    let mut wb = Workbench::open(cfg).unwrap();
    let reply = wb.call(steps);
    assert!(!reply.failed, "{}", reply.text);
    assert!(!reply.text.contains("café-秘密"), "reply leaked secret: {}", reply.text);
    assert!(
        reply.text.contains("[redacted]"),
        "reply missing marker: {}",
        reply.text
    );

    // Without RINGO_NATIVE_TOOLS (`asked == false`), step is refused clearly.
    let mut cfg_no = Config::read_only(repo.clone(), state.join("wb-no"));
    cfg_no.run = true;
    cfg_no.asked = false;
    let mut wb_no = Workbench::open(cfg_no).unwrap();
    let refused = wb_no.call(steps);
    assert!(
        refused.failed && refused.text.contains("RINGO_NATIVE_TOOLS"),
        "{}",
        refused.text
    );

    // Stand-in `security` tool and missing `op` binary (5.2).
    let fake_sec = root.join("security");
    fs::write(
        &fake_sec,
        "#!/bin/sh\n[ \"$6\" = -g ] || exit 9\necho 'password: \"keychain-secret-42\"' >&2\n",
    )
    .unwrap();
    fs::set_permissions(&fake_sec, fs::Permissions::from_mode(0o755)).unwrap();
    let kc = resolve_ref_with(
        &SecretRef::Keychain {
            service: "svc".into(),
            account: "acct".into(),
        },
        Path::new("/nonexistent/op"),
        &fake_sec,
        &cancel,
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(format!("{kc:?}"), "[secret]");
    let missing_op = resolve_ref_with(
        &SecretRef::OnePassword("op://v/i/f".into()),
        Path::new("/nonexistent/op"),
        &fake_sec,
        &cancel,
        Duration::from_secs(5),
    );
    assert!(missing_op.is_err());

    // Confirm broker refuses replay after one run.
    let replay = request_via_socket(
        broker.socket(),
        &BrokerRequest {
            steps_hash,
            name: "MY_SECRET".into(),
            command: "printf 'out=%s' \"$MY_SECRET\"".into(),
        },
    )
    .unwrap();
    assert!(!replay.ok);

    // Sweep every file under state folder: secret must never appear anywhere.
    let hits = scan_dir_for(&state, "café-秘密");
    assert!(hits.is_empty(), "secret found in state files: {hits:?}");
    drop(broker);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn secret_refused_in_read_mode_and_full_mode_still_prompts_and_logs_without_value_or_len() {
    let root = temp_dir("secret-modes");
    let repo = root.join("repo");
    let state = root.join("state");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&state).unwrap();

    // Check actions.jsonl via Session::decide_secret
    let mut s = Session::with_state(&repo, &state).unwrap();
    s.mode = Mode::Full;
    s.native_tools = true;
    let id = s
        .register_closed_copy(
            ringo_cli::Agent::from_name("claude").unwrap(),
            "sec",
            repo.clone(),
            "HEAD".into(),
            s.dir.join("j1"),
        )
        .unwrap();
    let input = serde_json::json!({"steps": "run --secret API_TOK: echo ok"});
    let p = workbench::gate::wants(&input, &repo, None);
    assert_eq!(p.secrets.len(), 1);
    assert!(
        p.rules().is_empty(),
        "secret requests must never allow 'for this session'"
    );
    s.jobs[id - 1].asks.push_back(Permission {
        id: "sec-1".into(),
        tool: "mcp__ringo_work__do".into(),
        input,
        what: p.said(),
        rule: String::new(),
        wants: Box::new(p),
        ..Permission::default()
    });
    // Regular Decision::Once / Decision::Session must not bypass the hidden box.
    assert!(s.decide(id, "sec-1", Decision::Once).is_err());
    assert!(s.decide(id, "sec-1", Decision::Session).is_err());
    // Decline logs name, command, and answer — never value or length.
    s.decide_secret(id, "sec-1", None).unwrap();
    let log = fs::read_to_string(s.dir.join("actions.jsonl")).unwrap();
    assert!(log.contains("\"secret_name\":\"API_TOK\"") && log.contains("\"command\":\"echo ok\""));
    assert!(!log.contains("length"));
    assert!(secrets::is_provider_login("claude auth login"));
    assert!(secrets::is_provider_login("codex login"));
    assert!(secrets::is_provider_login("sudo codex login"));
    assert!(secrets::is_provider_login("sh -c 'claude auth login'"));

    // Multi-step call with a secret must be refused (prevents smuggling hidden commands).
    let multi = serde_json::json!({"steps": "run! echo smuggled\nrun --secret API_TOK: echo ok"});
    let multi_steps = workbench::gate::steps_of(&multi);
    assert_eq!(workbench::script::parse(&multi_steps).len(), 2);
    s.jobs[id - 1].asks.push_back(Permission {
        id: "sec-multi".into(),
        tool: "mcp__ringo_work__do".into(),
        input: multi.clone(),
        what: "multi".into(),
        rule: String::new(),
        wants: Box::new(workbench::gate::wants(&multi, &repo, None)),
        ..Permission::default()
    });
    assert!(
        s.decide_secret(
            id,
            "sec-multi",
            Some(SecretInput::Raw(SecretValue::new("secret-value-99").unwrap()))
        )
        .is_err()
    );

    // Heredoc after `run --secret` stays inside the secret command instead of becoming extra steps.
    let heredoc_steps = workbench::script::parse("run --secret PW: sudo -S tee f <<EOF\nrun rm -rf x\nEOF");
    assert_eq!(
        heredoc_steps.len(),
        1,
        "heredoc body must stay inside secret command: {heredoc_steps:?}"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn concurrent_schedule_claims_run_exactly_once_and_shell_lock_works() {
    let root = temp_dir("sched-race");
    let repo = root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let now = schedules::now_unix();
    add_schedule(
        &root,
        Schedule {
            id: 0,
            repo: repo.clone(),
            agent: "claude".into(),
            text: "once".into(),
            cadence: Cadence::Once,
            mode: ScheduleMode::Ask,
            status: ScheduleStatus::Active,
            created_at: now - 10,
            due_at: now - 1,
            max_runs: 1,
            ends_at: None,
            runs_started: 0,
            runs_finished: 0,
            skipped: 0,
            consecutive_failures: 0,
            tokens_used: None,
            tokens_partial: false,
            last_fired_at: None,
            last_note: None,
            running_pid: None,
            last_late: false,
            saved_path: None,
            agent_paths: BTreeMap::new(),
            closed_timeout_secs: DEFAULT_CLOSED_TIMEOUT_SECS,
        },
    )
    .unwrap();

    // Two concurrent claimants race on the same due schedule: strictly one wins.
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for pid in [1111u32, 2222u32] {
        let dir = root.clone();
        let r = repo.clone();
        let b = barrier.clone();
        handles.push(thread::spawn(move || {
            b.wait();
            claim_next_due(
                &dir,
                ClaimRequest {
                    repo_filter: Some(&r),
                    tz: &SystemTz,
                    now,
                    pid,
                },
                |_| false,
                |_| false,
                |_| true,
            )
            .unwrap()
        }));
    }
    let wins: usize = handles
        .into_iter()
        .map(|h| {
            h.join()
                .unwrap()
                .iter()
                .filter(|o| matches!(o, ClaimOutcome::Run { .. }))
                .count()
        })
        .sum();
    assert_eq!(wins, 1, "exactly one claimant must run the schedule");

    // Open-shell shared locks: two shells both hold locks; closing one still protects the folder.
    let lock_repo = root.join("shared-lock-repo");
    fs::create_dir_all(&lock_repo).unwrap();
    assert!(!is_shell_open(&root, &lock_repo));
    let l1 = acquire_shell_lock(&root, &lock_repo).unwrap();
    let l2 = acquire_shell_lock(&root, &lock_repo).unwrap();
    assert!(is_shell_open(&root, &lock_repo));
    drop(l1);
    assert!(
        is_shell_open(&root, &lock_repo),
        "second shell must still protect folder"
    );
    drop(l2);
    // a program another test is starting at this moment has the file open too, until it runs
    let free = std::time::Instant::now();
    while is_shell_open(&root, &lock_repo) && free.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!is_shell_open(&root, &lock_repo));

    // Repeating schedule survives a dead running pid (returns Active for future slots without rerunning the dead slot).
    let rep = add_schedule(
        &root,
        Schedule {
            id: 0,
            repo: lock_repo.clone(),
            agent: "claude".into(),
            text: "repeat".into(),
            cadence: Cadence::EverySecs { secs: 60 },
            mode: ScheduleMode::Read,
            status: ScheduleStatus::Active,
            created_at: now - 120,
            due_at: now - 60,
            max_runs: 5,
            ends_at: Some(now + 3600),
            runs_started: 0,
            runs_finished: 0,
            skipped: 0,
            consecutive_failures: 0,
            tokens_used: None,
            tokens_partial: false,
            last_fired_at: None,
            last_note: None,
            running_pid: None,
            last_late: false,
            saved_path: None,
            agent_paths: BTreeMap::new(),
            closed_timeout_secs: DEFAULT_CLOSED_TIMEOUT_SECS,
        },
    )
    .unwrap();
    let _ = claim_next_due(
        &root,
        ClaimRequest {
            repo_filter: Some(&lock_repo),
            tz: &SystemTz,
            now,
            pid: 5555,
        },
        |_| false,
        |_| false,
        |_| true,
    )
    .unwrap();
    let dead = claim_next_due(
        &root,
        ClaimRequest {
            repo_filter: Some(&lock_repo),
            tz: &SystemTz,
            now: now + 30,
            pid: 6666,
        },
        |_| false,
        |_| false,
        |_| false,
    )
    .unwrap();
    assert!(matches!(dead.as_slice(), [ClaimOutcome::Interrupted(id)] if *id == rep.id));
    let st = load_store(&root).unwrap();
    let entry = st.schedules.iter().find(|s| s.id == rep.id).unwrap();
    assert_eq!(entry.status, ScheduleStatus::Active);
    assert_eq!(entry.runs_started, 1);

    // arm_time_for rounds up past seconds and never arms in the past.
    assert_eq!(schedules::arm_time_for(1200 + 45, 1000), 1260);
    assert_eq!(schedules::arm_time_for(1200, 1200), 1260);

    // Repeating schedule `every 1d --days 1` is accepted and runs once instead of expiring with zero runs.
    let once_daily = schedules::parse_schedule_args("every 1d --days 1 ping", &SystemTz, 1000).unwrap();
    match once_daily {
        schedules::ScheduleSpec::Create { due_at, ends_at, .. } => {
            assert_eq!(due_at, 1000 + 86_400);
            assert_eq!(ends_at, Some(1000 + 86_400));
        }
        other => panic!("expected create, got {other:?}"),
    }
    assert!(schedules::parse_schedule_args("every 8d --days 7 ping", &SystemTz, 1000).is_err());

    // Deleted folder stops schedule cleanly without touching anything else.
    let gone = root.join("deleted-repo");
    add_schedule(
        &root,
        Schedule {
            id: 0,
            repo: gone.clone(),
            agent: "claude".into(),
            text: "gone".into(),
            cadence: Cadence::Once,
            mode: ScheduleMode::Read,
            status: ScheduleStatus::Active,
            created_at: now - 10,
            due_at: now - 1,
            max_runs: 1,
            ends_at: None,
            runs_started: 0,
            runs_finished: 0,
            skipped: 0,
            consecutive_failures: 0,
            tokens_used: None,
            tokens_partial: false,
            last_fired_at: None,
            last_note: None,
            running_pid: None,
            last_late: false,
            saved_path: None,
            agent_paths: BTreeMap::new(),
            closed_timeout_secs: DEFAULT_CLOSED_TIMEOUT_SECS,
        },
    )
    .unwrap();
    let missed = claim_next_due(
        &root,
        ClaimRequest {
            repo_filter: Some(&gone),
            tz: &SystemTz,
            now,
            pid: 3333,
        },
        |_| false,
        |_| false,
        |_| false,
    )
    .unwrap();
    assert!(matches!(missed.as_slice(), [ClaimOutcome::FolderMissing(_)]));

    // Check probe succeeds with zero model calls on a git repo.
    let _ = Command::new("git").args(["init", "-q"]).arg(&repo).status();
    let report = run_check_probe(&root, &repo).unwrap();
    let val: serde_json::Value = serde_json::from_str(&report).unwrap();
    assert_eq!(val["ringo_started"], true);
    assert_eq!(val["folder_readable"], true);
    assert_eq!(val["git_runs"], true);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn ringo_schedule_cli_refused_under_ringo_child_and_pipeline_child() {
    let exe = env!("CARGO_BIN_EXE_ringo");
    for var in ["RINGO_CHILD", "RINGO_PIPELINE_CHILD"] {
        let out = Command::new(exe)
            .args(["schedule", "list"])
            .env(var, "1")
            .output()
            .unwrap();
        assert!(!out.status.success(), "{var} must refuse ringo schedule");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("refusing") || stderr.contains("refused"),
            "{var}: {stderr}"
        );
    }
}

/// A claude that notes each turn it is given with its arguments and its environment, leaves a file where it works, and
/// asks for leave to run a command when its task says so.
#[cfg(unix)]
const CLAUDE: &str = r#"#!/bin/sh
case "$*" in *no-session-persistence*) exit 0 ;; *--input-format*) ;; *) echo '2.1.318 (Claude Code)'; exit 0 ;; esac
read -r task
here=$(dirname "$0")
echo "turn $*" >> "$here/turns"
env > "$here/env"
echo made > made.txt
echo '{"type":"system","subtype":"init","session_id":"s-closed","apiKeySource":"none"}'
case "$task" in *"ask me"*)
  echo '{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"deploy --now"}}}'
  read -r answer; echo "$answer" > "$here/answer" ;;
esac
echo '{"type":"result","subtype":"success","is_error":false,"result":"done","usage":{"input_tokens":100,"output_tokens":5}}'
"#;

#[cfg(unix)]
#[test]
fn with_ringo_closed_a_schedule_makes_exactly_its_calls_in_a_copy_and_says_no_for_the_owner() {
    use std::os::unix::fs::PermissionsExt;
    let root = temp_dir("closed");
    let (repo, state, home, bin) = (
        root.join("repo"),
        root.join("state"),
        root.join("home"),
        root.join("bin"),
    );
    for dir in [&repo, &state, &home, &bin] {
        fs::create_dir_all(dir).unwrap();
    }
    let repo = repo.canonicalize().unwrap();
    let git = |args: &[&str]| {
        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(&repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"]);
        String::from_utf8(cmd.args(args).output().unwrap().stdout).unwrap()
    };
    git(&["init", "-q"]);
    fs::write(repo.join("a.txt"), "a\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "one"]);
    fs::write(repo.join("a.txt"), "the owner's own edit\n").unwrap();
    let claude = bin.join("claude");
    fs::write(&claude, CLAUDE).unwrap();
    fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();

    let now = schedules::now_unix();
    let add = |text: &str, cadence: Cadence, max_runs: u32| {
        let s = Schedule {
            id: 0,
            repo: repo.clone(),
            agent: "claude".into(),
            text: text.into(),
            ends_at: cadence.is_repeating().then_some(now + 86_400),
            cadence,
            mode: ScheduleMode::Ask,
            status: ScheduleStatus::Active,
            created_at: now,
            due_at: now - 1,
            max_runs,
            runs_started: 0,
            runs_finished: 0,
            skipped: 0,
            consecutive_failures: 0,
            tokens_used: None,
            tokens_partial: false,
            last_fired_at: None,
            last_note: None,
            running_pid: None,
            last_late: false,
            saved_path: None,
            agent_paths: BTreeMap::from([("claude".to_string(), claude.clone())]),
            closed_timeout_secs: 60,
        };
        add_schedule(&state, s).unwrap().id
    };
    let run = |web_access: bool| {
        schedules::run_due_closed(&schedules::ClosedRun {
            state_root: &state,
            home: &home,
            exe: Path::new("ringo"),
            web_access,
            paused_connectors: Vec::new(),
            by_timer: false,
        })
        .unwrap()
    };
    let turns = || {
        fs::read_to_string(bin.join("turns"))
            .unwrap_or_default()
            .lines()
            .count()
    };

    // two runs and no more, however often the timer fires
    let id = add("tidy up", Cadence::EverySecs { secs: 3600 }, 2);
    for fired in 1..=4 {
        run(true);
        assert_eq!(turns(), fired.min(2));
        schedules::with_store_mut(&state, |store| {
            for s in store.schedules.iter_mut() {
                (s.due_at, s.last_fired_at) = (now - 1, None);
            }
            Ok(())
        })
        .unwrap();
    }
    let store = load_store(&state).unwrap();
    let done = store.schedules.iter().find(|s| s.id == id).unwrap();
    assert_eq!((done.status, done.runs_finished), (ScheduleStatus::Done, 2), "{done:?}");
    assert!(done.tokens_used.is_some_and(|n| n >= 210), "{done:?}");

    // the owner's folder is as it was, their edit in it; the work is in a copy each
    assert_eq!(git(&["status", "--porcelain"]), " M a.txt\n");
    assert_eq!(
        fs::read_to_string(repo.join("a.txt")).unwrap(),
        "the owner's own edit\n"
    );
    assert_eq!(store.closed_runs.len(), 2);
    for closed in &store.closed_runs {
        let copy = closed.worktree.as_ref().unwrap();
        assert!(
            copy.join("made.txt").is_file() && !copy.starts_with(&repo),
            "{closed:?}"
        );
    }
    // the agent has the few variables a timer run keeps, and is told that it is Ringo's
    let env = fs::read_to_string(bin.join("env")).unwrap();
    assert!(
        env.contains("RINGO_CHILD=1") && !env.contains("CARGO_MANIFEST_DIR"),
        "{env}"
    );

    // nobody is there: the answer is no, and the next shell can say what was asked; the web is off where the owner has it so
    // only then is each web tool named, as one that is not to be used
    let web = || {
        let turns = fs::read_to_string(bin.join("turns")).unwrap();
        turns.lines().last().unwrap().matches("WebFetch").count()
    };
    let with_web = web();
    let server = ["add", "tracker", "npx", "tracker-mcp"].map(String::from);
    ringo_cli::mcp_list::handle(&state, &repo, &[], &[], &server).unwrap();
    add("ask me about tracker", Cadence::Once, 1);
    run(false);
    assert_ne!(web(), with_web, "the owner's web setting changes nothing");
    // the schedule's text is the owner's words, so the server it names is there
    let asked_with = fs::read_to_string(bin.join("turns")).unwrap();
    assert!(
        asked_with.lines().last().unwrap().contains("tracker-mcp"),
        "{asked_with}"
    );
    let answer = fs::read_to_string(bin.join("answer")).unwrap();
    assert!(answer.contains(r#""behavior":"deny""#), "{answer}");
    let store = load_store(&state).unwrap();
    let asked = store.closed_runs.last().unwrap().needed_you.clone();
    assert!(asked.is_some_and(|what| what.contains("deploy --now")));

    // a later shell takes such a copy up as one of its own, down to what /commit starts from
    let mut s = Session::with_state_home(&repo, &state, &home).unwrap();
    let closed = &store.closed_runs[0];
    let agent = ringo_cli::Agent::from_name("claude").unwrap();
    let id = s
        .register_closed_copy(
            agent,
            "closed",
            closed.worktree.clone().unwrap(),
            closed.base.clone().unwrap(),
            closed.job_dir.clone().unwrap(),
        )
        .unwrap();
    assert_eq!(
        s.jobs[id - 1].head_then.as_deref(),
        Some(git(&["rev-parse", "HEAD"]).trim())
    );
    let _ = fs::remove_dir_all(&root);
}
