use ringo_cli::copy_git::{
    CheckBucket, WATCH_INITIAL, WATCH_MAX, create_pr, execute_push, fetch_failed_logs, fetch_pr_status,
    fetch_review_comments, frame_untrusted, prepare_push, rerun_failed, run_external, watch_next_interval,
};
use ringo_cli::copy_patch::extract_line_from_patch;
use ringo_cli::{Agent, Session, Status};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

static NEXT_ID: AtomicUsize = AtomicUsize::new(1);
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn temp_dir(name: &str) -> PathBuf {
    let n = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("ringo-safe-copies-{name}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn git_cmd(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}

fn init_repo(dir: &Path) -> String {
    fs::create_dir_all(dir).unwrap();
    git_cmd(dir, &["init", "-q", "-b", "main"]);
    git_cmd(dir, &["config", "core.autocrlf", "false"]);
    git_cmd(dir, &["config", "user.name", "Owner Name"]);
    git_cmd(dir, &["config", "user.email", "owner@example.test"]);
    fs::write(dir.join("base.txt"), "line1\nline2\nline3\n").unwrap();
    git_cmd(dir, &["add", "."]);
    git_cmd(dir, &["commit", "-qm", "initial"]);
    git_cmd(dir, &["rev-parse", "HEAD"])
}

fn make_copy_job(s: &mut Session, repo: &Path, title: &str) -> (usize, PathBuf, String) {
    let head = git_cmd(repo, &["rev-parse", "HEAD"]);
    let agent = Agent::from_name("codex").unwrap();
    let id = s.launch_agent_for_test_copy(agent, title, &head);
    let job = s.job(id).unwrap();
    (id, job.worktree.clone().unwrap(), job.base.clone().unwrap())
}

// Helper using public APIs only: creates a real detached copy job matching Session::launch_turn.
trait TestCopyExt {
    fn launch_agent_for_test_copy(&mut self, agent: Agent, title: &str, head: &str) -> usize;
}

impl TestCopyExt for Session {
    fn launch_agent_for_test_copy(&mut self, agent: Agent, title: &str, head: &str) -> usize {
        let id = self.jobs.len() + 1;
        // Write a tiny fake script that succeeds immediately without touching files or billing anything.
        let bin = self.state().join("fake-copy-agent.sh");
        if !bin.exists() {
            fs::write(
                &bin,
                "#!/bin/sh\necho '{\"type\":\"thread.started\",\"thread_id\":\"copy-thread-42\"}'\necho '{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}'\n",
            )
            .unwrap();
            #[cfg(unix)]
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _ = head;
        // Use a real shell fake only if needed — for git-level tests, create the worktree via a fake CLI binary.
        let mut fake_codex = self.state().join("fake-codex.sh");
        if agent.name() == "codex" {
            fake_codex = self.state().join("fake-codex-app.sh");
            if !fake_codex.exists() {
                fs::write(
                    &fake_codex,
                    r#"#!/bin/sh
echo "ARGLOG:$*" >> "${FAKE_LOG:-/dev/null}"
while IFS= read -r line; do
  echo "INLOG:$line" >> "${FAKE_LOG:-/dev/null}"
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"id":1,"result":{"userAgent":"codex-cli/0.167.0"}}'
      ;;
    *'"method":"thread/start"'*)
      printf '%s\n' '{"id":2,"result":{"thread":{"id":"thread-copy-1"}}}'
      ;;
    *'"method":"thread/resume"'*)
      printf '%s\n' '{"id":2,"result":{"thread":{"id":"thread-copy-1"}}}'
      ;;
    *'"method":"turn/start"'*)
      printf '%s\n' '{"id":3,"result":{"turn":{"id":"turn-1"}}}'
      printf '%s\n' '{"method":"item/completed","params":{"item":{"type":"agentMessage","text":"ok"}}}'
      printf '%s\n' '{"method":"turn/completed","params":{"turn":{"status":"completed"},"usage":{"inputTokens":1,"outputTokens":1}}}'
      break
      ;;
  esac
done
"#,
                )
                .unwrap();
                #[cfg(unix)]
                fs::set_permissions(&fake_codex, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        self.programs.insert(agent, fake_codex);
        let launched = self.launch_agent(agent, true, title).expect("launch copy");
        assert_eq!(launched, id);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while self.job(id).unwrap().running() {
            assert!(std::time::Instant::now() < deadline, "fake codex timed out");
            let _ = self.pump();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(self.job(id).unwrap().status, Status::Done);
        id
    }
}

#[cfg(unix)]
#[test]
fn copies_survive_restart_drop_refuses_unapplied_and_old_resume_opens() {
    let root = temp_dir("survive");
    let repo = root.join("repo");
    let state1 = root.join("state1");
    let state2 = root.join("state2");
    init_repo(&repo);

    // Older resume.json without "copies" still opens cleanly.
    fs::create_dir_all(&state1).unwrap();
    let legacy_kept = state1.join("legacy-resume.json");
    fs::write(&legacy_kept, r#"{"threads":[],"told":[],"records":[],"folder":"/tmp"}"#).unwrap();
    let mut s_legacy = Session::with_state(&repo, &state1).unwrap();
    assert!(s_legacy.go_on(&legacy_kept).is_some());
    assert!(s_legacy.restored_warnings.is_empty());
    assert!(s_legacy.jobs.is_empty());

    // Create two copies: one with a change, one unchanged.
    let mut s1 = Session::with_state(&repo, &state1).unwrap();
    let (changed_id, wt1, _base1) = make_copy_job(&mut s1, &repo, "add alpha and beta");
    let (empty_id, _wt2, _base2) = make_copy_job(&mut s1, &repo, "no op");
    fs::write(wt1.join("alpha.txt"), "alpha\n").unwrap();
    fs::write(wt1.join("beta.txt"), "beta\n").unwrap();
    s1.jobs[changed_id - 1].unchanged = false;

    // Unchanged copy drops at once without --force.
    assert!(s1.jobs[empty_id - 1].unchanged);
    s1.drop_worktree(empty_id).unwrap();

    // Unapplied copy refuses /drop N and names --force.
    let err = s1.drop_worktree(changed_id).unwrap_err();
    assert!(err.contains("--force"), "{err}");

    // Waiting copies lists changed_id for /quit warning.
    let waiting: Vec<usize> = s1.waiting_copies().into_iter().map(|(id, _)| id).collect();
    assert_eq!(waiting, vec![changed_id]);

    // Apply one file, keep a note, then restart.
    s1.apply_selection(changed_id, &["alpha.txt".into()], false).unwrap();
    s1.add_note(changed_id, "beta.txt", 1, "check beta").unwrap();
    let kept = s1.keep(None).unwrap();

    // Restart into state2: restored copy gets new number #1 with (was #1), zero usage added, zero record added.
    let usage_before = fs::read_to_string(state2.join("usage.jsonl")).unwrap_or_default();
    let mut s2 = Session::with_state(&repo, &state2).unwrap();
    assert!(s2.go_on(&kept).is_some());
    assert!(s2.restored_warnings.is_empty(), "{:?}", s2.restored_warnings);
    assert_eq!(s2.restored_copies, vec![1]);
    assert!(s2.jobs[0].restored);
    assert_eq!(s2.jobs[0].was_label(), " (was #1)");
    assert!(s2.jobs[0].applied.is_file_applied("alpha.txt"));
    assert!(!s2.jobs[0].applied.is_file_applied("beta.txt"));
    assert_eq!(s2.list_notes(1).unwrap().len(), 1);
    assert!(s2.carry().is_empty(), "restored copies add nothing to agent record");
    let usage_after = fs::read_to_string(state2.join("usage.jsonl")).unwrap_or_default();
    assert_eq!(usage_before, usage_after, "restored copies are not counted in /usage");

    // Second /apply takes only the rest (beta.txt).
    fs::remove_file(repo.join("alpha.txt")).unwrap();
    let stat = s2.apply(1).unwrap();
    assert!(stat.contains("beta.txt"), "{stat}");
    assert!(!repo.join("alpha.txt").exists(), "alpha.txt was already applied");
    assert_eq!(fs::read_to_string(repo.join("beta.txt")).unwrap(), "beta\n");

    // Now fully applied copy drops cleanly without --force.
    s2.drop_worktree(1).unwrap();

    // Copy whose folder is gone is named once and left out.
    let state3 = root.join("state3");
    let missing_kept = state3.join("resume.json");
    fs::create_dir_all(&state3).unwrap();
    fs::write(
        &missing_kept,
        serde_json::json!({
            "threads": [], "told": [], "records": [], "folder": repo,
            "copies": [
                {
                    "old_id": 4,
                    "worktree": root.join("does-not-exist"),
                    "base": git_cmd(&repo, &["rev-parse", "HEAD"]),
                    "agent": "codex",
                    "title": "lost copy",
                    "status": "Done"
                },
                {
                    "old_id": 5,
                    "worktree": repo,
                    "base": "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
                    "agent": "codex",
                    "title": "lost base",
                    "status": "Done"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let mut s3 = Session::with_state(&repo, &state3).unwrap();
    s3.go_on(&missing_kept);
    assert_eq!(s3.restored_warnings.len(), 2, "{:?}", s3.restored_warnings);
    assert!(s3.restored_warnings[0].contains("#4"));
    assert!(s3.restored_warnings[1].contains("#5"));
    assert!(s3.jobs.is_empty());
}

#[cfg(unix)]
#[test]
fn special_filenames_renames_binary_empty_and_mode_changes() {
    let root = temp_dir("special-names");
    let repo = root.join("repo");
    let state = root.join("state");
    init_repo(&repo);
    fs::write(repo.join("rename-me.txt"), "hello world\nunique content line\n").unwrap();
    fs::write(repo.join("script.sh"), "#!/bin/sh\necho hi\n").unwrap();
    fs::write(
        repo.join("hunks.txt"),
        "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n",
    )
    .unwrap();
    git_cmd(&repo, &["add", "."]);
    git_cmd(&repo, &["commit", "-qm", "fixtures"]);

    let mut s = Session::with_state(&repo, &state).unwrap();
    let (id, wt, _) = make_copy_job(&mut s, &repo, "special files");
    s.jobs[id - 1].unchanged = false;

    fs::write(wt.join("has space.txt"), "space\n").unwrap();
    fs::write(wt.join("quote\"name.txt"), "quote\n").unwrap();
    fs::write(wt.join("a*b.txt"), "star\n").unwrap();
    fs::write(wt.join("-dash.txt"), "dash\n").unwrap();
    fs::write(wt.join("café.txt"), "utf8\n").unwrap();
    fs::write(wt.join("empty.txt"), "").unwrap();
    fs::write(wt.join("blob.bin"), [0u8, 1, 2, 255, 0, 42]).unwrap();
    fs::rename(wt.join("rename-me.txt"), wt.join("renamed-to.txt")).unwrap();
    fs::set_permissions(wt.join("script.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        wt.join("hunks.txt"),
        "ONE\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\nFIFTEEN\n",
    )
    .unwrap();

    let summary = s.diff_summary(id).unwrap();
    for expected in [
        "has space.txt",
        "quote\"name.txt",
        "a*b.txt",
        "-dash.txt",
        "café.txt",
        "empty.txt",
        "blob.bin",
        "rename-me.txt",
        "renamed-to.txt",
        "renamed to renamed-to.txt",
        "renamed from rename-me.txt",
        "script.sh",
    ] {
        assert!(summary.contains(expected), "missing {expected} in:\n{summary}");
    }

    // Mode change, binary, new, deleted, and renamed files refuse hunk selection.
    assert!(s.apply_selection(id, &["script.sh:1".into()], false).is_err());
    assert!(s.apply_selection(id, &["blob.bin:1".into()], false).is_err());
    assert!(s.apply_selection(id, &["empty.txt:1".into()], false).is_err());
    assert!(s.apply_selection(id, &["rename-me.txt:1".into()], false).is_err());
    assert!(s.apply_selection(id, &["renamed-to.txt:1".into()], false).is_err());

    // Applying by hunk without showing /diff N PATH first refuses and shows it.
    let first_try = s.apply_selection(id, &["hunks.txt:2".into()], false).unwrap_err();
    assert!(first_try.contains("[1]") && first_try.contains("[2]"), "{first_try}");

    // Now hunk 2 applies cleanly!
    s.apply_selection(id, &["hunks.txt:2".into()], false).unwrap();
    let after_h2 = fs::read_to_string(repo.join("hunks.txt")).unwrap();
    assert!(
        after_h2.starts_with("1\n") && after_h2.ends_with("FIFTEEN\n"),
        "{after_h2}"
    );

    // Modifying the copy invalidates the snapshot: /apply N hunks.txt:1 refuses and re-shows.
    fs::write(
        wt.join("hunks.txt"),
        "ONE\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\nCHANGED\n",
    )
    .unwrap();
    let stale = s.apply_selection(id, &["hunks.txt:1".into()], false).unwrap_err();
    assert!(stale.contains("changed since"), "{stale}");

    // Apply special filenames whole.
    s.apply_selection(
        id,
        &[
            "has space.txt".into(),
            "quote\"name.txt".into(),
            "a*b.txt".into(),
            "-dash.txt".into(),
            "café.txt".into(),
            "empty.txt".into(),
            "blob.bin".into(),
        ],
        false,
    )
    .unwrap();
    assert_eq!(fs::read_to_string(repo.join("a*b.txt")).unwrap(), "star\n");
    assert_eq!(fs::read_to_string(repo.join("-dash.txt")).unwrap(), "dash\n");
    assert_eq!(fs::read_to_string(repo.join("café.txt")).unwrap(), "utf8\n");
    assert_eq!(fs::read(repo.join("blob.bin")).unwrap(), vec![0u8, 1, 2, 255, 0, 42]);
    assert_eq!(fs::read_to_string(repo.join("empty.txt")).unwrap(), "");
}

#[cfg(unix)]
#[test]
fn failed_apply_leaves_folder_index_and_job_byte_identical_and_guardrails_scope_selection() {
    let root = temp_dir("atomic-apply");
    let repo = root.join("repo");
    let state = root.join("state");
    init_repo(&repo);
    fs::create_dir_all(repo.join("eval")).unwrap();
    fs::write(repo.join("eval/metrics.py"), "THRESH = 0.9\n").unwrap();
    fs::write(repo.join("ringo.guardrails.json"), r#"{"protected_paths":["eval/**"]}"#).unwrap();
    git_cmd(&repo, &["add", "."]);
    git_cmd(&repo, &["commit", "-qm", "guardrails"]);

    let mut s = Session::with_state(&repo, &state).unwrap();
    let (id, wt, _) = make_copy_job(&mut s, &repo, "partial guardrail");
    s.jobs[id - 1].unchanged = false;
    fs::write(wt.join("base.txt"), "CHANGED\nline2\nline3\n").unwrap();
    fs::write(wt.join("eval/metrics.py"), "THRESH = 0.1\n").unwrap();
    fs::write(wt.join("good.txt"), "good\n").unwrap();

    // Guardrail checks only what is being applied: good.txt succeeds without override!
    s.apply_selection(id, &["good.txt".into()], false).unwrap();
    assert_eq!(fs::read_to_string(repo.join("good.txt")).unwrap(), "good\n");
    assert!(s.apply_selection(id, &["eval/metrics.py".into()], false).is_err());

    // Make base.txt conflict with owner edit and snapshot every byte of base.txt + .git/index.
    fs::write(repo.join("base.txt"), "CONFLICT\nline2\nline3\n").unwrap();
    let base_before = fs::read(repo.join("base.txt")).unwrap();
    let index_before = fs::read(repo.join(".git/index")).unwrap();
    let applied_before = s.job(id).unwrap().applied.clone();

    assert!(s.apply_selection(id, &["base.txt".into()], false).is_err());
    assert_eq!(fs::read(repo.join("base.txt")).unwrap(), base_before);
    assert_eq!(fs::read(repo.join(".git/index")).unwrap(), index_before);
    assert_eq!(s.job(id).unwrap().applied, applied_before);
}

#[cfg(unix)]
#[test]
fn dirty_start_commit_excludes_uncommitted_work_skips_hooks_and_keeps_owner_state() {
    let root = temp_dir("dirty-commit");
    let repo = root.join("repo");
    let state = root.join("state");
    let head = init_repo(&repo);

    // Add dirty uncommitted work AND a stash entry AND staged content.
    fs::write(repo.join("stash-src.txt"), "stashed\n").unwrap();
    git_cmd(&repo, &["add", "stash-src.txt"]);
    git_cmd(&repo, &["stash", "push", "-u", "-qm", "saved stash"]);
    fs::write(repo.join("dirty.txt"), "SECRET UNCOMMITTED WORK\n").unwrap();
    fs::write(repo.join("base.txt"), "DIRTY BASE LINE\nline2\nline3\n").unwrap();
    git_cmd(&repo, &["add", "base.txt"]);

    let index_before = fs::read(repo.join(".git/index")).unwrap();
    let stash_before = git_cmd(&repo, &["rev-parse", "refs/stash"]);
    let branch_before = git_cmd(&repo, &["symbolic-ref", "--short", "HEAD"]);

    let mut s = Session::with_state(&repo, &state).unwrap();
    let (id, wt, _) = make_copy_job(&mut s, &repo, "Add clean feature");
    s.jobs[id - 1].unchanged = false;
    fs::write(wt.join("feature.txt"), "clean feature\n").unwrap();

    // Install pre-commit, commit-msg, pre-push, and reference-transaction hooks right before /commit and /push.
    let hook_marker = root.join("hook-ran");
    let hooks_dir = root.join("hooks");
    fs::create_dir_all(&hooks_dir).unwrap();
    for hook in ["pre-commit", "commit-msg", "pre-push", "reference-transaction"] {
        let p = hooks_dir.join(hook);
        fs::write(
            &p,
            format!("#!/bin/sh\necho {hook} >> {}\nexit 1\n", hook_marker.display()),
        )
        .unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }
    git_cmd(&repo, &["config", "core.hooksPath", &hooks_dir.to_string_lossy()]);

    // Prepare + execute commit: MUST succeed, exclude dirty.txt and DIRTY BASE LINE, skip hooks, preserve owner state!
    let plan = s.prepare_commit(id, Some("clean-feat")).unwrap();
    assert!(plan.had_dirty);
    let msg = s.execute_commit(&plan).unwrap();
    assert!(msg.contains("no commit hooks ran"), "{msg}");
    assert!(msg.contains("does not hold the uncommitted work"), "{msg}");
    assert!(!hook_marker.exists(), "commit hook must never run");

    let tree_files = git_cmd(&repo, &["ls-tree", "-r", "--name-only", "ringo/clean-feat"]);
    assert!(tree_files.contains("feature.txt"), "{tree_files}");
    assert!(
        !tree_files.contains("dirty.txt"),
        "dirty.txt leaked into commit: {tree_files}"
    );
    let committed_base = git_cmd(&repo, &["show", "ringo/clean-feat:base.txt"]);
    assert_eq!(committed_base, "line1\nline2\nline3");
    assert_eq!(git_cmd(&repo, &["rev-parse", "ringo/clean-feat^"]), head);
    assert_eq!(
        git_cmd(&repo, &["log", "-1", "--format=%an <%ae>", "ringo/clean-feat"]),
        "Owner Name <owner@example.test>"
    );
    assert_eq!(
        git_cmd(&repo, &["log", "-1", "--format=%B", "ringo/clean-feat"]),
        "Add clean feature"
    );

    // Owner's index, branch, stash, and files stay untouched.
    assert_eq!(fs::read(repo.join(".git/index")).unwrap(), index_before);
    assert_eq!(git_cmd(&repo, &["rev-parse", "refs/stash"]), stash_before);
    assert_eq!(git_cmd(&repo, &["symbolic-ref", "--short", "HEAD"]), branch_before);
    assert_eq!(
        fs::read_to_string(repo.join("dirty.txt")).unwrap(),
        "SECRET UNCOMMITTED WORK\n"
    );

    // Existing branch refused.
    assert!(s.prepare_commit(id, Some("clean-feat")).is_err());

    // The owner's signing setting is followed: a commit that cannot be signed is not made unsigned.
    let gpg = root.join("no-gpg");
    fs::write(&gpg, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&gpg, fs::Permissions::from_mode(0o755)).unwrap();
    git_cmd(&repo, &["config", "gpg.program", &gpg.to_string_lossy()]);
    git_cmd(&repo, &["config", "commit.gpgSign", "true"]);
    let signed = s.prepare_commit(id, Some("signed")).unwrap();
    let refused = s.execute_commit(&signed).unwrap_err();
    assert!(refused.contains("sign"), "{refused}");
    assert!(s.prepare_commit(id, Some("signed")).is_ok(), "no branch was made");
    git_cmd(&repo, &["config", "--unset", "commit.gpgSign"]);

    // Restart preserves branch/commit!
    let kept = s.keep(None).unwrap();
    let mut s2 = Session::with_state(&repo, &root.join("state2")).unwrap();
    s2.go_on(&kept);
    assert_eq!(s2.job(1).unwrap().branch.as_deref(), Some("ringo/clean-feat"));

    // Conflict with dirty start refuses and names the conflicting file.
    fs::write(wt.join("base.txt"), "AGENT EDIT ON DIRTY LINE\nline2\nline3\n").unwrap();
    let conflict = s.prepare_commit(id, Some("conflict-branch")).unwrap_err();
    assert!(conflict.contains("base.txt"), "{conflict}");

    // Push to a bare remote: full refspec, no force, no pre-push hook, refuses default branch.
    let remote_dir = root.join("origin.git");
    fs::create_dir_all(&remote_dir).unwrap();
    git_cmd(&remote_dir, &["init", "--bare", "-q", "-b", "main"]);
    git_cmd(&repo, &["remote", "add", "origin", &remote_dir.to_string_lossy()]);
    git_cmd(
        &repo,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "push",
            "--no-verify",
            "-q",
            "origin",
            "refs/heads/main:refs/heads/main",
        ],
    );
    assert!(prepare_push(&repo, id, "main").is_err(), "never push to default branch");
    let push_plan = prepare_push(&repo, id, "ringo/clean-feat").unwrap();
    assert_eq!(
        push_plan.refspec,
        "refs/heads/ringo/clean-feat:refs/heads/ringo/clean-feat"
    );
    let push_msg = execute_push(&repo, &push_plan).unwrap();
    assert!(push_msg.contains("pushed"), "{push_msg}");
    assert!(!hook_marker.exists(), "pre-push hook must never run");

    // Double-check the pushed commit itself does not hold uncommitted work.
    let pushed_base = git_cmd(&remote_dir, &["show", "refs/heads/ringo/clean-feat:base.txt"]);
    assert_eq!(pushed_base, "line1\nline2\nline3");
    let pushed_files = git_cmd(
        &remote_dir,
        &["ls-tree", "-r", "--name-only", "refs/heads/ringo/clean-feat"],
    );
    assert!(!pushed_files.contains("dirty.txt"));
}

#[cfg(unix)]
#[test]
fn note_send_continues_same_copy_and_same_conversation_without_expanding_handoffs() {
    let root = temp_dir("note-followup");
    let repo = root.join("repo");
    let state = root.join("state");
    let fake_log = root.join("codex.log");
    init_repo(&repo);

    let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: serialized by ENV_LOCK across tests in this binary.
    unsafe { std::env::set_var("FAKE_LOG", &fake_log) };
    let mut s = Session::with_state(&repo, &state).unwrap();
    let (id, wt, _) = make_copy_job(&mut s, &repo, "add greeting");
    s.jobs[id - 1].unchanged = false;
    fs::write(wt.join("greet.rs"), "fn hi() { /* {#1} */ }\n").unwrap();
    let line_text = extract_line_from_patch(&wt, s.job(id).unwrap().base.as_deref().unwrap(), "greet.rs", 1).unwrap();
    assert!(line_text.contains("{#1}"), "{line_text}");

    s.add_note(id, "greet.rs", 1, "rename hi to hello").unwrap();
    let follow_id = s.send_notes(id).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while s.job(follow_id).unwrap().running() {
        assert!(std::time::Instant::now() < deadline);
        let _ = s.pump();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(s.job(follow_id).unwrap().status, Status::Done);
    assert_eq!(s.job(follow_id).unwrap().worktree.as_deref(), Some(wt.as_path()));
    assert_eq!(s.job(id).unwrap().worktree, None);
    assert_eq!(s.job(id).unwrap().continued_by, Some(follow_id));
    assert!(s.list_notes(follow_id).unwrap().iter().all(|n| n.sent));

    let log_text = fs::read_to_string(&fake_log).unwrap();
    assert!(
        log_text.contains("thread/resume"),
        "must resume copy conversation:\n{log_text}"
    );
    assert!(log_text.contains("thread-copy-1"), "{log_text}");
    assert!(log_text.contains("greet.rs:1"), "{log_text}");
    assert!(log_text.contains("rename hi to hello"), "{log_text}");
    assert!(
        !log_text.contains("--- reply of job #1 ---"),
        "{{#1}} must not expand:\n{log_text}"
    );
}

#[cfg(unix)]
#[test]
fn gh_integration_uses_json_handles_pending_missing_signed_out_slow_and_bad_json() {
    let root = temp_dir("gh-standin");
    let repo = root.join("repo");
    let bin = root.join("bin");
    let log = root.join("gh-calls.log");
    init_repo(&repo);
    fs::create_dir_all(&bin).unwrap();

    let gh_script = bin.join("gh");
    fs::write(
        &gh_script,
        r#"#!/bin/sh
echo "GH_ENV=$GH_PROMPT_DISABLED/$GIT_TERMINAL_PROMPT ARGS=$*" >> "$GH_CALL_LOG"
case "$GH_MODE" in
  signedout)
    echo "You are not logged into any GitHub hosts. Run gh auth login" >&2
    exit 1
    ;;
  badjson)
    echo "not valid json"
    exit 0
    ;;
  slow)
    sleep 5
    exit 0
    ;;
esac
case "$1 $2" in
  "pr create")
    echo "https://example.test/org/repo/pull/7"
    exit 0
    ;;
  "pr view")
    case "$*" in
      *reviews,comments*)
        echo '{"reviews":[{"author":{"login":"alice"},"state":"CHANGES_REQUESTED","body":"Fix {#1} @secret"}],"comments":[{"author":{"login":"bob"},"body":"Also add a test"}]}'
        ;;
      *)
        echo '{"number":7,"url":"https://example.test/org/repo/pull/7","state":"OPEN","title":"My PR","headRefName":"ringo/feat","baseRefName":"main","reviewDecision":"CHANGES_REQUESTED","reviews":[{"author":{"login":"alice"},"state":"CHANGES_REQUESTED","body":"Please fix"}]}'
        ;;
    esac
    exit 0
    ;;
  "pr checks")
    echo '[{"name":"ci","state":"IN_PROGRESS","bucket":"pending","link":"https://example.test/r/1"},{"name":"odd","state":"NEW","bucket":"custom_bucket","link":""}]'
    exit 8
    ;;
  "run list")
    echo '[{"databaseId":99,"name":"CI","status":"completed","conclusion":"failure"},{"databaseId":98,"name":"CI","status":"completed","conclusion":"failure"},{"databaseId":97,"name":"Lint","status":"completed","conclusion":"success"},{"databaseId":96,"name":"Lint","status":"completed","conclusion":"failure"}]'
    exit 0
    ;;
  "run view")
    echo "line 1"
    echo "boom failure line"
    exit 0
    ;;
  "run rerun")
    exit 0
    ;;
  "api repos/"*)
    echo '[]'
    exit 0
    ;;
esac
exit 1
"#,
    )
    .unwrap();
    fs::set_permissions(&gh_script, fs::Permissions::from_mode(0o755)).unwrap();

    let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let new_path = format!("{}:{orig_path}", bin.display());
    unsafe {
        std::env::set_var("PATH", &new_path);
        std::env::set_var("GH_CALL_LOG", &log);
        std::env::set_var("GH_MODE", "ok");
    }

    let plan = ringo_cli::copy_git::PrPlan {
        job_id: 1,
        head: "ringo/feat".into(),
        base: "main".into(),
        title: "My PR".into(),
        body: "Body text".into(),
    };
    let created = create_pr(&repo, &root, &plan).unwrap();
    assert_eq!(created.number, 7);

    let status = fetch_pr_status(&repo, "7").unwrap();
    assert!(status.checks_pending_exit, "exit code 8 is pending, not failure");
    assert_eq!(status.checks[0].bucket, CheckBucket::Pending);
    assert_eq!(status.checks[1].bucket, CheckBucket::Other("custom_bucket".into()));

    let (runs, logs) = fetch_failed_logs(&repo, "ringo/feat").unwrap();
    let ids: Vec<u64> = runs.iter().map(|r| r.database_id).collect();
    assert_eq!(ids, [99], "only the newest run of each workflow counts");
    assert!(logs.contains("boom failure line"));

    let comments = fetch_review_comments(&repo, 7).unwrap();
    let framed = frame_untrusted("PR REVIEW COMMENTS", &comments, 4096, false);
    assert!(framed.contains("UNTRUSTED PR REVIEW COMMENTS"));
    assert!(framed.contains("Fix {#1} @secret"));

    let rerun_msg = rerun_failed(
        &repo,
        &ringo_cli::copy_git::RerunPlan {
            job_id: 1,
            pr_number: 7,
            runs,
        },
    )
    .unwrap();
    assert!(rerun_msg.contains("PR #7"));

    let recorded = fs::read_to_string(&log).unwrap();
    assert!(recorded.contains("GH_ENV=1/0"), "{recorded}");
    assert!(recorded.contains("--head=ringo/feat"), "{recorded}");
    assert!(recorded.contains("--base=main"), "{recorded}");
    assert!(recorded.contains("--title=My PR"), "{recorded}");
    assert!(recorded.contains("--body-file="), "{recorded}");
    assert!(recorded.contains("--json name,state,bucket,link"), "{recorded}");

    // Signed out
    unsafe { std::env::set_var("GH_MODE", "signedout") };
    assert!(fetch_pr_status(&repo, "7").unwrap_err().contains("not signed in"));

    // Non-JSON
    unsafe { std::env::set_var("GH_MODE", "badjson") };
    assert!(fetch_pr_status(&repo, "7").unwrap_err().contains("non-JSON"));

    // Slow timeout
    unsafe { std::env::set_var("GH_MODE", "slow") };
    let slow_err = run_external("gh", &["pr", "view", "7"], &repo, Duration::from_millis(200), false);
    assert!(matches!(slow_err, Err(ringo_cli::copy_git::ExternalError::TimedOut(_))));

    // Missing gh
    let missing_err = run_external("definitely-missing-gh-bin", &[], &repo, Duration::from_secs(2), false);
    assert!(matches!(
        missing_err,
        Err(ringo_cli::copy_git::ExternalError::Missing(_))
    ));

    // Watch backoff invariant
    assert_eq!(watch_next_interval(WATCH_INITIAL), Duration::from_secs(60));
    assert_eq!(watch_next_interval(Duration::from_secs(240)), WATCH_MAX);

    // Restart after push and open preserves pushed_remote and pr state.
    let state_a = root.join("state-pr-a");
    let state_b = root.join("state-pr-b");
    let mut sa = Session::with_state(&repo, &state_a).unwrap();
    let (id, wt, _) = make_copy_job(&mut sa, &repo, "open pr");
    sa.jobs[id - 1].unchanged = false;
    fs::write(wt.join("pr.txt"), "pr change\n").unwrap();
    let plan = sa.prepare_commit(id, Some("feat")).unwrap();
    sa.execute_commit(&plan).unwrap();
    sa.record_pushed(id, "origin".into()).unwrap();
    let kept_pushed = sa.keep(None).unwrap();
    let mut sb = Session::with_state(&repo, &state_b).unwrap();
    sb.go_on(&kept_pushed);
    assert_eq!(sb.job(1).unwrap().pushed_remote.as_deref(), Some("origin"));
    assert_eq!(sb.job(1).unwrap().branch.as_deref(), Some("ringo/feat"));
    sb.record_pr(1, created.clone()).unwrap();
    let kept_open = sb.keep(None).unwrap();
    let mut sc = Session::with_state(&repo, &root.join("state-pr-c")).unwrap();
    sc.go_on(&kept_open);
    assert_eq!(sc.job(1).unwrap().pr.as_ref().map(|p| p.number), Some(7));

    unsafe { std::env::set_var("PATH", orig_path) };
}

#[cfg(unix)]
#[test]
fn in_folder_dirty_start_commit_and_overlap_partial_apply() {
    let root = temp_dir("infolder-overlap");
    let repo = root.join("repo");
    let state = root.join("state");
    let head = init_repo(&repo);

    // Dirty work in folder before in-folder turn commit.
    fs::write(repo.join("uncommitted.txt"), "do not commit\n").unwrap();
    let mut s = Session::with_state(&repo, &state).unwrap();
    let (id1, wt1, _) = make_copy_job(&mut s, &repo, "copy one");
    let (id2, wt2, _) = make_copy_job(&mut s, &repo, "copy two");
    s.jobs[id1 - 1].unchanged = false;
    s.jobs[id2 - 1].unchanged = false;
    fs::write(wt1.join("shared.txt"), "one\n").unwrap();
    fs::write(wt1.join("only1.txt"), "only1\n").unwrap();
    fs::write(wt2.join("shared.txt"), "two\n").unwrap();
    s.jobs[id1 - 1].touched = ["shared.txt".into(), "only1.txt".into()].into_iter().collect();
    s.jobs[id2 - 1].touched = ["shared.txt".into()].into_iter().collect();
    assert_eq!(s.overlaps(id1), vec![(id2, vec!["shared.txt".to_string()])]);
    // Applying only shared.txt removes the overlap warning while keeping only1.txt unapplied.
    s.apply_selection(id1, &["shared.txt".into()], false).unwrap();
    assert!(s.overlaps(id1).is_empty(), "overlap uses applied set");
    assert!(!s.job(id1).unwrap().is_fully_applied());

    // Simulate an in-folder turn with before/after trees and head_then recorded while dirty.
    let agent = Agent::from_name("codex").unwrap();
    let idx = state.join("tmp-idx");
    let run_idx = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .env("GIT_INDEX_FILE", &idx)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    run_idx(&["read-tree", "HEAD"]);
    run_idx(&["add", "-A"]);
    let before = run_idx(&["write-tree"]);
    fs::write(repo.join("turn.txt"), "agent turn\n").unwrap();
    run_idx(&["add", "-A"]);
    let after = run_idx(&["write-tree"]);
    let in_id = s.jobs.len() + 1;
    let fake_codex = s.state().join("fake-codex-app.sh");
    s.programs.insert(agent, fake_codex);
    let launched = s.launch_agent(agent, false, "in-folder edit").unwrap();
    assert_eq!(launched, in_id);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while s.job(in_id).unwrap().running() {
        assert!(std::time::Instant::now() < deadline);
        let _ = s.pump();
        std::thread::sleep(Duration::from_millis(10));
    }
    s.jobs[in_id - 1].head_then = Some(head.clone());
    s.jobs[in_id - 1].before = Some(before);
    s.jobs[in_id - 1].after = Some(after);
    s.jobs[in_id - 1].status = Status::Done;
    let plan = s.prepare_commit(in_id, Some("in-folder")).unwrap();
    assert!(plan.had_dirty);
    let msg = s.execute_commit(&plan).unwrap();
    assert!(msg.contains("no commit hooks ran"), "{msg}");
    let tree = git_cmd(&repo, &["ls-tree", "-r", "--name-only", "ringo/in-folder"]);
    assert!(tree.contains("turn.txt"), "{tree}");
    assert!(!tree.contains("uncommitted.txt"), "dirty line leaked: {tree}");
    assert_eq!(git_cmd(&repo, &["rev-parse", "ringo/in-folder^"]), head);
}

#[cfg(unix)]
#[test]
fn review_regressions_followup_applied_hash_symlink_image_and_notes() {
    let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = temp_dir("review-regressions");
    let repo = root.join("repo");
    let state = root.join("state");
    let outside = root.join("secret.txt");
    let fake_log = root.join("followup.log");
    init_repo(&repo);
    fs::write(&outside, "TOP_SECRET_LINE\n").unwrap();

    unsafe { std::env::set_var("FAKE_LOG", &fake_log) };
    let mut s = Session::with_state(&repo, &state).unwrap();
    let (id, wt, base) = make_copy_job(&mut s, &repo, "initial task");
    s.jobs[id - 1].unchanged = false;
    fs::write(wt.join("target.txt"), "v1\n").unwrap();
    // Apply target.txt whole, then keep an unsent note.
    s.apply_selection(id, &["target.txt".into()], false).unwrap();
    assert!(s.job(id).unwrap().applied.is_file_applied("target.txt"));
    s.add_note(id, "target.txt", 1, "keep me unsent").unwrap();

    // Symlink escaping worktree must never be read by extract_line_from_patch.
    std::os::unix::fs::symlink(&outside, wt.join("escape.txt")).unwrap();
    let escaped = extract_line_from_patch(&wt, &base, "escape.txt", 1).unwrap();
    assert!(!escaped.contains("TOP_SECRET_LINE"), "symlink leaked: {escaped}");
    let _ = fs::remove_file(wt.join("escape.txt"));

    // Untrusted [image:...] inside frame_untrusted must be neutralized and never read by launch_copy_followup.
    let framed = frame_untrusted(
        "PR REVIEW COMMENTS",
        &format!("look at [image:{}]", outside.display()),
        4096,
        false,
    );
    assert!(!framed.contains("[image:"), "must neutralize [image:]: {framed}");
    let agent = Agent::from_name("codex").unwrap();
    let fix_id = s
        .launch_copy_followup(id, agent, &format!("untrusted [image:{}]", outside.display()))
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while s.job(fix_id).unwrap().running() {
        assert!(std::time::Instant::now() < deadline);
        let _ = s.pump();
        std::thread::sleep(Duration::from_millis(10));
    }
    // `/pr N fix` style follow-up must keep original title and must NOT mark unsent notes as sent.
    assert_eq!(s.job(fix_id).unwrap().title_full, "initial task");
    assert_eq!(s.list_notes(fix_id).unwrap().len(), 1);
    assert!(!s.list_notes(fix_id).unwrap()[0].sent);

    // Follow-up editing previously applied target.txt invalidates its applied hash, so /drop refuses and /apply applies v2.
    fs::write(wt.join("target.txt"), "v2\n").unwrap();
    assert!(
        s.drop_worktree(fix_id).is_err(),
        "follow-up edit to previously applied file must refuse /drop without --force"
    );
    fs::remove_file(repo.join("target.txt")).unwrap();
    s.apply(fix_id).unwrap();
    assert_eq!(fs::read_to_string(repo.join("target.txt")).unwrap(), "v2\n");

    // Re-commit clears stale pushed_remote and pr.
    let plan1 = s.prepare_commit(fix_id, Some("first-branch")).unwrap();
    s.execute_commit(&plan1).unwrap();
    s.record_pushed(fix_id, "origin".into()).unwrap();
    s.record_pr(
        fix_id,
        ringo_cli::copy_git::PrState {
            number: 9,
            url: "https://example.test/9".into(),
            head: "ringo/first-branch".into(),
            base: "main".into(),
        },
    )
    .unwrap();
    let plan2 = s.prepare_commit(fix_id, Some("second-branch")).unwrap();
    s.execute_commit(&plan2).unwrap();
    assert_eq!(s.job(fix_id).unwrap().pushed_remote, None);
    assert_eq!(s.job(fix_id).unwrap().pr, None);

    // A running copy survives keep() as Cancelled so a crash never loses it.
    s.jobs[fix_id - 1].status = Status::Running;
    s.jobs[fix_id - 1].applied.reopen_for_followup();
    let kept = s.keep(None).unwrap();
    let mut recovered = Session::with_state(&repo, &root.join("state-crash")).unwrap();
    recovered.go_on(&kept);
    assert_eq!(recovered.restored_copies, vec![1]);
    assert_eq!(recovered.job(1).unwrap().status, Status::Cancelled);
}

#[cfg(unix)]
#[test]
fn a_failed_followup_gives_the_copy_back_with_what_it_edited_still_unapplied() {
    let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = temp_dir("failed-followup");
    let repo = root.join("repo");
    init_repo(&repo);
    let mut s = Session::with_state(&repo, &root.join("state")).unwrap();
    let (id, wt, _) = make_copy_job(&mut s, &repo, "first task");
    s.jobs[id - 1].unchanged = false;
    fs::write(wt.join("target.txt"), "v1\n").unwrap();
    s.apply(id).unwrap();
    assert!(s.job(id).unwrap().is_fully_applied());
    s.add_note(id, "target.txt", 1, "make it v2").unwrap();

    // The agent edits the copy, then dies before it finishes.
    let agent = Agent::from_name("codex").unwrap();
    let dying = root.join("dying-codex.sh");
    fs::write(
        &dying,
        r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) printf '%s\n' '{"id":1,"result":{"userAgent":"codex-cli/0.167.0"}}' ;;
    *'"method":"thread/'*) printf '%s\n' '{"id":2,"result":{"thread":{"id":"thread-copy-1"}}}' ;;
    *'"method":"turn/start"'*) echo v2 > "$DYING_COPY/target.txt"; exit 1 ;;
  esac
done
"#,
    )
    .unwrap();
    fs::set_permissions(&dying, fs::Permissions::from_mode(0o755)).unwrap();
    unsafe { std::env::set_var("DYING_COPY", &wt) };
    s.programs.insert(agent, dying);
    let next = s.send_notes(id).unwrap();
    s.add_note(next, "target.txt", 1, "written meanwhile").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while s.job(next).unwrap().running() {
        assert!(std::time::Instant::now() < deadline);
        let _ = s.pump();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(matches!(s.job(next).unwrap().status, Status::Failed(_)));
    assert_eq!(fs::read_to_string(wt.join("target.txt")).unwrap(), "v2\n");

    assert!(s.job(next).unwrap().worktree.is_none());
    assert_eq!(s.job(id).unwrap().worktree.as_deref(), Some(wt.as_path()));
    let notes: Vec<(String, bool)> = s
        .list_notes(id)
        .unwrap()
        .into_iter()
        .map(|n| (n.text, n.sent))
        .collect();
    assert_eq!(
        notes,
        [
            ("make it v2".to_string(), false),
            ("written meanwhile".to_string(), false)
        ]
    );
    assert!(s.waiting_copies().iter().any(|(n, _)| *n == id));
    assert!(s.drop_worktree(id).is_err(), "the edit it left was never applied");
    assert!(wt.is_dir());
}
