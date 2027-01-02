//! The conductor against fake agents in throwaway git repositories (Unix: the fakes are shell scripts).
#![cfg(unix)]

use ringo_cli::task::{ArtifactRef, DecisionStatus, JobRef, TaskUpdate};
use ringo_cli::{Agent, Decision, Kept, Mode, Session, Status, kept, parse::Tokens};

fn agent(name: &str) -> Agent {
    Agent::from_name(name).unwrap()
}
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;
use std::time::{Duration, Instant};

/// A fake `codex app-server`: records its arguments (`.argv`, one a line; `.args`, one line a run), environment,
/// thread request (`.thread`, one line a run) and turn request (`.turn`), runs `act` (shell, with $thread and $turn
/// set) and prints `events`. Thread "t-1".
fn codex_script(act: &str, events: &str) -> String {
    format!(
        r#"#!/bin/sh
for a in "$@"; do printf '%s\n' "$a"; done > "$0.argv"
echo "$@" >> "$0.args"
env > "$0.env"
read -r hello; read -r ready; read -r thread
printf '%s\n' "$thread" >> "$0.thread"
echo '{{"id":1,"result":{{}}}}'
echo '{{"id":2,"result":{{"thread":{{"id":"t-1"}}}}}}'
read -r turn
printf '%s\n' "$turn" > "$0.turn"
{act}
{events}
"#
    )
}

/// A turn's reply, its usage so far (input, cached, output) and its end.
fn codex_done(reply: &str, usage: (u64, u64, u64)) -> String {
    format!(
        r#"echo '{{"method":"item/started","params":{{"threadId":"t-1","item":{{"type":"commandExecution","command":"ls"}}}}}}'
echo '{{"method":"item/completed","params":{{"threadId":"t-1","item":{{"type":"agentMessage","text":"{reply}"}}}}}}'
echo '{{"method":"thread/tokenUsage/updated","params":{{"threadId":"t-1","tokenUsage":{{"total":{{"inputTokens":{},"cachedInputTokens":{},"outputTokens":{}}}}}}}}}'
echo '{{"method":"turn/completed","params":{{"threadId":"t-1","turn":{{"status":"completed"}}}}}}'"#,
        usage.0, usage.1, usage.2
    )
}

/// Edits when its sandbox lets it.
const CODEX_EDITS: &str = r#"case "$thread" in *workspace-write*) echo made > made.txt; printf 'y\nx\n\n' > b.txt; printf '\000\001\002binary' > c.bin
  echo "{\"method\":\"item/started\",\"params\":{\"threadId\":\"t-1\",\"item\":{\"type\":\"fileChange\",\"changes\":[{\"path\":\"$PWD/made.txt\"}]}}}" ;; esac"#;

fn codex_ok() -> String {
    codex_script(CODEX_EDITS, &codex_done("all done", (10, 4, 2)))
}

/// Shell for a fake codex that edits `file` and says so.
fn edits(file: &str, act: &str) -> String {
    format!(
        "{act}; echo \"{{\\\"method\\\":\\\"item/started\\\",\\\"params\\\":{{\\\"threadId\\\":\\\"t-1\\\",\\\"item\\\":{{\\\"type\\\":\\\"fileChange\\\",\\\"changes\\\":[{{\\\"path\\\":\\\"$PWD/{file}\\\"}}]}}}}}}\""
    )
}

/// What the fake codex was last asked to do, in its turn request.
fn turn_text(codex: &Path) -> String {
    let turn: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(format!("{}.turn", codex.display())).unwrap()).unwrap();
    turn["params"]["input"][0]["text"].as_str().unwrap().to_string()
}

fn threads(codex: &Path) -> Vec<serde_json::Value> {
    fs::read_to_string(format!("{}.thread", codex.display()))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn root() -> PathBuf {
    static ONCE: Once = Once::new();
    let root = std::env::temp_dir().join(format!("ringo-cli-test-{}", std::process::id()));
    ONCE.call_once(|| {
        fs::create_dir_all(&root).unwrap();
        // a review asks the claude on PATH how it is signed in: not this machine's own
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let claude = "#!/bin/sh\n[ \"$1\" = auth ] && echo '{\"loggedIn\":true,\"authMethod\":\"claude.ai\"}'\n";
        fs::write(bin.join("claude"), claude).unwrap();
        fs::set_permissions(bin.join("claude"), fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        // SAFETY: set once, before any test reads them.
        unsafe {
            std::env::set_var("RINGO_RELEASE_HOME", root.join("state"));
            std::env::set_var("PATH", path);
        }
    });
    root
}

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(
        ok.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
}

fn repo(name: &str) -> PathBuf {
    let dir = root().join(name);
    fs::create_dir_all(&dir).unwrap();
    git(&dir, &["init", "-q"]);
    fs::write(dir.join("a.txt"), "one\n").unwrap();
    git(&dir, &["add", "."]);
    git(
        &dir,
        &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"],
    );
    dir
}

fn fake(dir: &Path, name: &str, script: &str) -> PathBuf {
    // This process never opens the executable for writing: a child another test thread forks while a write
    // descriptor is open inherits it until its own exec, and exec'ing the script meanwhile fails with "Text file
    // busy" (ETXTBSY). The text goes to a side file, and a separate `cp` process makes the executable.
    let path = dir.join(format!("fake-{name}"));
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let text = std::env::temp_dir().join(format!("ringo-fake-{}-{n}-{name}", std::process::id()));
    fs::write(&text, script).unwrap();
    let copied = Command::new("cp").arg(&text).arg(&path).status().unwrap();
    let _ = fs::remove_file(&text);
    assert!(copied.success(), "cp {} {}", text.display(), path.display());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn wait(s: &mut Session, id: usize) -> Status {
    let deadline = Instant::now() + Duration::from_secs(20);
    while s.job(id).unwrap().running() {
        assert!(Instant::now() < deadline, "job {id} did not finish");
        s.pump();
        std::thread::sleep(Duration::from_millis(20));
    }
    s.job(id).unwrap().status.clone()
}

fn session(repo: &Path, agent: Agent, program: &Path) -> Session {
    let mut s = Session::new(repo).unwrap();
    s.programs.insert(agent, program.to_path_buf());
    s.context_mode = ringo_cli::context_policy::Mode::Static; // hermetic: whatever RINGO_CONTEXT the runner exported
    s
}

#[test]
fn turns_in_the_folder_continue_one_conversation_one_at_a_time_and_undo() {
    let r = repo("read");
    // A resumed thread reports its usage so far, as the real Codex does.
    let events = format!(
        "case \"$thread\" in *thread/resume*)\n{}\n;; *)\n{}\n;; esac",
        codex_done("all done", (20, 8, 4)),
        codex_done("all done", (10, 4, 2))
    );
    let codex = fake(
        &root(),
        "codex-read",
        &codex_script(&format!("sleep 0.3\n{CODEX_EDITS}"), &events),
    );
    let mut s = session(&r, agent("codex"), &codex);
    assert!(!s.dir.starts_with(&r), "state is outside the repository");
    assert_eq!(fs::metadata(&s.dir).unwrap().permissions().mode() & 0o777, 0o700);
    let first = s.launch_agent(agent("codex"), false, "what is a.txt?").unwrap();
    assert!(
        s.launch_agent(agent("codex"), false, "again")
            .unwrap_err()
            .contains("busy")
    );
    assert_eq!(wait(&mut s, first), Status::Done);
    let job = s.job(first).unwrap();
    assert_eq!(job.reply(), "all done");
    assert_eq!(job.tokens.total(), 12);
    assert_eq!(turn_text(&codex), "what is a.txt?");
    let second = s.launch_agent(agent("codex"), false, "and then?").unwrap();
    assert_eq!(wait(&mut s, second), Status::Done);
    assert_eq!(
        s.job(second).unwrap().tokens.total(),
        12,
        "only what the resumed turn added (24 so far)"
    );
    let (args, sent) = (
        fs::read_to_string(format!("{}.args", codex.display())).unwrap(),
        threads(&codex),
    );
    assert!(
        args.lines()
            .all(|l| l.starts_with("app-server") && l.contains("forced_login_method"))
    );
    assert_eq!(
        (sent[0]["method"].as_str(), sent[0]["params"]["sandbox"].as_str()),
        (Some("thread/start"), Some("workspace-write")),
        "ask mode edits here"
    );
    assert_eq!(
        (
            sent[1]["method"].as_str(),
            sent[1]["params"]["threadId"].as_str(),
            sent[1]["params"]["sandbox"].as_str()
        ),
        (Some("thread/resume"), Some("t-1"), Some("workspace-write"))
    );
    // The first turn's edits landed in the folder and are known; the second wrote the same again, so changed nothing.
    assert_eq!(fs::read_to_string(r.join("made.txt")).unwrap(), "made\n");
    assert_eq!(s.job(first).unwrap().changed, ["b.txt", "c.bin", "made.txt"]);
    assert!(s.job(second).unwrap().changed.is_empty());
    let status = Command::new("git")
        .arg("-C")
        .arg(&r)
        .args(["status", "--porcelain"])
        .output()
        .unwrap()
        .stdout;
    assert_eq!(
        String::from_utf8_lossy(&status),
        "?? b.txt\n?? c.bin\n?? made.txt\n",
        "nothing staged, nothing stashed"
    );
    assert!(s.undo_all().unwrap().contains("undid #1"));
    assert!(
        !r.join("made.txt").exists()
            && !r.join("c.bin").exists()
            && fs::read_to_string(r.join("a.txt")).unwrap() == "one\n"
    );
    assert!(s.undo().unwrap_err().contains("nothing to undo"));
    // A file the owner edited after the turn: /undo refuses and touches nothing.
    let third = s.launch_agent(agent("codex"), false, "once more").unwrap();
    assert_eq!(wait(&mut s, third), Status::Done);
    fs::write(r.join("made.txt"), "mine\n").unwrap();
    assert!(s.undo_all().unwrap_err().contains("made.txt changed after #3"));
    assert_eq!(fs::read_to_string(r.join("made.txt")).unwrap(), "mine\n");
    assert!(r.join("c.bin").exists());
    // Read mode: the same agent only looks.
    s.mode = Mode::Read;
    let looked = s.launch_agent(agent("codex"), false, "just look").unwrap();
    assert_eq!(wait(&mut s, looked), Status::Done);
    assert_eq!(threads(&codex).last().unwrap()["params"]["sandbox"], "read-only");
    assert!(
        s.job(looked).unwrap().before.is_none(),
        "a turn that cannot edit keeps no before"
    );
}

#[test]
fn undo_refuses_after_any_later_edit_and_while_a_turn_runs() {
    let r = repo("undo");
    let lines: String = (1..=12).map(|i| format!("line {i}\n")).collect();
    fs::write(r.join("long.txt"), &lines).unwrap();
    git(&r, &["add", "."]);
    git(
        &r,
        &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "long"],
    );
    // An agent that changes the first line, and waits first when asked to.
    let codex = fake(
        &root(),
        "codex-undo",
        &codex_script(
            &format!(
                "case \"$turn\" in *slow*) sleep 1 ;; esac\n{}",
                edits(
                    "long.txt",
                    "{ echo changed; tail -n +2 long.txt; } > t && mv t long.txt"
                )
            ),
            &codex_done("done", (1, 0, 1)),
        ),
    );
    let mut s = session(&r, agent("codex"), &codex);
    let id = s.launch_agent(agent("codex"), false, "change it").unwrap();
    assert_eq!(wait(&mut s, id), Status::Done);
    assert_eq!(s.job(id).unwrap().changed, ["long.txt"]);
    // The owner's own line at the end, far from the turn's: git apply would take the turn's back anyway.
    fs::write(
        r.join("long.txt"),
        format!("changed\n{}mine\n", &lines["line 1\n".len()..]),
    )
    .unwrap();
    assert!(s.undo().unwrap_err().contains("long.txt changed after #1"));
    assert!(
        fs::read_to_string(r.join("long.txt")).unwrap().ends_with("mine\n"),
        "nothing was undone"
    );
    fs::write(r.join("long.txt"), format!("changed\n{}", &lines["line 1\n".len()..])).unwrap();
    // While a turn works in the folder, neither /undo nor /apply touches it.
    let slow = s.launch_agent(agent("codex"), false, "slow").unwrap();
    assert!(
        s.undo()
            .unwrap_err()
            .contains(&format!("#{slow} is working in this folder"))
    );
    assert_eq!(wait(&mut s, slow), Status::Done);
    assert!(
        s.job(slow).unwrap().changed.is_empty(),
        "the first line was already changed"
    );
    assert!(s.undo().unwrap().contains("undid #1"));
    assert_eq!(fs::read_to_string(r.join("long.txt")).unwrap(), lines);
}

#[test]
fn undo_puts_back_a_file_the_turn_renamed() {
    let r = repo("undo-rename");
    fs::write(r.join("score.py"), "keep me\n").unwrap();
    git(&r, &["add", "."]);
    git(
        &r,
        &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "score"],
    );
    // git would report this move as a rename and name only the new path.
    let codex = fake(
        &root(),
        "codex-undo-rename",
        &codex_script("mv score.py moved.py", &codex_done("done", (1, 0, 1))),
    );
    let mut s = session(&r, agent("codex"), &codex);
    let id = s.launch_agent(agent("codex"), false, "move it").unwrap();
    assert_eq!(wait(&mut s, id), Status::Done);
    let mut changed = s.job(id).unwrap().changed.clone();
    changed.sort();
    assert_eq!(changed, ["moved.py", "score.py"]);
    assert!(s.undo_all().unwrap().contains("undid #1"));
    assert_eq!(fs::read_to_string(r.join("score.py")).unwrap(), "keep me\n");
    assert!(!r.join("moved.py").exists());
}

/// Whether Codex trusts a project is the owner's to say, so no new thread names its folder, in any mode or copy; it is
/// the one the process starts in.
#[test]
fn a_new_codex_thread_leaves_trusting_the_project_to_the_owner() {
    let r = repo("codex-trust");
    let codex = fake(
        &root(),
        "codex-trust",
        &codex_script("pwd -P > \"$0.pwd\"", &codex_done("done", (1, 0, 1))),
    );
    for (mode, write, sandbox) in [
        (Mode::Ask, false, "workspace-write"),
        (Mode::Auto, false, "workspace-write"),
        (Mode::Full, false, "workspace-write"),
        (Mode::Read, false, "read-only"),
        (Mode::Ask, true, "workspace-write"),
    ] {
        let mut s = session(&r, agent("codex"), &codex);
        s.mode = mode;
        s.native_choice = mode == Mode::Full;
        let id = s.launch_agent(agent("codex"), write, "go").unwrap();
        assert_eq!(wait(&mut s, id), Status::Done);
        let sent = threads(&codex).pop().unwrap();
        assert_eq!(sent["method"], "thread/start");
        assert_eq!(sent["params"]["sandbox"], sandbox);
        assert!(sent["params"].get("cwd").is_none(), "{mode:?}: {sent}");
        let ran_in = fs::read_to_string(format!("{}.pwd", codex.display())).unwrap();
        let folder = s.job(id).unwrap().worktree.clone().unwrap_or_else(|| r.clone());
        assert_eq!(Path::new(ran_in.trim()), folder.canonicalize().unwrap(), "{mode:?}");
    }
}

/// The owner works in the folder too while a turn runs. `/undo` takes back what the agent said it edited and leaves the
/// rest, naming it; only `/undo all` takes that back as well.
#[test]
fn undo_leaves_what_the_owner_saved_during_the_turn() {
    let r = repo("undo-owner");
    fs::write(r.join("agent.txt"), "base\n").unwrap();
    git(&r, &["add", "."]);
    git(
        &r,
        &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "two"],
    );
    let codex = fake(
        &root(),
        "codex-undo-owner",
        &codex_script(
            &format!("{}\nsleep 0.8", edits("agent.txt", "echo agent >> agent.txt")),
            &codex_done("done", (1, 0, 1)),
        ),
    );
    let mut s = session(&r, agent("codex"), &codex);
    let id = s.launch_agent(agent("codex"), false, "edit it").unwrap();
    std::thread::sleep(Duration::from_millis(200));
    fs::write(r.join("a.txt"), "one\nMINE\n").unwrap();
    fs::write(r.join("mine.txt"), "MINE\n").unwrap();
    assert_eq!(wait(&mut s, id), Status::Done);
    let job = s.job(id).unwrap();
    assert_eq!(
        job.changed,
        ["a.txt", "agent.txt", "mine.txt"],
        "a review still sees it all"
    );
    assert_eq!(job.unreported, ["a.txt", "mine.txt"]);

    let said = s.undo().unwrap();
    assert!(
        said.contains(&format!("undid #{id}: agent.txt back as before")),
        "{said}"
    );
    assert!(said.contains("a.txt, mine.txt") && said.contains("/undo all"), "{said}");
    assert_eq!(fs::read_to_string(r.join("agent.txt")).unwrap(), "base\n");
    assert_eq!(fs::read_to_string(r.join("a.txt")).unwrap(), "one\nMINE\n");
    assert_eq!(fs::read_to_string(r.join("mine.txt")).unwrap(), "MINE\n");
    assert!(s.undo().unwrap_err().contains("nothing to undo"));

    // the rest goes only when it is asked for, and what it was stays on disk
    let said = s.undo_all().unwrap();
    assert_eq!(fs::read_to_string(r.join("a.txt")).unwrap(), "one\n");
    assert!(!r.join("mine.txt").exists());
    let kept = s.job(id).unwrap().dir.join("undo-rest.patch");
    assert!(said.contains("undo-rest.patch"), "{said}");
    assert!(fs::read_to_string(kept).unwrap().contains("MINE"));
    assert!(s.undo_all().unwrap_err().contains("nothing to undo"));
}

/// Files that only a command wrote are not in the agent's own list, so `/undo` alone takes none of them back, says so,
/// and the next one goes a turn further. `/undo all` takes a whole turn back at once.
#[test]
fn undo_all_takes_back_what_a_command_wrote() {
    let r = repo("undo-command");
    let codex = fake(
        &root(),
        "codex-undo-command",
        &codex_script(
            &format!(
                "case \"$turn\" in *first*) {} ;; *) echo x > built.txt ;; esac",
                edits("made.txt", "echo made > made.txt")
            ),
            &codex_done("done", (1, 0, 1)),
        ),
    );
    let mut s = session(&r, agent("codex"), &codex);
    let first = s.launch_agent(agent("codex"), false, "first").unwrap();
    assert_eq!(wait(&mut s, first), Status::Done);
    let second = s.launch_agent(agent("codex"), false, "build").unwrap();
    assert_eq!(wait(&mut s, second), Status::Done);
    let said = s.undo().unwrap();
    assert!(
        said.contains("built.txt") && said.contains("/undo all") && !said.contains("undid"),
        "{said}"
    );
    assert!(r.join("built.txt").exists() && r.join("made.txt").exists());
    // `all` right after it means that same turn
    assert!(s.undo_all().unwrap().contains(&format!("undid #{second}: built.txt")));
    assert!(!r.join("built.txt").exists() && r.join("made.txt").exists());
    assert!(s.undo().unwrap().contains(&format!("undid #{first}: made.txt")));

    // going back through turns, `all` still means the one just taken back in part, never the one before it
    let made = s.launch_agent(agent("codex"), false, "first").unwrap();
    assert_eq!(wait(&mut s, made), Status::Done);
    let built = s.launch_agent(agent("codex"), false, "build").unwrap();
    assert_eq!(wait(&mut s, built), Status::Done);
    let idle = s.launch_agent(agent("codex"), false, "build").unwrap();
    assert_eq!(wait(&mut s, idle), Status::Done);
    assert!(s.job(idle).unwrap().changed.is_empty());
    assert!(s.undo().unwrap().contains(&format!("nothing of #{built} went back")));
    assert!(s.undo_all().unwrap().contains(&format!("undid #{built}: built.txt")));
    assert!(r.join("made.txt").exists());
    s.undo().unwrap();

    // what an old /undo left is not taken back by an `all` that follows a newer turn
    let third = s.launch_agent(agent("codex"), false, "build").unwrap();
    assert_eq!(wait(&mut s, third), Status::Done);
    s.undo().unwrap();
    let fourth = s.launch_agent(agent("codex"), false, "first").unwrap();
    assert_eq!(wait(&mut s, fourth), Status::Done);
    assert!(s.undo_all().unwrap().contains(&format!("undid #{fourth}: made.txt")));
    assert!(s.undo_all().unwrap_err().contains("nothing to undo"));
    assert!(r.join("built.txt").exists());
}

/// The owner's link to a file the agent edits, and the folder they put where it had a file, are theirs.
#[cfg(unix)]
#[test]
fn undo_leaves_the_owners_link_and_folder() {
    let r = repo("undo-links");
    let act = "echo agent >> a.txt; ln -s a.txt short; echo x > plan";
    let codex = fake(
        &root(),
        "codex-undo-links",
        &codex_script(
            &format!(
                "{}\n{}",
                edits("a.txt", act),
                edits("plan", "rm plan; mkdir plan; echo MINE > plan/mine")
            ),
            &codex_done("done", (1, 0, 1)),
        ),
    );
    fs::write(r.join("plan"), "old\n").unwrap();
    let mut s = session(&r, agent("codex"), &codex);
    let id = s.launch_agent(agent("codex"), false, "edit it").unwrap();
    assert_eq!(wait(&mut s, id), Status::Done);
    assert_eq!(s.job(id).unwrap().changed, ["a.txt", "plan", "plan/mine", "short"]);
    assert_eq!(s.job(id).unwrap().unreported, ["plan", "plan/mine", "short"]);
    s.undo().unwrap();
    assert_eq!(fs::read_to_string(r.join("a.txt")).unwrap(), "one\n");
    assert!(r.join("short").symlink_metadata().is_ok() && r.join("plan/mine").exists());
    s.undo_all().unwrap();
    assert!(r.join("short").symlink_metadata().is_err());
    assert_eq!(fs::read_to_string(r.join("plan")).unwrap(), "old\n");
}

#[test]
fn agents_get_no_api_keys_and_cannot_start_ringo() {
    let r = repo("env");
    let codex = fake(&root(), "codex-env", &codex_ok());
    let mut s = session(&r, agent("codex"), &codex);
    // SAFETY: only this test's child reads these.
    unsafe {
        std::env::set_var("OPENAI_API_KEY", "sk-test");
        std::env::set_var("ANTHROPIC_AUTH_TOKEN", "x");
        std::env::set_var("CLAUDE_CODE_USE_BEDROCK", "1");
    }
    let id = s.launch_agent(agent("codex"), false, "hi").unwrap();
    wait(&mut s, id);
    let env = fs::read_to_string(format!("{}.env", codex.display())).unwrap();
    assert!(!env.contains("OPENAI_API_KEY") && !env.contains("ANTHROPIC_AUTH_TOKEN"));
    assert!(
        !env.contains("CLAUDE_CODE_USE_BEDROCK"),
        "no cloud-provider route either"
    );
    assert!(env.lines().any(|l| l == "RINGO_CHILD=1"));
    let ringo = Command::new(env!("CARGO_BIN_EXE_ringo"))
        .args(["update", "--help"])
        .env("RINGO_CHILD", "1")
        .output()
        .unwrap();
    assert_eq!(ringo.status.code(), Some(2));
    let python = Command::new(ringo_cli::python())
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../ringo.py"))
        .arg("--help")
        .env("RINGO_CHILD", "1")
        .output()
        .unwrap();
    assert_eq!(python.status.code(), Some(2), "ringo.py refuses too");
}

#[test]
fn write_jobs_stay_in_their_worktree_until_applied() {
    let r = repo("write");
    fs::write(r.join("b.txt"), "x\n\n").unwrap(); // ends in a blank line: patch context that trimming would break
    git(&r, &["add", "."]);
    git(&r, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "b"]);
    let codex = fake(&root(), "codex-write", &codex_ok());
    let mut s = session(&r, agent("codex"), &codex);
    let (one, two) = (
        s.launch_agent(agent("codex"), true, "make it").unwrap(),
        s.launch_agent(agent("codex"), true, "make it too").unwrap(),
    );
    assert_eq!((wait(&mut s, one), wait(&mut s, two)), (Status::Done, Status::Done));
    assert!(!r.join("made.txt").exists(), "nothing lands without /apply");
    assert_eq!(
        s.overlaps(one),
        vec![(two, vec!["made.txt".to_string()])],
        "both jobs edit made.txt"
    );
    assert!(s.diff(one).unwrap().contains("made.txt"));
    let handoff = s.expand("check {#1} please").unwrap();
    assert!(handoff.contains("--- change made by job #1 ---") && handoff.contains("made.txt"));
    assert!(
        handoff.contains("Binary files") && !handoff.contains("GIT binary patch"),
        "a binary file is named, not sent as base85: {handoff}"
    );
    assert_eq!(
        s.expand("render {# note #} and {#x} here").unwrap(),
        "render {# note #} and {#x} here",
        "only {{#N}} is a handoff"
    );
    // The copies began as the folder was, so a change applies onto it with the owner's own edit kept; a clash with
    // that edit leaves everything as it was.
    fs::write(r.join("a.txt"), "dirty\n").unwrap();
    fs::write(r.join("made.txt"), "mine\n").unwrap();
    assert!(
        s.apply(one)
            .unwrap_err()
            .contains("your files changed where #1 edits them")
    );
    assert_eq!(fs::read_to_string(r.join("made.txt")).unwrap(), "mine\n");
    fs::remove_file(r.join("made.txt")).unwrap();
    assert!(s.apply(one).unwrap().contains("made.txt"));
    assert_eq!(fs::read_to_string(r.join("a.txt")).unwrap(), "dirty\n");
    assert_eq!(fs::read_to_string(r.join("made.txt")).unwrap(), "made\n");
    assert_eq!(fs::read_to_string(r.join("b.txt")).unwrap(), "y\nx\n\n");
    assert_eq!(
        fs::read(r.join("c.bin")).unwrap(),
        b"\x00\x01\x02binary",
        "/apply still carries binary files"
    );
    let wt = s.job(one).unwrap().worktree.clone().unwrap();
    s.drop_worktree(one).unwrap();
    assert!(!wt.exists());
}

#[test]
fn kill_stops_the_whole_process_group() {
    let r = repo("kill");
    let slow = fake(
        &root(),
        "codex-slow",
        "#!/bin/sh\nsleep 30 &\necho $! > \"$0.child\"\nsleep 30\n",
    );
    let mut s = session(&r, agent("codex"), &slow);
    let id = s.launch_agent(agent("codex"), false, "wait").unwrap();
    let child_file = PathBuf::from(format!("{}.child", slow.display()));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !child_file.exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(s.expand("{#1}").unwrap_err().contains("not finished"));
    s.kill(id).unwrap();
    assert_eq!(wait(&mut s, id), Status::Cancelled);
    let child: i32 = fs::read_to_string(&child_file).unwrap().trim().parse().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    // SAFETY: signal 0 only checks that the process exists.
    assert_eq!(unsafe { libc::kill(child, 0) }, -1, "the agent's own child is gone too");
}

#[test]
fn malformed_output_and_api_key_logins_fail_closed() {
    let r = repo("fail");
    let garbage = fake(&root(), "codex-garbage", "#!/bin/sh\nread -r hello\necho 'not json'\n");
    let mut s = session(&r, agent("codex"), &garbage);
    let id = s.launch_agent(agent("codex"), false, "x").unwrap();
    assert!(matches!(wait(&mut s, id), Status::Failed(_)));
    let keyed = fake(
        &root(),
        "claude-keyed",
        "#!/bin/sh\nhead -n 1 >/dev/null\n\
        echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\",\"apiKeySource\":\"ANTHROPIC_API_KEY\"}'\nsleep 30\n",
    );
    s.programs.insert(agent("claude"), keyed);
    let id = s.launch_agent(agent("claude"), false, "x").unwrap();
    let started = Instant::now();
    match wait(&mut s, id) {
        Status::Failed(reason) => assert!(reason.contains("API key")),
        other => panic!("{other:?}"),
    }
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the turn was stopped, not left to run"
    );
}

#[test]
fn limits_are_refused_clearly() {
    let r = repo("limits");
    let slow = fake(&root(), "codex-limit-slow", "#!/bin/sh\nsleep 30\n");
    let mut s = session(&r, agent("codex"), &slow);
    s.max_jobs = 1;
    let id = s.launch_agent(agent("codex"), true, "x").unwrap();
    assert!(
        s.launch_agent(agent("codex"), true, "y")
            .unwrap_err()
            .contains("limit 1")
    );
    assert!(s.launch_agent(agent("grok"), false, "z").is_err());
    s.kill(id).unwrap();
    wait(&mut s, id);
}

#[test]
fn no_job_starts_while_an_agent_update_holds_the_session() {
    let r = repo("hold");
    let quick = fake(&root(), "codex-hold", "#!/bin/sh\nexit 0\n");
    let mut s = session(&r, agent("codex"), &quick);
    s.hold = Some("updating codex".into());
    let err = s.launch_agent(agent("codex"), false, "x").unwrap_err();
    assert!(err.contains("updating codex"), "{err}");
    assert!(s.ask("why?").unwrap_err().contains("updating codex"));
    assert!(s.jobs.is_empty());
    s.hold = None;
    let id = s.launch_agent(agent("codex"), false, "x").unwrap();
    wait(&mut s, id);
}

#[test]
fn arguments_pass_through_to_ringo_py() {
    let out = Command::new(env!("CARGO_BIN_EXE_ringo"))
        .args(["wait", "/nonexistent-ringo-run", "--timeout", "0"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3)); // ringo.py wait: not started
    assert!(String::from_utf8_lossy(&out.stdout).contains("not_started"));
    let help = Command::new(env!("CARGO_BIN_EXE_ringo"))
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        help.status.code(),
        Some(2),
        "no arguments and no terminal: usage, not the shell"
    );
}

#[test]
fn state_inside_the_repository_is_refused() {
    // a repository under the crate folder (the tests' working folder), so a relative state root can point into it
    let r = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join(format!("inside-{}", std::process::id()));
    let _ = fs::remove_dir_all(&r);
    fs::create_dir_all(&r).unwrap();
    git(&r, &["init", "-q"]);
    let relative = Path::new("target").join(r.file_name().unwrap()).join("private-state");
    assert!(
        Session::with_state(&r, &relative)
            .err()
            .unwrap()
            .contains("inside the repository")
    );
    let link = root().join("inside-link");
    let _ = std::os::unix::fs::symlink(r.join("state"), &link);
    assert!(Session::with_state(&r, &link).err().unwrap().contains("symlink"));
    let outside = root().join("outside-state");
    fs::create_dir_all(&outside).unwrap();
    let _ = std::os::unix::fs::symlink(&r, outside.join("shell")); // the shell folder itself points into the repo
    assert!(
        Session::with_state(&r, &outside)
            .err()
            .unwrap()
            .contains("inside the repository")
    );
    fs::remove_dir_all(&r).unwrap();
}

#[test]
fn a_repository_holding_the_home_folder_is_not_a_project() {
    // A dotfiles repository at the home folder: the session works in the current folder, keeps its private state
    // under the home folder (git-ignored there), answers questions, and refuses worktree edits with a clear reason.
    let home = repo("dotfiles-home");
    let docs = home.join("Documents");
    fs::create_dir_all(&docs).unwrap();
    let state = home.join(".local/share/ringo");
    let mut s = Session::with_state_home(&docs, &state, &home).unwrap();
    assert_eq!((s.repo.clone(), s.git), (docs.canonicalize().unwrap(), false));
    assert!(fs::read_to_string(state.join(".gitignore")).unwrap().contains('*'));
    let status = Command::new("git")
        .arg("-C")
        .arg(&home)
        .args(["status", "--porcelain", "--untracked-files=all"])
        .output()
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&status.stdout).contains(".local"),
        "the home repository sees the private state"
    );
    let refused = s.launch_agent(agent("codex"), true, "edit it").unwrap_err();
    assert!(refused.contains("needs a git project"), "{refused}");
    assert!(s.review_repo("HEAD~1", "HEAD").unwrap_err().contains("git project"));
    // a project inside the home folder is still a project, and its own state rule still holds
    let project = repo("project-under-home");
    let s = Session::with_state_home(&project, &state, &home).unwrap();
    assert!(s.git);
    // the home folder itself gets no undo store: hashing all of it at every turn would be far too slow
    let s = Session::with_state_home(&home, &state, &home).unwrap();
    assert!(!s.undoable() && s.no_undo.as_deref().unwrap().contains("home folder"));
}

#[test]
fn turns_outside_git_undo_from_ringos_own_store() {
    // A school folder inside a dotfiles repository at the home folder, as on the owner's machine: the session is
    // not a project, yet each turn can be undone, from a store under Ringo's state that the folder never sees.
    let home = repo("school-home");
    let class = home.join("CSC138");
    fs::create_dir_all(class.join("src")).unwrap();
    fs::write(class.join("src/Main.java"), "class Main {}\n").unwrap();
    fs::write(class.join("b.txt"), "x\n\n").unwrap();
    let state = home.join(".local/share/ringo");
    let codex = fake(&root(), "codex-school", &codex_ok());
    let mut s = Session::with_state_home(&class, &state, &home).unwrap();
    s.programs.insert(agent("codex"), codex.clone());
    assert!(!s.git && s.undoable() && s.no_undo.is_none());
    let id = s.launch_agent(agent("codex"), false, "add a file").unwrap();
    assert_eq!(wait(&mut s, id), Status::Done);
    assert_eq!(s.job(id).unwrap().changed, ["b.txt", "c.bin", "made.txt"]);
    assert!(!class.join(".git").exists(), "the folder gets no repository of its own");
    let home_status = Command::new("git")
        .arg("-C")
        .arg(&home)
        .args(["status", "--porcelain"])
        .output()
        .unwrap()
        .stdout;
    assert!(
        !String::from_utf8_lossy(&home_status).contains(".local"),
        "the home repository never sees the store"
    );
    assert!(
        s.expand("check {#1}").unwrap().contains("made.txt"),
        "a handoff carries the turn's change"
    );
    // a review reads the turn's change from the store: its before and after, committed there and not in the home
    // repository the folder sits in
    let review = fake(
        &root(),
        "review-school",
        "#!/bin/sh\necho \"$@\" > \"$0.args\"\n\
        while [ $# -gt 0 ]; do [ \"$1\" = --out ] && out=$2; shift; done\necho 'no defects' > \"$out\"\n",
    );
    s.pipeline = Some(vec![review.clone().into()]);
    let r = s.review_job(id, "claude").unwrap();
    assert_eq!(wait(&mut s, r), Status::Done);
    let args = fs::read_to_string(review.with_extension("args")).unwrap();
    let arg = |name: &str| {
        args.split_whitespace()
            .skip_while(|a| *a != name)
            .nth(1)
            .unwrap()
            .to_string()
    };
    let store = PathBuf::from(arg("--repo"));
    assert!(
        store.starts_with(state.canonicalize().unwrap()) && arg("--backend") == "claude",
        "{args}"
    );
    let names = Command::new("git")
        .arg("-C")
        .arg(&store)
        .args(["diff", "--name-only", &arg("--base"), &arg("--head")])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&names.stdout).lines().collect::<Vec<_>>(),
        ["b.txt", "c.bin", "made.txt"]
    );
    let in_home = Command::new("git")
        .arg("-C")
        .arg(&home)
        .args(["cat-file", "-e", &arg("--head")])
        .status()
        .unwrap();
    assert!(!in_home.success(), "the home repository gets no commit");
    // the owner edits a changed file: nothing is undone; put back, the turn is undone exactly
    fs::write(class.join("made.txt"), "mine\n").unwrap();
    assert!(s.undo_all().unwrap_err().contains("made.txt changed after #1"));
    fs::write(class.join("made.txt"), "made\n").unwrap();
    assert!(s.undo_all().unwrap().contains("undid #1"));
    assert!(!class.join("made.txt").exists() && !class.join("c.bin").exists());
    assert_eq!(fs::read_to_string(class.join("b.txt")).unwrap(), "x\n\n");
    assert_eq!(
        fs::read_to_string(class.join("src/Main.java")).unwrap(),
        "class Main {}\n"
    );
    // a second session in the same folder reuses the store
    let again = Session::with_state_home(&class, &state, &home).unwrap();
    assert!(again.undoable());
    assert_eq!(fs::read_dir(state.join("undo")).unwrap().count(), 1);
}

/// A stand-in ringo.py in a home folder of its own: it records its argv and the material it was given (seen-N.json),
/// then answers "answer N" through its trace and --out.
fn ask_home(name: &str) -> PathBuf {
    let home = root().join(name);
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join("ringo.py"), "import json, sys, pathlib\n\
        a = sys.argv[1:]\n\
        val = lambda k: a[a.index(k) + 1]\n\
        material = pathlib.Path(val('--input')).read_text()\n\
        n = len(list(pathlib.Path(sys.argv[0]).parent.glob('seen-*.json'))) + 1\n\
        pathlib.Path(sys.argv[0]).with_name(f'seen-{n}.json').write_text(json.dumps({'argv': a, 'material': material}))\n\
        t = pathlib.Path(val('--trace')); t.mkdir(parents=True, exist_ok=True)\n\
        (t / 'trace.jsonl').write_text(json.dumps({'step': 'answer', 'backend': 'b', 'status': 'started'}) + '\\n' +\n\
            json.dumps({'step': 'answer', 'status': 'ok', 'usage': {'input': 900, 'cache_write': 0, 'cache_read': 0, 'output': 40}}) + '\\n')\n\
        pathlib.Path(val('--out')).write_text(f'answer {n}\\n')\n").unwrap();
    home
}

#[test]
fn a_plain_question_after_clear_carries_no_earlier_answers() {
    let r = repo("ask-clear");
    let home = ask_home("fake-ask-clear-home");
    let mut s = Session::new(&r).unwrap();
    s.ringo_home = home.clone();
    let first = s.ask("what is a dotfiles repository?").unwrap();
    assert_eq!(wait(&mut s, first), Status::Done);
    s.forget(); // /clear
    let second = s.ask("something else entirely").unwrap();
    assert_eq!(wait(&mut s, second), Status::Done);
    let seen: serde_json::Value = serde_json::from_str(&fs::read_to_string(home.join("seen-2.json")).unwrap()).unwrap();
    let material = seen["material"].as_str().unwrap();
    assert!(
        !material.contains("dotfiles") && !material.contains("answer 1"),
        "the question before /clear went along: {material}"
    );
    assert!(material.ends_with("Question: something else entirely\n"), "{material}");
    // and the conversation since /clear still carries its own
    let third = s.ask("and then?").unwrap();
    assert_eq!(wait(&mut s, third), Status::Done);
    let seen: serde_json::Value = serde_json::from_str(&fs::read_to_string(home.join("seen-3.json")).unwrap()).unwrap();
    assert!(
        seen["material"]
            .as_str()
            .unwrap()
            .contains("Question: something else entirely\n\nAnswer:\nanswer 2")
    );
}

#[test]
fn a_plain_question_is_one_tool_free_call_that_remembers_the_last_answers() {
    let r = repo("ask");
    let home = ask_home("fake-ask-home");
    let mut s = Session::new(&r).unwrap();
    s.ringo_home = home.clone();
    let first = s.ask("what is a dotfiles repository?").unwrap();
    assert_eq!(wait(&mut s, first), Status::Done);
    let second = s.ask("and why does it matter here?").unwrap();
    assert_eq!(wait(&mut s, second), Status::Done);
    let seen: serde_json::Value = serde_json::from_str(&fs::read_to_string(home.join("seen-2.json")).unwrap()).unwrap();
    let argv: Vec<&str> = seen["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        &argv[..3],
        &["design", "--pipeline", home.join("plans/ask.json").to_str().unwrap()]
    );
    let material = seen["material"].as_str().unwrap();
    assert!(
        material.contains("Question: what is a dotfiles repository?\n\nAnswer:\nanswer 1"),
        "{material}"
    );
    assert!(
        material.ends_with("Question: and why does it matter here?\n"),
        "{material}"
    );
    assert_eq!(s.jobs[second - 1].tokens.total(), 940);
    assert!(s.jobs[second - 1].log.iter().any(|l| l == "answer 2"));
}

#[test]
fn killing_a_pipeline_stops_its_model_calls_too() {
    // Ringo's model calls run in sessions of their own; the interrupt lets Python's cleanup end them.
    let r = repo("pipeline");
    let home = root().join("fake-ringo-home");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("ringo.py"),
        "import subprocess, sys, time\n\
        p = subprocess.Popen(['sleep', '30'], start_new_session=True)\n\
        open(sys.argv[0] + '.child', 'w').write(str(p.pid))\n\
        try:\n    time.sleep(30)\nfinally:\n    p.kill()\n",
    )
    .unwrap();
    let mut s = Session::new(&r).unwrap();
    s.ringo_home = home.clone();
    let id = s
        .launch_ringo("fake review", vec!["review".into()], root().join("no-trace"))
        .unwrap();
    let child_file = home.join("ringo.py.child");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !child_file.exists() || fs::read_to_string(&child_file).unwrap().is_empty() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    s.kill(id).unwrap();
    assert_eq!(wait(&mut s, id), Status::Cancelled);
    let child: i32 = fs::read_to_string(&child_file).unwrap().trim().parse().unwrap();
    // A killed call stays a zombie until the system reaps it, which a busy machine can take a while to do.
    let deadline = Instant::now() + Duration::from_secs(5);
    // SAFETY: signal 0 only checks that the process exists.
    while unsafe { libc::kill(child, 0) } == 0 {
        assert!(Instant::now() < deadline, "the model call in its own session is gone");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Every argument and the stdin each built-in adapter sends, pinned: the registry must reproduce them exactly.
#[test]
fn agent_commands_are_pinned() {
    let r = repo("golden");
    fs::write(r.join("AGENTS.md"), "rules\n").unwrap();
    git(&r, &["add", "."]);
    git(
        &r,
        &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "rules"],
    );
    const RECORD: &str = "for a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$0.argv\"\n";
    let codex = fake(
        &root(),
        "codex-golden",
        &codex_script("", &codex_done("done", (1, 0, 1))),
    );
    let claude = fake(
        &root(),
        "claude-golden",
        &format!(
            "#!/bin/sh\n{RECORD}head -n 1 > \"$0.stdin\"\n\
        echo '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-1\",\"apiKeySource\":\"none\"}}'\n\
        echo '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\"}}'\n"
        ),
    );
    let grok = fake(&root(), "grok-golden", &format!("#!/bin/sh\n{RECORD}{GROK}"));
    let mut s = session(&r, agent("codex"), &codex);
    s.codex_home = root().join("codex-home-golden"); // none: the owner's own Codex instructions add nothing
    s.separate = true; // each agent on its own, so no turn here is told another's (see the handoff tests)
    s.programs.insert(agent("claude"), claude.clone());
    s.programs.insert(agent("grok"), grok.clone());
    let repo = s.repo.to_string_lossy().into_owned();
    let mut turn = |agent: Agent, write: bool, program: &Path| -> (Vec<String>, String) {
        let id = s.launch_agent(agent, write, "the task").unwrap();
        assert_eq!(wait(&mut s, id), Status::Done);
        let job = s.job(id).unwrap();
        assert_eq!(job.unchanged, write, "the fakes change nothing");
        let wt = job.worktree.clone().map(|w| w.to_string_lossy().into_owned());
        let jobdir = job.dir.to_string_lossy().into_owned();
        let argv = fs::read_to_string(format!("{}.argv", program.display())).unwrap_or_default();
        let stdin = fs::read_to_string(format!("{}.stdin", program.display())).unwrap_or_default();
        let _ = fs::remove_file(format!("{}.stdin", program.display()));
        let argv = argv
            .lines()
            .map(|a| match &wt {
                Some(w) => a.replace(w.as_str(), "WT"),
                None => a.to_string(),
            })
            .map(|a| a.replace(&repo, "REPO"))
            .map(|a| a.replace(&jobdir, "JOB"))
            .collect();
        (argv, stdin)
    };
    // Codex cannot ask, so the ask tool, its mode text and analytics go; plugins and apps only for a connector task.
    // The thread's settings and the task go in as JSON-RPC requests.
    let argv = [
        "app-server",
        "-c",
        "sandbox_workspace_write.network_access=false",
        "-c",
        "forced_login_method=\"chatgpt\"",
        "-c",
        "model_provider=\"openai\"",
        "-c",
        "features.default_mode_request_user_input=false",
        "-c",
        "include_collaboration_mode_instructions=false",
        "-c",
        "analytics.enabled=false",
        "-c",
        "features.plugins=false",
        "-c",
        "features.apps=false",
        "-c",
        "features.image_generation=false",
        "-c",
        "features.goals=false",
        "-c",
        "skills.include_instructions=false",
        "-c",
        "tools.experimental_request_user_input.enabled=false",
        "-c",
        "model_auto_compact_token_limit=1000000",
    ]
    .map(String::from)
    .to_vec();
    let mut codex_turn = |write: bool| -> (Vec<String>, String, String) {
        let (argv, _) = turn(agent("codex"), write, &codex);
        let thread = threads(&codex).pop().unwrap().to_string();
        let ask = fs::read_to_string(format!("{}.turn", codex.display())).unwrap();
        (argv, thread.replace(&repo, "REPO"), ask.trim_end().to_string())
    };
    let ask =
        r#"{"id":3,"method":"turn/start","params":{"input":[{"type":"text","text":"the task"}],"threadId":"t-1"}}"#;
    assert_eq!(codex_turn(false), (argv.clone(),
        r#"{"id":2,"method":"thread/start","params":{"sandbox":"workspace-write","approvalPolicy":"on-request","approvalsReviewer":"user"}}"#.into(), ask.into()));
    assert_eq!(codex_turn(false), (argv.clone(),
        r#"{"id":2,"method":"thread/resume","params":{"cwd":"REPO","sandbox":"workspace-write","approvalPolicy":"on-request","approvalsReviewer":"user","threadId":"t-1","excludeTurns":true}}"#.into(),
        ask.into()), "a resumed turn in ask mode says the network is off, whatever an earlier turn had");
    let (copy_argv, copy_thread, copy_ask) = codex_turn(true);
    assert_eq!((copy_argv, copy_ask), (argv.clone(), ask.into()));
    assert!(
        copy_thread.contains(r#""method":"thread/start""#)
            && copy_thread.contains(r#""sandbox":"workspace-write""#)
            && !copy_thread.contains("REPO\""),
        "a copy starts fresh in its own worktree: {copy_thread}"
    );
    let hello = fs::read_to_string(format!("{}.args", codex.display())).unwrap();
    assert!(!hello.contains("exec"), "{hello}");
    let want =
        |head: &[&str], rest: &[&str]| -> Vec<String> { head.iter().chain(rest).map(|a| a.to_string()).collect() };
    // Ask mode (the default): edits go through, every permission prompt comes to Ringo, the always-ask rules ride
    // along; the prompt is one stream-json message on stdin, which stays open for the answers.
    let head = [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        "--replay-user-messages",
        "--disable-slash-commands",
        "--safe-mode",
        "--permission-prompt-tool",
        "stdio",
        "--permission-mode",
    ];
    let rules = serde_json::json!({"permissions": {"ask": ringo_cli::ALWAYS_ASK},
                                   "attribution": {"commit": "", "pr": ""}})
    .to_string();
    let deny = |extra: &[&'static str]| -> Vec<&'static str> {
        ["--disallowed-tools"]
            .into_iter()
            .chain(extra.iter().copied())
            .chain(ringo_cli::OUT_OF_TURN_TOOLS)
            .chain(["AskUserQuestion", "EnterPlanMode", "ExitPlanMode"])
            .collect()
    };
    let here = [&["acceptEdits"][..], &deny(&[]), &["--settings", &rules]].concat();
    let message = "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"the task\"}}\n".to_string();
    assert_eq!(
        turn(agent("claude"), false, &claude),
        (
            want(
                &head,
                &[&here[..], &["--append-system-prompt-file", "JOB/project.md"]].concat()
            ),
            message.clone()
        )
    );
    assert_eq!(
        turn(agent("claude"), false, &claude),
        (
            want(
                &head,
                &[
                    &here[..],
                    &["--resume", "s-1", "--append-system-prompt-file", "JOB/project.md"]
                ]
                .concat()
            ),
            message.clone()
        )
    );
    assert_eq!(
        turn(agent("claude"), true, &claude),
        (
            want(
                &head,
                &[
                    &["acceptEdits"][..],
                    &deny(&[]),
                    &["--settings", &rules, "--append-system-prompt-file", "JOB/project.md"]
                ]
                .concat()
            ),
            message.clone()
        )
    );
    let (argv, sent) = turn(agent("grok"), true, &grok);
    let wanted = [
        "--no-auto-update",
        "agent",
        "--no-leader",
        "--plugin-dir",
        "JOB/ringo-asks",
        "stdio",
    ];
    assert_eq!(argv, wanted);
    let sent: Vec<serde_json::Value> = sent.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(
        sent.iter().map(|m| m["method"].as_str().unwrap()).collect::<Vec<_>>(),
        ["initialize", "session/new", "session/prompt"]
    );
    assert_eq!(sent[1]["params"]["_meta"]["yoloMode"], false);
    assert_eq!(sent[2]["params"]["prompt"][0]["text"], "the task");
}

/// A stand-in for `grok agent stdio`, after Grok Build's published source. Told to `ask`, it asks before it writes
/// `made.txt`, and goes on after a no that brings a word with it.
const GROK: &str = r##"
say() { printf '%s\n' "$1"; }
update() { say '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"g1","update":'"$1"'}}'; }
end() {
    update '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"'"$1"'"}}'
    say '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn","_meta":{"usage":{"inputTokens":50,"outputTokens":5,"cachedReadTokens":20}}}}'
}
while IFS= read -r line; do
    printf '%s\n' "$line" >> "$0.stdin"
    case "$line" in
    *'"method":"initialize"'*) say '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"grok","version":"1.0.0"}}}' ;;
    *'"method":"session/new"'*) say '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"g1"}}' ;;
    *'"method":"session/prompt"'*'out of plan'*) say '{"jsonrpc":"2.0","id":3,"error":{"code":-32003,"message":"Rate limited","data":"subscription:free-usage-exhausted: You have used all your free usage."}}' ;;
    *'"method":"session/prompt"'*'ask first'*)
        update '{"sessionUpdate":"tool_call","toolCallId":"c","kind":"other","title":"run_terminal_command","status":"pending"}'
        say '{"jsonrpc":"2.0","id":"q1","method":"session/request_permission","params":{"sessionId":"g1","toolCall":{"toolCallId":"c","kind":"execute","title":"Execute `make it`","rawInput":{"variant":"Bash","command":"make it"}},"options":[{"optionId":"allow-always","kind":"allow_always","name":"a"},{"optionId":"allow-once","kind":"allow_once","name":"y"},{"optionId":"reject-once","kind":"reject_once","name":"n"}]}}' ;;
    *'"method":"session/prompt"'*) end done ;;
    *'"optionId":"allow-once"'*) echo made > made.txt; end 'made it' ;;
    *'"followup_message"'*) end 'left it' ;;
    esac
done
"##;

#[test]
fn whether_grok_is_signed_in_is_read_from_the_ways_it_offers() {
    use ringo_cli::SignIn;
    let state = |name: &str, ways: &str| {
        let hello = format!(r#"{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":1,"authMethods":[{ways}]}}}}"#);
        let program = fake(
            &root(),
            name,
            &format!("#!/bin/sh\nread -r l\nsay='{hello}'\necho \"$say\"\ncat >/dev/null\n"),
        );
        ringo_cli::sign_in(agent("grok"), &program)
    };
    let login = r#"{"id":"cached_token"}"#;
    assert!(matches!(state("grok-in", login), SignIn::Yes(_)));
    let out = r#"{"id":"grok.com"}"#;
    assert!(matches!(state("grok-out", out), SignIn::No(_)));
    let key = r#"{"id":"xai.api_key"},{"id":"grok.com"}"#;
    assert!(matches!(state("grok-key", key), SignIn::Unknown));
    let silent = fake(&root(), "grok-old", "#!/bin/sh\nexit 2\n");
    assert!(matches!(ringo_cli::sign_in(agent("grok"), &silent), SignIn::Unknown));
}

#[test]
fn grok_asks_before_it_acts_and_goes_on_after_a_no() {
    let r = repo("grok-asks");
    let program = fake(&root(), "grok-asks", &format!("#!/bin/sh\n{GROK}"));
    let mut s = session(&r, agent("grok"), &program);
    s.hold_agents_to_the_mode();
    let turn = |s: &mut Session, answer: Option<Decision>, text: &str| {
        let id = s.launch_agent(agent("grok"), true, text).unwrap();
        if let Some(answer) = answer {
            let deadline = Instant::now() + Duration::from_secs(20);
            while s.pending().is_none() {
                assert!(
                    Instant::now() < deadline && s.job(id).unwrap().running(),
                    "it did not ask"
                );
                s.pump();
                std::thread::sleep(Duration::from_millis(20));
            }
            let (_, asked) = s.pending().unwrap();
            assert_eq!(asked.what, "Bash make it");
            let request = asked.id.clone();
            s.decide(id, &request, answer).unwrap();
        }
        let status = wait(s, id);
        let job = s.job(id).unwrap();
        let made = job.worktree.as_ref().unwrap().join("made.txt").exists();
        (status, job.reply().to_string(), made, job.tokens.total())
    };
    assert_eq!(
        turn(&mut s, Some(Decision::Once), "ask first"),
        (Status::Done, "made it".into(), true, 55)
    );
    assert_eq!(
        turn(&mut s, Some(Decision::Deny), "ask first"),
        (Status::Done, "left it".into(), false, 55)
    );
    // in auto mode Ringo answers, by the same rules as for the others
    s.mode = Mode::Auto;
    let (status, reply, made, _) = turn(&mut s, None, "ask first");
    assert_eq!((status, reply.as_str(), made), (Status::Done, "made it", true));
    let (status, ..) = turn(&mut s, None, "out of plan");
    assert!(matches!(status, Status::Failed(why) if why.contains("used all your free usage")));
    let limit = s.jobs.last().unwrap().limit.clone().unwrap();
    assert_eq!((limit.agent, limit.kind), ("grok", ringo_cli::limits::LimitKind::Usage));
}

/// A Codex turn is told it is already in Ringo when the owner's own Codex instructions send Codex to Ringo (one small
/// task otherwise read Ringo's guide and started a review inside the turn), and only then; a Claude /compact turn
/// keeps Claude Code's commands, which every other turn goes without.
#[test]
fn codex_is_told_it_is_in_ringo_and_compact_keeps_claudes_commands() {
    let r = repo("in-ringo");
    let codex = fake(
        &root(),
        "codex-in-ringo",
        &codex_script("", &codex_done("done", (1, 0, 1))),
    );
    let claude = fake(
        &root(),
        "claude-in-ringo",
        "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$0.argv\"\n\
        head -n 1 > /dev/null\n\
        echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-i\",\"apiKeySource\":\"none\"}'\n\
        echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\"}'\n",
    );
    let mut s = session(&r, agent("codex"), &codex);
    s.programs.insert(agent("claude"), claude.clone());
    let home = root().join("codex-home-in-ringo");
    fs::create_dir_all(&home).unwrap();
    s.codex_home = home.clone();
    let told = |s: &mut Session| -> Option<String> {
        let id = s.launch_agent(agent("codex"), false, "the task").unwrap();
        assert_eq!(wait(s, id), Status::Done);
        threads(&codex).pop().unwrap()["params"]["developerInstructions"]
            .as_str()
            .map(String::from)
    };
    assert_eq!(told(&mut s), None, "no instructions of the owner's: nothing is added");
    fs::write(home.join("AGENTS.md"), "Use RINGO as the default harness.\n").unwrap();
    let said = told(&mut s).expect("a resumed turn is told too");
    assert!(
        said.contains("do not read Ringo's guides or run Ringo inside it") && !said.contains("review"),
        "{said}"
    );
    assert_eq!(threads(&codex).last().unwrap()["method"], "thread/resume");
    fs::write(home.join("AGENTS.override.md"), " \n").unwrap();
    assert!(told(&mut s).is_some(), "an override with nothing in it is passed over");
    fs::write(home.join("AGENTS.override.md"), "Be brief.\n").unwrap();
    assert_eq!(told(&mut s), None, "Codex reads the override in its place");
    fs::remove_file(home.join("AGENTS.override.md")).unwrap();
    fs::write(
        home.join("config.toml"),
        "model = \"m\"\ndeveloper_instructions = \"Mine.\"\n",
    )
    .unwrap();
    assert_eq!(
        told(&mut s),
        None,
        "the owner's own developer instructions are not replaced"
    );
    let argv = |s: &mut Session, task: &str| -> String {
        let id = s.launch_agent(agent("claude"), false, task).unwrap();
        assert_eq!(wait(s, id), Status::Done);
        fs::read_to_string(format!("{}.argv", claude.display())).unwrap()
    };
    assert!(
        argv(&mut s, "the task")
            .lines()
            .any(|a| a == "--disable-slash-commands")
    );
    assert!(
        !argv(&mut s, "/compact")
            .lines()
            .any(|a| a == "--disable-slash-commands"),
        "/compact is a command"
    );
}

/// Ringo starts conversations fresh between turns, so Claude's own auto-compaction is left only the 800k window that
/// saves a single turn from running into the model's limit; the owner's own rules file, when there is one, goes in ahead of the
/// project's instructions.
#[test]
fn claude_turns_keep_native_compaction_as_a_backstop_and_carry_the_owners_rules() {
    let r = repo("compact-rules");
    fs::write(r.join("AGENTS.md"), "Project rule.\n").unwrap();
    let claude = fake(
        &root(),
        "claude-rules",
        "#!/bin/sh\nprintf '%s|%s' \"$DISABLE_AUTO_COMPACT\" \"$CLAUDE_CODE_AUTO_COMPACT_WINDOW\" > \"$0.window\"\n\
        rm -f \"$0.appended\"\nwhile [ $# -gt 0 ]; do [ \"$1\" = --append-system-prompt-file ] && cat \"$2\" > \"$0.appended\"; shift; done\n\
        head -n 1 > /dev/null\n\
        echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-r\",\"apiKeySource\":\"none\"}'\n\
        echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\"}'\n",
    );
    let mut s = Session::with_state(&r, &root().join("state-compact-rules")).unwrap();
    s.programs.insert(agent("claude"), claude.clone());
    let run = |s: &mut Session| {
        let id = s.launch_agent(agent("claude"), false, "the task").unwrap();
        assert_eq!(wait(s, id), Status::Done);
        (
            fs::read_to_string(claude.with_extension("window")).unwrap(),
            fs::read_to_string(claude.with_extension("appended")).unwrap_or_default(),
        )
    };
    // Ringo sets Claude's auto-compact window high, unless the owner set either variable
    let expected_env = match (
        std::env::var("DISABLE_AUTO_COMPACT").ok(),
        std::env::var("CLAUDE_CODE_AUTO_COMPACT_WINDOW").ok(),
    ) {
        (Some(d), Some(w)) => format!("{d}|{w}"),
        (Some(d), None) => format!("{d}|"),
        (None, Some(w)) => format!("|{w}"),
        (None, None) => "|800000".to_string(),
    };
    assert_eq!(
        run(&mut s),
        (expected_env.clone(), "Project rule.\n".to_string()),
        "new turn"
    );
    assert_eq!(
        run(&mut s),
        (expected_env.clone(), "Project rule.\n".to_string()),
        "resumed turn keeps the backstop"
    );
    // a window chosen with /compaction is Claude's own instead, unless the owner set either variable themselves
    s.set_compaction(ringo_cli::context_policy::Compaction::Window(400_000));
    let owners = std::env::var_os("DISABLE_AUTO_COMPACT").is_some()
        || std::env::var_os("CLAUDE_CODE_AUTO_COMPACT_WINDOW").is_some();
    let windowed = if owners {
        expected_env.clone()
    } else {
        "|400000".to_string()
    };
    assert_eq!(run(&mut s).0, windowed, "the chosen window");
    s.set_compaction(ringo_cli::context_policy::Compaction::Adaptive);
    assert_eq!(run(&mut s).0, expected_env, "adaptive again");
    fs::write(s.rules_path(), "My rule.\n\n").unwrap();
    assert_eq!(
        run(&mut s).1,
        "My rule.\n\nProject rule.\n",
        "the owner's rules first, then the project's"
    );
    fs::remove_file(r.join("AGENTS.md")).unwrap();
    assert_eq!(run(&mut s).1, "My rule.\n\n", "rules alone");
    fs::write(s.rules_path(), "  \n").unwrap();
    assert_eq!(run(&mut s).1, "", "an empty rules file adds nothing");
    // files that are not UTF-8 go in as they are, and the turn runs
    fs::write(s.rules_path(), b"R\xe9gle.\n").unwrap();
    fs::write(r.join("CLAUDE.md"), b"Projet \xe9t\xe9.\n").unwrap();
    let id = s.launch_agent(agent("claude"), false, "the task").unwrap();
    assert_eq!(wait(&mut s, id), Status::Done, "the turn runs");
    assert_eq!(
        fs::read(claude.with_extension("appended")).unwrap(),
        b"R\xe9gle.\n\nProjet \xe9t\xe9.\n"
    );
}

/// agy (verified with 1.5.8): the prompt on stdin as one stream-json message, stream-json out, session-only
/// permission rules — an edits turn allows file edits and sandboxed commands (the owner's MCP servers only in auto
/// mode: agy cannot ask, so ask mode holds connector actions back), and deny wins over allow; a read turn denies
/// every tool. A read turn's workspace gains the job's folder (--add-dir), so the
/// pointer to the whole record is one it can follow. Resume by conversation id, where agy reports the
/// conversation's usage so far and only the turn's own is counted. The prompt is never an argument, so a leading
/// `-` or a quote cannot change the command line.
#[test]
fn agy_turns_and_their_permissions() {
    let r = repo("agy");
    const RECORD: &str = "for a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$0.argv\"\ncat > \"$0.stdin\"\n";
    let agy = fake(
        &root(),
        "agy",
        &format!(
            "#!/bin/sh\n{RECORD}\
        echo '{{\"event\":\"init\",\"conversation_id\":\"c-1\",\"init\":{{\"cwd\":\"x\"}}}}'\n\
        if [ -e \"$0.fail\" ]; then rm \"$0.fail\"; echo '{{\"event\":\"result\",\"result\":{{\"status\":\"ERROR\",\"response\":\"\",\"error\":\"invalid model selection\",\"usage\":{{}}}}}}'; exit 0; fi\n\
        case \" $* \" in *' --conversation '*) k=$(($(cat \"$0.k\") + 1)); echo $k > \"$0.k\" ;; *) k=1; [ -e \"$0.k\" ] || echo 1 > \"$0.k\" ;; esac\n\
        echo \"{{\\\"event\\\":\\\"result\\\",\\\"result\\\":{{\\\"status\\\":\\\"SUCCESS\\\",\\\"response\\\":\\\"done\\\",\\\"usage\\\":{{\\\"input_tokens\\\":$((7*k)),\\\"output_tokens\\\":$((2*k))}}}}}}\"\n"
        ),
    );
    let mut s = session(&r, agent("agy"), &agy);
    let turn = |s: &mut Session, write: bool| -> Vec<String> {
        let id = s.launch_agent(agent("agy"), write, r#"-x the "task""#).unwrap();
        let dir = s.job(id).unwrap().dir.display().to_string();
        assert_eq!(wait(s, id), Status::Done);
        assert_eq!(s.job(id).unwrap().tokens.total(), 9);
        assert_eq!(
            fs::read_to_string(format!("{}.stdin", agy.display())).unwrap(),
            "{\"event\":\"user\",\"message\":{\"content\":\"-x the \\\"task\\\"\"}}\n"
        );
        fs::read_to_string(format!("{}.argv", agy.display()))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>()
            .into_iter()
            .map(|a| a.replace(&dir, "JOB-DIR"))
            .collect()
    };
    let head = [
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--settings",
    ];
    let read = r#"{"permissions":{"deny":["write_file(*)","command(*)","unsandboxed(*)","mcp(*)","execute_url(*)"]}}"#;
    let edits = r#"{"permissions":{"allow":["write_file(*)","command(*)"],"deny":["unsandboxed(*)","execute_url(*)","mcp(*)"]}}"#;
    let auto = r#"{"permissions":{"allow":["write_file(*)","command(*)","mcp(*)"],"deny":["unsandboxed(*)","execute_url(*)"]}}"#;
    assert_eq!(
        turn(&mut s, false),
        [&head[..], &[edits]].concat(),
        "ask mode edits here, without the owner's MCP servers: agy cannot ask"
    );
    assert_eq!(
        turn(&mut s, false),
        [&head[..], &[edits, "--conversation", "c-1"]].concat()
    );
    assert_eq!(turn(&mut s, true), [&head[..], &[edits]].concat());
    s.mode = Mode::Auto;
    assert_eq!(
        turn(&mut s, false),
        [&head[..], &[auto, "--conversation", "c-1"]].concat(),
        "auto mode adds the owner's MCP servers"
    );
    s.mode = Mode::Read;
    assert_eq!(
        turn(&mut s, false),
        [&head[..], &[read, "--add-dir", "JOB-DIR", "--conversation", "c-1"]].concat(),
        "read mode denies every tool, and its workspace gains the job's folder"
    );
    s.mode = Mode::Ask;
    // A failed resumed turn reports no usage; the running total it leaves is still the last one reported.
    fs::write(format!("{}.fail", agy.display()), "").unwrap();
    let failed = s.launch_agent(agent("agy"), false, "again").unwrap();
    // the reason is in `error`, the response empty: it is what the owner and the other agents hear
    assert!(
        matches!(wait(&mut s, failed), Status::Failed(why) if why == "agy ended with ERROR: invalid model selection")
    );
    assert_eq!(s.job(failed).unwrap().tokens.total(), 0);
    let next = s.launch_agent(agent("agy"), false, "and now?").unwrap();
    assert_eq!(wait(&mut s, next), Status::Done);
    assert_eq!(
        s.job(next).unwrap().tokens.total(),
        9,
        "36 so far, 27 at the last report"
    );
}

/// An agy turn whose own reports pass 200k tokens is warned in its log, with /kill named — a running agy turn
/// showed no count at all before, its total only coming when it ended. Each doubling passed warns once more (400k,
/// 800k, …), not each 200k; below 200k, nothing.
#[test]
fn an_agy_turn_past_200k_tokens_is_warned_in_its_log_at_each_doubling() {
    let r = repo("agy-warn");
    const RECORD: &str = "for a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$0.argv\"\ncat > \"$0.stdin\"\n";
    let step = |i: usize, input: u64| {
        format!(
            r#"echo '{{"event":"step_update","step_update":{{"conversation_id":"c-1","step_index":{i},"state":"DONE","step_type":"agent_response","usage":{{"input_tokens":{input},"output_tokens":10}}}}}}'"#
        )
    };
    let script = format!(
        "#!/bin/sh\n{RECORD}{}\n{}\n{}\n{}\n{}\n{}\n",
        r#"echo '{"event":"init","conversation_id":"c-1","init":{"cwd":"x"}}'"#,
        step(1, 150_000),
        step(2, 100_000),
        step(3, 200_000),
        step(4, 150_000),
        r#"echo '{"event":"result","result":{"status":"SUCCESS","response":"done","usage":{"input_tokens":600000,"output_tokens":40}}}'"#
    );
    let agy = fake(&root(), "agy-warn", &script);
    let mut s = session(&r, agent("agy"), &agy);
    let id = s.launch_agent(agent("agy"), false, "go").unwrap();
    assert_eq!(wait(&mut s, id), Status::Done);
    let job = s.job(id).unwrap();
    assert_eq!(job.tokens.total(), 600_040, "the final count is the turn's own");
    let warns: Vec<&String> = job.log.iter().filter(|l| l.contains("tokens so far")).collect();
    assert_eq!(
        warns.len(),
        2,
        "one at 250k, one at 450k, none at 600k (the next is at 800k): {:?}",
        job.log
    );
    assert!(
        warns[0].contains("agy")
            && warns[0].contains("250.0k")
            && warns[0].contains("/kill")
            && warns[0].contains("next warning is at 400.0k"),
        "{}",
        warns[0]
    );
    assert!(
        warns[1].contains("450.0k") && warns[1].contains("next warning is at 800.0k"),
        "{}",
        warns[1]
    );
    // a turn whose reports stay below the line is not warned
    let quiet = format!(
        "#!/bin/sh\n{RECORD}{}\n{}\n",
        r#"echo '{"event":"init","conversation_id":"c-1","init":{"cwd":"x"}}'"#,
        r#"echo '{"event":"result","result":{"status":"SUCCESS","response":"done","usage":{"input_tokens":150000,"output_tokens":10}}}'"#
    );
    let agy = fake(&root(), "agy-quiet", &quiet);
    let mut s = session(&r, agent("agy"), &agy);
    let id = s.launch_agent(agent("agy"), false, "go").unwrap();
    assert_eq!(wait(&mut s, id), Status::Done);
    assert!(
        !s.job(id).unwrap().log.iter().any(|l| l.contains("tokens so far")),
        "{:?}",
        s.job(id).unwrap().log
    );
}

/// A codex turn whose thread usage passes 200k tokens is warned in its log, with /kill named — a running codex turn
/// showed no count at all before (its total only came at turn/completed), and the shell's ledger says why that
/// mattered: worst codex job 14.8M tokens, one turn of 255 model calls re-reading ~176k cached tokens each with 3
/// compactions. Each doubling passed warns once more, not each 200k; below 200k, nothing.
#[test]
fn a_codex_turn_past_200k_tokens_is_warned_in_its_log_at_each_doubling() {
    let r = repo("codex-warn");
    let upd = |input: u64, cached: u64, out: u64| {
        format!(
            r#"echo '{{"method":"thread/tokenUsage/updated","params":{{"threadId":"t-1","tokenUsage":{{"total":{{"inputTokens":{input},"cachedInputTokens":{cached},"outputTokens":{out}}}}}}}}}'"#
        )
    };
    let events = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        upd(150_000, 100_000, 500),
        upd(280_000, 200_000, 1_000),
        upd(460_000, 400_000, 2_000),
        upd(700_000, 650_000, 3_000),
        r#"echo '{"method":"item/completed","params":{"threadId":"t-1","item":{"type":"agentMessage","text":"done"}}}'"#,
        r#"echo '{"method":"turn/completed","params":{"threadId":"t-1","turn":{"status":"completed"}}}'"#
    );
    let codex = fake(&root(), "codex-warn", &codex_script("", &events));
    let mut s = session(&r, agent("codex"), &codex);
    let id = s.launch_agent(agent("codex"), false, "go").unwrap();
    assert_eq!(wait(&mut s, id), Status::Done);
    let job = s.job(id).unwrap();
    assert_eq!(
        job.tokens.total(),
        703_000,
        "the final count is the thread's total, the turn's own here"
    );
    let warns: Vec<&String> = job.log.iter().filter(|l| l.contains("tokens so far")).collect();
    assert_eq!(
        warns.len(),
        2,
        "one at 281.0k, one at 462.0k, none at 703.0k: {:?}",
        job.log
    );
    assert!(
        warns[0].contains("codex") && warns[0].contains("281.0k") && warns[0].contains("/kill 1"),
        "{}",
        warns[0]
    );
    assert!(warns[1].contains("462.0k"), "{}", warns[1]);
    // a turn whose usage stays below the line is not warned
    let codex = fake(
        &root(),
        "codex-quiet",
        &codex_script("", &codex_done("done", (150_000, 100_000, 500))),
    );
    let mut s = session(&r, agent("codex"), &codex);
    let id = s.launch_agent(agent("codex"), false, "go").unwrap();
    assert_eq!(wait(&mut s, id), Status::Done);
    assert!(
        !s.job(id).unwrap().log.iter().any(|l| l.contains("tokens so far")),
        "{:?}",
        s.job(id).unwrap().log
    );
}

/// A claude turn whose own messages pass 200k tokens is warned in its log, with /kill named — claude's calls each
/// re-read the conversation, so a long turn's sum is many windows deep (worst claude job 19.5M tokens). Each
/// doubling passed warns once more, not each 200k; below 200k, nothing.
#[test]
fn a_claude_turn_past_200k_tokens_is_warned_in_its_log_at_each_doubling() {
    let r = repo("claude-warn");
    const RECORD: &str = "for a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$0.argv\"\nhead -n 1 > \"$0.stdin\"\n";
    let msg = |id: &str, input: u64, cached: u64| {
        format!(
            r#"echo '{{"type":"assistant","message":{{"id":"{id}","content":[{{"type":"text","text":"working"}}],"usage":{{"input_tokens":{input},"cache_read_input_tokens":{cached},"output_tokens":10}}}}}}'"#
        )
    };
    let script = format!(
        "#!/bin/sh\n{RECORD}{}\n{}\n{}\n{}\n{}\n",
        r#"echo '{"type":"system","subtype":"init","session_id":"s-1","apiKeySource":"none"}'"#,
        msg("a1", 150_000, 100_000),
        msg("a2", 150_000, 250_000),
        msg("a3", 50_000, 50_000),
        r#"echo '{"type":"result","subtype":"success","is_error":false,"result":"done","usage":{"input_tokens":350000,"cache_read_input_tokens":400000,"output_tokens":30}}'"#
    );
    let claude = fake(&root(), "claude-warn", &script);
    let mut s = session(&r, agent("codex"), &claude);
    s.programs.insert(agent("claude"), claude.clone());
    let id = s.launch_agent(agent("claude"), false, "go").unwrap();
    assert_eq!(wait(&mut s, id), Status::Done);
    let job = s.job(id).unwrap();
    assert_eq!(job.tokens.total(), 750_030, "the final count is the turn's own");
    let warns: Vec<&String> = job.log.iter().filter(|l| l.contains("tokens so far")).collect();
    assert_eq!(
        warns.len(),
        2,
        "one at 250.0k, one at 650.0k, none at 750.0k: {:?}",
        job.log
    );
    assert!(
        warns[0].contains("claude") && warns[0].contains("250.0k") && warns[0].contains("/kill 1"),
        "{}",
        warns[0]
    );
    assert!(warns[1].contains("650.0k"), "{}", warns[1]);
    // a turn whose messages stay below the line is not warned
    let quiet = format!(
        "#!/bin/sh\n{RECORD}{}\n{}\n{}\n",
        r#"echo '{"type":"system","subtype":"init","session_id":"s-1","apiKeySource":"none"}'"#,
        msg("a1", 100_000, 50_000),
        r#"echo '{"type":"result","subtype":"success","is_error":false,"result":"done","usage":{"input_tokens":100000,"cache_read_input_tokens":50000,"output_tokens":10}}'"#
    );
    let claude = fake(&root(), "claude-quiet", &quiet);
    let mut s = session(&r, agent("codex"), &claude);
    s.programs.insert(agent("claude"), claude.clone());
    let id = s.launch_agent(agent("claude"), false, "go").unwrap();
    assert_eq!(wait(&mut s, id), Status::Done);
    assert!(
        !s.job(id).unwrap().log.iter().any(|l| l.contains("tokens so far")),
        "{:?}",
        s.job(id).unwrap().log
    );
}

/// An agent the owner adds: kept in agents.json beside the set-up list, run with its own command line (the prompt
/// on stdin when the line has no {prompt}), write turns only.
#[test]
fn an_agent_the_owner_adds() {
    let state = root().join("custom-state");
    let _ = fs::remove_dir_all(&state);
    fs::create_dir_all(&state).unwrap();
    fs::write(
        state.join("agents.json"),
        r#"{"agents":["codex"],"custom":[{"name":"bad name!"}]}"#,
    )
    .unwrap();
    assert_eq!(
        ringo_cli::load_custom_agents(&state).len(),
        1,
        "an entry that cannot run is reported, not loaded"
    );
    assert!(
        ringo_cli::add_custom_agent(&state, serde_json::json!({"name": "codex"})).is_err(),
        "a built-in name is taken"
    );
    assert!(
        ringo_cli::add_custom_agent(&state, serde_json::json!({"name": "toolr", "read": true})).is_err(),
        "a plain agent cannot claim a read-only mode"
    );
    let added = ringo_cli::add_custom_agent(
        &state,
        serde_json::json!({"name": "mytool", "args": ["run", "--in", "{cwd}"]}),
    )
    .unwrap();
    assert_eq!(Agent::from_name("mytool"), Some(added));
    let file: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(state.join("agents.json")).unwrap()).unwrap();
    assert_eq!(file["agents"], serde_json::json!(["codex"]), "the set-up list is kept");
    assert_eq!(file["custom"][1]["name"], "mytool");
    assert!(
        ringo_cli::load_custom_agents(&state).len() == 1,
        "loading again changes nothing but the bad entry"
    );

    let r = repo("custom");
    let tool = fake(
        &root(),
        "mytool",
        "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$0.argv\"\n\
        cat > \"$0.stdin\"\necho done\n",
    );
    let mut s = session(&r, added, &tool);
    assert!(
        s.launch_agent(added, false, "x")
            .unwrap_err()
            .contains("only in its own copy")
    );
    let id = s.launch_agent(added, true, "fix {cwd} please").unwrap();
    assert_eq!(wait(&mut s, id), Status::Done);
    let job = s.job(id).unwrap();
    assert!(job.unchanged, "a write job that changed nothing says so");
    let wt = job
        .worktree
        .clone()
        .expect("and keeps its worktree, for /drop: an ignored file is not in the diff");
    assert_eq!(s.diff(id), Ok(String::new()));
    let argv = fs::read_to_string(format!("{}.argv", tool.display())).unwrap();
    assert_eq!(
        argv.lines().collect::<Vec<_>>(),
        ["run", "--in", &*wt.to_string_lossy()]
    );
    assert_eq!(
        fs::read_to_string(format!("{}.stdin", tool.display())).unwrap(),
        "fix {cwd} please"
    );
}

/// Claude's permission requests, with Claude Code 2.1.316's shape (`control_request` / `can_use_tool` with
/// suggested rules): two requests with the same rule, then one Ringo does not serve, then the result.
const CLAUDE_ASKS: &str = r#"#!/bin/sh
for a in "$@"; do printf '%s\n' "$a"; done > "$0.argv"
read -r line
printf '%s\n' '{"type":"system","subtype":"init","session_id":"s-p","apiKeySource":"none"}'
printf '%s\n' '{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","display_name":"Bash","input":{"command":"gh pr create --fill\nrm -rf build"},"permission_suggestions":[{"type":"addRules","rules":[{"toolName":"Bash","ruleContent":"gh pr create:*"}],"behavior":"allow","destination":"localSettings"}]}}'
read -r a; printf '%s\n' "$a" > "$0.answers"
printf '%s\n' '{"type":"control_request","request_id":"r2","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"gh pr create --draft"},"permission_suggestions":[{"type":"addRules","rules":[{"toolName":"Bash","ruleContent":"gh pr create:*"}],"behavior":"allow"}]}}'
read -r a; printf '%s\n' "$a" >> "$0.answers"
printf '%s\n' '{"type":"control_request","request_id":"r3","request":{"subtype":"hook_callback","callback_id":"h"}}'
read -r a; printf '%s\n' "$a" >> "$0.answers"
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"opened"}'
if read -r a; then echo "stdin was left open" >> "$0.answers"; fi
"#;

fn wait_for_ask(s: &mut Session) -> usize {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        s.pump();
        if let Some((id, _)) = s.pending() {
            return id;
        }
        assert!(Instant::now() < deadline, "no permission request arrived");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn answers(program: &Path) -> Vec<serde_json::Value> {
    fs::read_to_string(format!("{}.answers", program.display()))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|_| panic!("not an answer: {l}")))
        .collect()
}

#[test]
fn ask_mode_sends_each_permission_request_to_the_owner() {
    let r = repo("permissions");
    let claude = fake(&root(), "claude-asks", CLAUDE_ASKS);
    let mut s = session(&r, agent("claude"), &claude);
    assert_eq!(s.mode, Mode::Ask);
    let id = s.launch_agent(agent("claude"), true, "open a PR with the fix").unwrap();
    assert_eq!(wait_for_ask(&mut s), id);
    let (_, p) = s.pending().unwrap();
    assert_eq!(
        p.what, "Bash gh pr create --fill\nrm -rf build",
        "every line of the command is shown"
    );
    assert_eq!(p.rule, "Bash(gh pr create:*)");
    assert_eq!(s.job(id).unwrap().activity, "waiting for you: Bash gh pr create --fill");
    let log: Vec<&String> = s.job(id).unwrap().log.iter().collect();
    assert!(
        log.windows(2)
            .any(|w| w[0] == "asks before it acts: Bash gh pr create --fill" && w[1] == "rm -rf build"),
        "the whole request is in the job's log: {log:?}"
    );
    let req_id = p.id.clone();
    assert!(
        s.decide(id, &req_id, Decision::Session)
            .unwrap()
            .starts_with("you allowed for this session")
    );
    assert_eq!(wait(&mut s, id), Status::Done);
    let a = answers(&claude);
    assert_eq!(a.len(), 3, "the result closed stdin: {a:?}");
    assert_eq!(
        (
            a[0]["response"]["request_id"].as_str(),
            a[0]["response"]["response"]["behavior"].as_str()
        ),
        (Some("r1"), Some("allow"))
    );
    assert_eq!(
        a[0]["response"]["response"]["updatedInput"]["command"],
        "gh pr create --fill\nrm -rf build"
    );
    assert_eq!(
        (
            a[1]["response"]["request_id"].as_str(),
            a[1]["response"]["response"]["behavior"].as_str()
        ),
        (Some("r2"), Some("allow")),
        "the same rule, allowed for the session, is not asked again"
    );
    assert_eq!(
        (
            a[2]["response"]["request_id"].as_str(),
            a[2]["response"]["subtype"].as_str()
        ),
        (Some("r3"), Some("error"))
    );
    let log = fs::read_to_string(s.dir.join("actions.jsonl")).unwrap();
    assert_eq!(log.lines().count(), 2, "{log}");
    assert!(
        log.lines()
            .nth(1)
            .unwrap()
            .contains("\"answer\":\"allowed (this session)\"")
    );
    // A later turn starts with the rule allowed, so its same requests never reach the owner.
    let next = s.launch_agent(agent("claude"), true, "and another").unwrap();
    assert_eq!(wait(&mut s, next), Status::Done);
    let argv = fs::read_to_string(format!("{}.argv", claude.display())).unwrap();
    assert!(argv.contains("--allowedTools\nBash(gh pr create:*)\n"), "{argv}");
    // Declined, the same rule is asked again; nothing is allowed for the session.
    let mut s = session(&r, agent("claude"), &claude);
    let id = s.launch_agent(agent("claude"), true, "open a PR").unwrap();
    wait_for_ask(&mut s);
    let req_id = s.pending().unwrap().1.id.clone();
    assert!(
        s.decide(id, &req_id, Decision::Deny)
            .unwrap()
            .starts_with("you declined")
    );
    wait_for_ask(&mut s);
    let req_id = s.pending().unwrap().1.id.clone();
    s.decide(id, &req_id, Decision::Once).unwrap();
    assert_eq!(wait(&mut s, id), Status::Done);
    let a = answers(&claude);
    assert_eq!(a[0]["response"]["response"]["behavior"], "deny");
    assert_eq!(a[1]["response"]["response"]["behavior"], "allow");
    assert!(s.allowed.is_empty() && s.decide(id, &req_id, Decision::Once).is_err());
}

/// A follow-up to a turn that called a connector keeps the connectors although it names none ("and the overdue
/// ones?" after a ClickUp question); the turn after one that did not goes back to running without them.
#[test]
fn a_follow_up_keeps_the_connectors_the_turn_before_used() {
    let r = repo("connector-follow-up");
    let claude = fake(
        &root(),
        "claude-follow-up",
        "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$0.argv\"\n\
        line=$(head -n 1)\nprintf '%s' \"$line\" > \"$0.stdin\"\n\
        echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-f\",\"apiKeySource\":\"none\"}'\n\
        case \"$line\" in *ClickUp*) echo '{\"type\":\"assistant\",\"message\":{\"id\":\"a1\",\"content\":[{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"mcp__claude_ai_ClickUp__clickup_filter_tasks\",\"input\":{}}]},\"parent_tool_use_id\":null}';; esac\n\
        echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\"}'\n",
    );
    let mut s = session(&r, agent("claude"), &claude);
    let turn = |s: &mut Session, write: bool, task: &str| -> bool {
        let id = s.launch_agent(agent("claude"), write, task).unwrap();
        assert_eq!(wait(s, id), Status::Done);
        let narrow = fs::read_to_string(format!("{}.stdin", claude.display()))
            .unwrap()
            .contains("(Ringo: this reaches a connector");
        let safe = fs::read_to_string(format!("{}.argv", claude.display()))
            .unwrap()
            .lines()
            .any(|a| a == "--safe-mode");
        assert_eq!(
            narrow, !safe,
            "a turn with the connectors is asked to keep them narrow, and only such a turn"
        );
        safe
    };
    let safe = |s: &mut Session, task: &str| turn(s, false, task);
    assert!(!safe(&mut s, "what ClickUp tasks are mine?"), "it names a connector");
    // after a quit or a crash, `ringo --resume` goes on with them too
    let kept = s.keep(None).unwrap();
    let mut next = session(&r, agent("claude"), &claude);
    next.go_on(&kept).unwrap();
    assert!(
        !safe(&mut next, "and the overdue ones?"),
        "the turn before the resume called one"
    );
    let mut cleared = session(&r, agent("claude"), &claude);
    cleared.go_on(&kept).unwrap();
    cleared.forget();
    assert!(
        safe(&mut cleared, "and the overdue ones?"),
        "/clear: a new conversation, with no turn before"
    );
    assert!(
        turn(&mut s, true, "fix the parser") && turn(&mut s, true, "fix the parser"),
        "an @claude! turn starts fresh in its own copy: it continues no conversation"
    );
    assert!(
        !safe(&mut s, "and the overdue ones?"),
        "the conversation's turn before called one"
    );
    assert!(
        safe(&mut s, "now fix the parser"),
        "the turn before had them but called none"
    );
    assert!(safe(&mut s, "and its tests"));
}

#[test]
fn modes_change_what_each_agent_may_do() {
    let r = repo("modes");
    const RECORD: &str = "for a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$0.argv\"\nenv > \"$0.env\"\n";
    let claude = fake(
        &root(),
        "claude-modes",
        &format!(
            "#!/bin/sh\n{RECORD}head -n 1 >/dev/null\n\
        echo '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-m\",\"apiKeySource\":\"none\"}}'\n\
        echo '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\"}}'\n"
        ),
    );
    let codex = fake(
        &root(),
        "codex-modes",
        &codex_script("", &codex_done("done", (1, 0, 1))),
    );
    let mut s = session(&r, agent("claude"), &claude);
    s.programs.insert(agent("codex"), codex.clone());
    let read = |p: &Path, ext: &str| fs::read_to_string(format!("{}.{ext}", p.display())).unwrap();
    let has = |argv: &str, run: &[&str]| argv.lines().collect::<Vec<_>>().windows(run.len()).any(|w| w == run);
    let turn = |s: &mut Session, a: &str, write: bool, task: &str| {
        let id = s.launch_agent(agent(a), write, task).unwrap();
        assert_eq!(wait(s, id), Status::Done);
    };

    s.mode = Mode::Auto;
    turn(&mut s, "claude", true, "fix the retry loop");
    let argv = read(&claude, "argv");
    assert!(
        has(
            &argv,
            &[
                "--safe-mode",
                "--permission-prompt-tool",
                "stdio",
                "--permission-mode",
                "auto"
            ]
        ),
        "{argv}"
    );
    let denied: Vec<&str> = argv
        .lines()
        .skip_while(|a| *a != "--disallowed-tools")
        .skip(1)
        .take_while(|a| !a.starts_with("--"))
        .collect();
    assert!(
        !denied.contains(&"Bash")
            && !denied.contains(&"Edit")
            && denied.contains(&"AskUserQuestion")
            && denied.contains(&"Workflow")
            && argv.contains("--settings"),
        "a write turn edits and runs commands; only tools Ringo does not serve or that act outside the turn are \
             denied, and the always-ask rules ride along: {argv}"
    );
    turn(&mut s, "codex", true, "fix the retry loop");
    let argv = read(&codex, "argv");
    assert!(
        has(
            &argv,
            &["app-server", "-c", "sandbox_workspace_write.network_access=true"]
        ),
        "{argv}"
    );
    let thread = threads(&codex).pop().unwrap();
    assert_eq!(
        (
            thread["params"]["sandbox"].as_str(),
            thread["params"]["approvalPolicy"].as_str(),
            thread["params"]["approvalsReviewer"].as_str()
        ),
        (Some("workspace-write"), Some("on-request"), Some("auto_review")),
        "auto: Codex's own reviewer answers its approval requests, as --approve-for-me did"
    );
    assert!(
        argv.contains("features.plugins=false"),
        "no connector named: no plugins: {argv}"
    );
    turn(&mut s, "codex", true, "summarise my unread Gmail");
    let argv = read(&codex, "argv");
    assert!(
        !argv.contains("features.plugins=false") && argv.contains("analytics.enabled=false"),
        "{argv}"
    );

    // A task naming a connector gets the owner's connectors, without their CLAUDE.md, memory, skills or main agent.
    turn(&mut s, "claude", false, "what is in my Jira sprint?");
    let (argv, env) = (read(&claude, "argv"), read(&claude, "env"));
    assert!(
        has(&argv, &["--agent", "claude", "--disable-slash-commands"]) && !argv.contains("--safe-mode"),
        "{argv}"
    );
    assert!(
        !has(&argv, &["--disallowed-tools", "Bash"]) && argv.contains("--disallowed-tools"),
        "a turn in the owner's folder edits and runs commands as its mode allows: {argv}"
    );
    for var in [
        "CLAUDE_CODE_DISABLE_CLAUDE_MDS=1",
        "CLAUDE_CODE_DISABLE_AUTO_MEMORY=1",
        "RINGO_CHILD=1",
    ] {
        assert!(env.lines().any(|l| l == var), "{var}");
    }
    assert!(
        ringo_cli::names_connector("check the ClickUp board") && ringo_cli::names_connector("open my Google Drive")
    );
    assert!(
        !ringo_cli::names_connector("fix the drive train module")
            && !ringo_cli::names_connector("refactor the email_parser"),
        "words inside identifiers and other senses do not count"
    );

    s.mode = Mode::Read;
    assert!(
        s.launch_agent(agent("claude"), true, "fix it")
            .unwrap_err()
            .contains("read mode")
    );
    turn(&mut s, "claude", false, "what is in my Jira sprint?");
    let argv = read(&claude, "argv");
    assert!(
        has(
            &argv,
            &[
                "--safe-mode",
                "--permission-prompts",
                "none",
                "--permission-mode",
                "default"
            ]
        ),
        "{argv}"
    );
    assert!(
        has(&argv, &["--disallowed-tools", "Bash", "Edit", "Write", "NotebookEdit"]) && !argv.contains("--settings")
    );
    assert!(
        !argv.contains("AskUserQuestion"),
        "read mode has no permission host, so Claude adds no host tools"
    );
    assert_eq!(
        (Mode::Ask.next(), Mode::Auto.next(), Mode::Read.next()),
        (Mode::Auto, Mode::Read, Mode::Ask)
    );
}

#[test]
fn a_task_typed_as_a_plain_line_comes_back_routed() {
    // The ask call answers a task with one `ROUTE:` line; the shell starts it, and later asks do not carry it.
    let r = repo("routed");
    let home = root().join("fake-route-home");
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join("ringo.py"), "import json, sys, pathlib\n\
        a = sys.argv[1:]\n\
        val = lambda k: a[a.index(k) + 1]\n\
        material = pathlib.Path(val('--input')).read_text()\n\
        n = len(list(pathlib.Path(sys.argv[0]).parent.glob('seen-*.json'))) + 1\n\
        pathlib.Path(sys.argv[0]).with_name(f'seen-{n}.json').write_text(json.dumps({'material': material}))\n\
        t = pathlib.Path(val('--trace')); t.mkdir(parents=True, exist_ok=True)\n\
        (t / 'trace.jsonl').write_text(json.dumps({'step': 'answer', 'status': 'ok', 'usage': {'input': 900, 'output': 5}}) + '\\n')\n\
        pathlib.Path(val('--out')).write_text('ROUTE: Edit.\\nIt changes client.rs.\\n' if n == 1 else 'an answer\\n')\n").unwrap();
    let mut s = Session::new(&r).unwrap();
    s.ringo_home = home.clone();
    let task = s.ask("fix the retry loop in client.rs").unwrap();
    assert_eq!(wait(&mut s, task), Status::Done);
    assert_eq!(s.routed.pop_front(), Some((task, "edit".to_string())));
    let question = s.ask("why do retries back off?").unwrap();
    assert_eq!(wait(&mut s, question), Status::Done);
    assert!(s.routed.is_empty());
    let seen: serde_json::Value = serde_json::from_str(&fs::read_to_string(home.join("seen-2.json")).unwrap()).unwrap();
    assert_eq!(
        seen["material"], "Question: why do retries back off?\n",
        "a routed line is not an earlier answer"
    );
}

#[test]
fn always_ask_actions_reach_the_owner_every_time() {
    let r = repo("always-ask");
    let sudo = CLAUDE_ASKS
        .replace("gh pr create --fill\\nrm -rf build", "make && sudo -n true")
        .replace("gh pr create --draft", "make && sudo -n true")
        .replace("gh pr create:*", "make && sudo -n true");
    let claude = fake(&root(), "claude-sudo", &sudo);
    let mut s = session(&r, agent("claude"), &claude);
    let id = s.launch_agent(agent("claude"), true, "build it").unwrap();
    wait_for_ask(&mut s);
    let (_, p) = s.pending().unwrap();
    let req_id = p.id.clone();
    assert!(s.always_asks(p), "`sudo` after `&&` is still sudo");
    assert_eq!(
        s.decide(id, &req_id, Decision::Session).unwrap(),
        "you allowed: Bash make && sudo -n true",
        "allowed once only"
    );
    assert!(s.allowed.is_empty());
    wait_for_ask(&mut s); // the same request asks again
    let req_id = s.pending().unwrap().1.id.clone();
    s.decide(id, &req_id, Decision::Deny).unwrap();
    assert_eq!(wait(&mut s, id), Status::Done);
    let a = answers(&claude);
    assert_eq!(
        (
            a[0]["response"]["response"]["behavior"].as_str(),
            a[1]["response"]["response"]["behavior"].as_str()
        ),
        (Some("allow"), Some("deny"))
    );

    let ask = |tool: &str, input: serde_json::Value| ringo_cli::parse::Permission {
        id: "r".into(),
        tool: tool.into(),
        input,
        ..Default::default()
    };
    let covers = |rule: &str, p: &ringo_cli::parse::Permission| ringo_cli::rule_covers(rule, p);
    let bash = |c: &str| ask("Bash", serde_json::json!({"command": c}));
    assert!(covers("Bash(sudo:*)", &bash("sudo rm x")) && covers("Bash(sudo:*)", &bash("ls; sudo rm x")));
    assert!(covers("Bash(sudo:*)", &bash("echo $(sudo cat f)")) && covers("Bash(sudo:*)", &bash("ls\nsudo rm x")));
    assert!(!covers("Bash(sudo:*)", &bash("pseudocode.py")) && !covers("Bash(dd:*)", &bash("git add .")));
    assert!(covers(
        "Bash(git push --force:*)",
        &bash("git push --force origin main")
    ));
    assert!(!covers(
        "Bash(sudo:*)",
        &ask("Edit", serde_json::json!({"file_path": "/x/sudo"}))
    ));
    let home = std::env::var("HOME").unwrap();
    assert!(covers(
        "Edit(~/.claude/**)",
        &ask(
            "Edit",
            serde_json::json!({"file_path": format!("{home}/.claude/settings.json")})
        )
    ));
    assert!(!covers(
        "Edit(~/.claude/**)",
        &ask("Edit", serde_json::json!({"file_path": format!("{home}/.claudex/a")}))
    ));
    assert!(covers("WebFetch", &ask("WebFetch", serde_json::json!({}))) && covers("Bash(make)", &bash("make")));
    // A push that can overwrite or delete the remote asks every time, wherever the flag sits; a binary named by its
    // path is still that binary.
    for line in [
        "git push origin main --force",
        "git push origin main -f",
        "git push -uf origin main",
        "git push --force-with-lease",
        "git push origin +main",
        "git push origin :old-branch",
        "git push origin --delete main",
        "cd x && git -C repo push --mirror",
        "/usr/bin/git push -f",
        "/usr/bin/sudo -n true",
        "ls; /bin/dd if=a of=b",
        // handed to a shell as one word, as Codex names every command it asks about
        "/bin/zsh -lc 'sudo ls'",
        "/bin/zsh -lc 'git push --force'",
        "bash -c \"/usr/bin/sudo -n true\"",
        "bash -lc \"sh -c 'git push origin +main'\"",
        "zsh -lc 'echo '\\''sudo ls'\\'' | sh'",
        // a shell joins what quotes and backslashes part
        "su'do' ls",
        "\"su\"do ls",
        "s\\udo ls",
        "su\\\ndo ls",
        "git pu'sh' --force",
        "git push --fo\"rce\"",
        "/usr/bin/su'do' -n true",
    ] {
        assert!(s.always_asks(&bash(line)), "{line}");
    }
    for line in [
        "git push origin main",
        "git push -u origin feature",
        "git push --dry-run",
        "git fetch --force",
        "git log -p -- push",
        "ls /usr/bin",
        "/bin/zsh -lc 'git push origin main'",
        "/bin/zsh -lc 'ls pseudo'",
    ] {
        assert!(!s.always_asks(&bash(line)), "{line}");
    }
}

#[test]
fn quitting_waits_only_until_the_jobs_are_gone() {
    let r = repo("shutdown");
    let slow = fake(&root(), "codex-shutdown", "#!/bin/sh\nsleep 30\n");
    let mut s = session(&r, agent("codex"), &slow);
    s.launch_agent(agent("codex"), true, "x").unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let started = Instant::now();
    s.shutdown();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}: TERM ends the fake at once",
        started.elapsed()
    );
}

/// A Claude turn's tokens count up from its messages' usage; the turn's own count replaces them at the end, and a
/// result without one (an error result has none) keeps them.
#[test]
fn a_claude_turn_keeps_its_running_count_until_its_own() {
    let r = repo("live-tokens");
    let init = r#"{"type":"system","subtype":"init","session_id":"s-live","apiKeySource":"none"}"#;
    let message = r#"{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"hi"}],"usage":{"input_tokens":10,"cache_creation_input_tokens":0,"cache_read_input_tokens":90,"output_tokens":5}},"parent_tool_use_id":null}"#;
    let without = r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"stopped"}"#;
    let with = r#"{"type":"result","subtype":"success","is_error":false,"result":"hi","usage":{"input_tokens":20,"cache_creation_input_tokens":0,"cache_read_input_tokens":90,"output_tokens":7}}"#;
    for (n, (result, want)) in [(without, 105), (with, 117)].into_iter().enumerate() {
        let claude = fake(
            &root(),
            &format!("claude-live-{n}"),
            &format!("#!/bin/sh\nhead -n 1 > /dev/null\necho '{init}'\necho '{message}'\necho '{result}'\n"),
        );
        let mut s = session(&r, agent("claude"), &claude);
        let id = s.launch_agent(agent("claude"), false, "x").unwrap();
        wait(&mut s, id);
        assert_eq!(s.job(id).unwrap().tokens_so_far(), want, "{result}");
        assert_eq!(s.tokens(), want);
    }
}

#[test]
fn tiers_set_each_agents_effort_and_every_job_leaves_a_usage_record() {
    let r = repo("tiers");
    let state = root().join("tiers-state");
    let _ = fs::remove_dir_all(&state);
    const RECORD: &str = "for a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$0.argv\"\n";
    let claude = fake(
        &root(),
        "claude-tiers",
        &format!(
            "#!/bin/sh\n{RECORD}head -n 1 >/dev/null\n\
        echo '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-t\",\"apiKeySource\":\"none\"}}'\n\
        echo '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\",\"usage\":{{\"input_tokens\":3,\"output_tokens\":4}}}}'\n"
        ),
    );
    let codex = fake(
        &root(),
        "codex-tiers",
        &codex_script("", &codex_done("done", (10, 4, 2))),
    );
    let agy = fake(
        &root(),
        "agy-tiers",
        &format!(
            "#!/bin/sh\n{RECORD}cat >/dev/null\n\
        echo '{{\"event\":\"init\",\"conversation_id\":\"c-t\",\"init\":{{\"cwd\":\"x\"}}}}'\n\
        echo '{{\"event\":\"result\",\"result\":{{\"status\":\"SUCCESS\",\"response\":\"done\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}}}'\n"
        ),
    );
    let mut s = Session::with_state(&r, &state).unwrap();
    s.codex_home = root().join("codex-home-golden"); // none: no config.toml or models cache of the owner's
    for (name, program) in [("claude", &claude), ("codex", &codex), ("agy", &agy)] {
        s.programs.insert(agent(name), program.clone());
    }
    let argv = |p: &Path| fs::read_to_string(format!("{}.argv", p.display())).unwrap();
    let has = |argv: &str, run: &[&str]| argv.lines().collect::<Vec<_>>().windows(run.len()).any(|w| w == run);
    let effort = |s: &mut Session, tier: ringo_cli::Tier| -> (String, String, String) {
        s.tier = tier;
        for name in ["claude", "codex", "agy"] {
            s.forget(); // a fresh conversation each time, so every turn reads alike
            let id = s.launch_agent(agent(name), false, "fix it").unwrap();
            assert_eq!(wait(s, id), Status::Done, "{name}");
        }
        (argv(&claude), argv(&codex), argv(&agy))
    };
    // standard: each agent's own default, as before tiers
    let (c, x, a) = effort(&mut s, ringo_cli::Tier::Standard);
    assert!(
        !c.contains("--effort") && !x.contains("model_reasoning_effort") && !a.contains("--effort"),
        "{c}\n{x}\n{a}"
    );
    // turn/start carries the tier's effort too (a resumed thread may ignore the launch's -c); none for standard
    let turn_effort = || {
        serde_json::from_str::<serde_json::Value>(&fs::read_to_string(format!("{}.turn", codex.display())).unwrap())
            .unwrap()["params"]["effort"]
            .clone()
    };
    assert!(turn_effort().is_null(), "standard with nothing to go by sends none");
    let (c, x, a) = effort(&mut s, ringo_cli::Tier::Quick);
    assert!(
        has(&c, &["--effort", "low"])
            && has(&x, &["-c", "model_reasoning_effort=\"low\""])
            && has(&a, &["--effort", "low"]),
        "{c}\n{x}\n{a}"
    );
    assert_eq!(turn_effort(), "low");
    for tier in [ringo_cli::Tier::Deep, ringo_cli::Tier::Ultra] {
        let (c, x, a) = effort(&mut s, tier);
        assert_eq!(turn_effort(), "xhigh");
        // agy's default model has no xhigh (agy 1.4.12): it gets its highest, high
        assert!(
            has(&c, &["--effort", "xhigh"])
                && has(&x, &["-c", "model_reasoning_effort=\"xhigh\""])
                && has(&a, &["--effort", "high"]),
            "{c}\n{x}\n{a}"
        );
    }
    // Each tier starts fresh. Even though the fakes reuse IDs, /clear discarded their watermarks.
    // All four turns contribute Claude 7, Codex 12 and agy 2 each.
    let (day, first) = s.used_since(86_400);
    let total = |name: &str| day.get(name).map(|t| t.total()).unwrap_or(0);
    assert_eq!((total("claude"), total("codex"), total("agy")), (28, 48, 8));
    assert!(first.is_some());
    assert_eq!(
        fs::read_to_string(state.join("usage.jsonl")).unwrap().lines().count(),
        12
    );
}

#[test]
fn daily_and_weekly_usage_keep_each_agents_complete_token_counts() {
    let r = repo("usage-windows");
    let state = root().join("usage-windows-state");
    let _ = fs::remove_dir_all(&state);
    let s = Session::with_state(&r, &state).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let old = now - 8 * 86_400;
    let rows = [
        serde_json::json!({"at":old,"agent":"codex","input":999}),
        serde_json::json!({"at":now - 2 * 86_400,"agent":"claude","input":20,"cache_read":30,"cache_write":40,"output":50}),
        serde_json::json!({"at":now - 3600,"agent":"claude","input":1,"cache_read":2,"cache_write":3,"output":4}),
        serde_json::json!({"at":now - 3600,"agent":"codex","input":7,"output":8}),
    ];
    let log = rows.iter().map(|row| row.to_string()).collect::<Vec<_>>().join("\n") + "\npartial record\n";
    fs::write(state.join("usage.jsonl"), log).unwrap();
    let (windows, first) = s.used_windows(&[86_400, 7 * 86_400]);
    assert_eq!(
        first,
        Some(old),
        "retention includes records outside the requested windows"
    );
    let today = windows[0].get("claude").unwrap();
    assert_eq!(
        (today.input, today.cache_read, today.cache_write, today.output),
        (1, 2, 3, 4)
    );
    assert_eq!(windows[1].get("claude").unwrap().total(), 150);
    for window in &windows {
        assert_eq!(
            window.get("codex").unwrap().total(),
            15,
            "old usage is excluded from both windows"
        );
        assert_eq!(window.len(), 2, "a partial record adds no agent");
    }
    assert_eq!(s.used_since(86_400).0.get("claude").unwrap().total(), today.total());
    let (none, first) = s.used_windows(&[]);
    assert!(none.is_empty());
    assert_eq!(first, Some(old));
}

#[test]
fn a_turn_stopped_by_quitting_is_still_in_the_usage_record() {
    let r = repo("quit-usage");
    let state = root().join("quit-usage-state");
    let _ = fs::remove_dir_all(&state);
    // a Claude turn that reports its first message's usage, then works on
    let claude = fake(
        &root(),
        "claude-quit",
        "#!/bin/sh\nhead -n 1 >/dev/null\n\
        echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-q\",\"apiKeySource\":\"none\"}'\n\
        echo '{\"type\":\"assistant\",\"message\":{\"id\":\"m1\",\"content\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":6}},\"parent_tool_use_id\":null}'\n\
        sleep 30\n",
    );
    let mut s = Session::with_state(&r, &state).unwrap();
    s.programs.insert(agent("claude"), claude);
    let id = s.launch_agent(agent("claude"), false, "work").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while s.job(id).unwrap().live.total() == 0 {
        assert!(Instant::now() < deadline);
        s.pump();
        std::thread::sleep(Duration::from_millis(20));
    }
    s.shutdown();
    assert_eq!(s.job(id).unwrap().status, Status::Cancelled);
    assert_eq!(s.used_since(86_400).0.get("claude").map(|t| t.total()), Some(11));
}

/// A fake claude: records its arguments and its message, says "done", and reports a 70k window when the message says
/// ends with GROW, 300 with HUGE (10 tokens otherwise; a record of an earlier one does not count); with BASH it runs a
/// command; with WRITE-O it writes o.txt and says so as its Write tool would.
const CLAUDE_TALKS: &str = r#"#!/bin/sh
for a in "$@"; do printf '%s\n' "$a"; done > "$0.argv"
head -n 1 > "$0.stdin"
echo '{"type":"system","subtype":"init","session_id":"s-1","apiKeySource":"none"}'
case "$(cat "$0.stdin")" in *WRITE-O*) echo o > o.txt
  echo '{"type":"assistant","message":{"id":"w1","content":[{"type":"tool_use","id":"tu1","name":"Write","input":{"file_path":"'"$PWD"'/o.txt","content":"o"}}]},"parent_tool_use_id":null}' ;; esac
case "$(cat "$0.stdin")" in *'BASH"}}') echo '{"type":"assistant","message":{"id":"b1","content":[{"type":"tool_use","id":"tu2","name":"Bash","input":{"command":"true"}}]},"parent_tool_use_id":null}'
  echo '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tu2","content":"ok"}]}}' ;; esac
case "$(cat "$0.stdin")" in *'GROW"}}') big=170000 ;; *'HUGE"}}') big=300 ;; *) big=10 ;; esac
echo '{"type":"assistant","message":{"id":"m1","content":[],"usage":{"input_tokens":'$big',"output_tokens":5}},"parent_tool_use_id":null}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"done"}'
"#;

/// A claude that takes a second line on stdin while it works (`Session::steer`), as Claude Code 2.1.316 does: with its
/// next tool result, or, when the message arrived during its final answer (LATE), in a run of its own after its first
/// result. It writes the line it took to $0.steer and ends when its stdin closes.
const CLAUDE_STEERED: &str = r#"#!/bin/sh
read first
echo '{"type":"system","subtype":"init","session_id":"s-1","apiKeySource":"none"}'
echo '{"type":"user","isReplay":true,"message":{"role":"user","content":"x"},"parent_tool_use_id":null}'
replay='{"type":"user","isReplay":true,"message":{"role":"user","content":"y"},"parent_tool_use_id":null}'
case "$first" in *QUIT*)
  sleep 1
  echo '{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"done"}],"usage":{"input_tokens":10,"output_tokens":5}},"parent_tool_use_id":null}'
  echo '{"type":"result","subtype":"success","is_error":false,"result":"done"}'
  exit 0 ;;
*LATE*)
  echo '{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"first"}],"usage":{"input_tokens":10,"output_tokens":5}},"parent_tool_use_id":null}'
  echo '{"type":"result","subtype":"success","is_error":false,"result":"first","model_usage_since_last_result":{"m":{"inputTokens":10,"outputTokens":5}}}'
  read second; printf '%s\n' "$second" > "$0.steer"; echo "$replay"
  echo '{"type":"assistant","message":{"id":"m2","content":[{"type":"text","text":"second"}],"usage":{"input_tokens":20,"output_tokens":7}},"parent_tool_use_id":null}'
  echo '{"type":"result","subtype":"success","is_error":false,"result":"second","model_usage_since_last_result":{"m":{"inputTokens":20,"outputTokens":7}}}' ;;
*)
  echo '{"type":"assistant","message":{"id":"m1","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"sleep 1"}}],"usage":{"input_tokens":10,"output_tokens":5}},"parent_tool_use_id":null}'
  read second; printf '%s\n' "$second" > "$0.steer"
  echo '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"","is_error":false}]},"parent_tool_use_id":null}'
  echo "$replay"
  echo '{"type":"result","subtype":"success","is_error":false,"result":"both","model_usage_since_last_result":{"m":{"inputTokens":30,"outputTokens":12}}}' ;;
esac
cat > /dev/null
"#;

#[test]
fn a_line_sent_while_claude_works_goes_into_its_turn() {
    let r = repo("steer");
    let claude = fake(&root(), "claude-steer", CLAUDE_STEERED);
    let mut s = session(&r, agent("claude"), &claude);
    for (task, reply) in [("fix it", "both"), ("fix it LATE", "second")] {
        let id = s.launch_agent(agent("claude"), false, task).unwrap();
        assert!(
            !s.steer(id, "also check my clickup tasks"),
            "a turn started without the connectors cannot use them"
        );
        assert!(s.steer(id, "and the docs"));
        // stdin closes only once the line is taken in and answered: the fake ends when it does
        assert_eq!(wait(&mut s, id), Status::Done, "{task}");
        let j = s.job(id).unwrap();
        assert_eq!(
            j.reply().trim(),
            reply,
            "{task}: the last answer, which took the line in"
        );
        assert_eq!(
            (j.tokens.input, j.tokens.output),
            (30, 12),
            "{task}: every run counted once"
        );
        let heard: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(format!("{}.steer", claude.display())).unwrap()).unwrap();
        assert_eq!(heard["message"]["content"], "and the docs");
        assert!(
            j.title_full.ends_with("fix it\n\nthen, while it worked: and the docs")
                || j.title_full.ends_with("LATE\n\nthen, while it worked: and the docs"),
            "the owner's words, for the record: {}",
            j.title_full
        );
        assert!(
            !s.steer(id, "too late"),
            "an ended turn takes no more: the line waits for the next"
        );
    }
    assert!(s.returned.is_empty());
    // a turn that ends without taking the line in gives it back, for the next turn, and it is not in this one's record
    let id = s.launch_agent(agent("claude"), false, "fix it QUIT").unwrap();
    assert!(s.steer(id, "and the tests"));
    assert_eq!(wait(&mut s, id), Status::Done);
    assert_eq!(s.returned, [(id, agent("claude"), "and the tests".to_string())]);
    assert_eq!(s.job(id).unwrap().title_full, "fix it QUIT");
}

#[test]
fn screenshots_reach_agents_as_images_on_initial_and_running_turns() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aOmsAAAAASUVORK5CYII=";
    let r = repo("screenshots");
    let source = r.join("screenshot.png");
    fs::write(&source, STANDARD.decode(PNG).unwrap()).unwrap();
    let codex = fake(&root(), "codex-screenshots", &codex_ok());
    let claude = fake(&root(), "claude-screenshots", CLAUDE_TALKS);
    let mut s = session(&r, agent("codex"), &codex);
    s.programs.insert(agent("claude"), claude.clone());
    let marker = ringo_cli::images::attach(&source, &s.dir).unwrap();
    fs::remove_file(source).unwrap();
    let prompt = format!("Review this error: {marker}");
    let id = s.launch_agent(agent("codex"), false, &prompt).unwrap();
    assert_eq!(wait(&mut s, id), Status::Done);
    let turn: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(format!("{}.turn", codex.display())).unwrap()).unwrap();
    assert_eq!(turn["params"]["input"][1]["type"], "localImage");
    assert!(Path::new(turn["params"]["input"][1]["path"].as_str().unwrap()).starts_with(&s.dir));
    let id = s.launch_agent(agent("claude"), false, &prompt).unwrap();
    assert_eq!(wait(&mut s, id), Status::Done);
    let first: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(format!("{}.stdin", claude.display())).unwrap()).unwrap();
    assert!(
        first["message"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Review this error:"),
        "the handoff keeps the question"
    );
    assert_eq!(first["message"]["content"][1]["source"]["data"], PNG);

    let claude = fake(&root(), "claude-screenshot-steer", CLAUDE_STEERED);
    s.programs.insert(agent("claude"), claude.clone());
    let id = s.launch_agent(agent("claude"), false, "fix it").unwrap();
    assert!(s.steer(id, &prompt));
    assert_eq!(wait(&mut s, id), Status::Done);
    let steered: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(format!("{}.steer", claude.display())).unwrap()).unwrap();
    assert_eq!(steered["message"]["content"][1]["source"]["data"], PNG);

    let codex_steer = fake(
        &root(),
        "codex-screenshot-steer",
        &codex_script(
            "echo '{\"id\":3,\"result\":{\"turn\":{\"id\":\"u1\"}}}'\nread -r steer\nprintf '%s\\n' \"$steer\" > \"$0.steer\"\necho '{\"id\":100,\"result\":{\"turnId\":\"u1\"}}'",
            &codex_done("reviewed screenshot", (10, 0, 2)),
        ),
    );
    s.programs.insert(agent("codex"), codex_steer.clone());
    let id = s.launch_agent(agent("codex"), false, "inspect the dashboard").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !s.steerable(id) {
        assert!(Instant::now() < deadline);
        s.pump();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(s.steer(id, &prompt));
    assert_eq!(wait(&mut s, id), Status::Done);
    let steered: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(format!("{}.steer", codex_steer.display())).unwrap()).unwrap();
    assert_eq!(steered["method"], "turn/steer");
    assert_eq!(steered["params"]["input"][1]["type"], "localImage");

    // A fresh shell can still read the private copy named in the conversation record.
    let mut restarted = session(&r, agent("codex"), &codex);
    let id = restarted.launch_agent(agent("codex"), false, &prompt).unwrap();
    assert_eq!(wait(&mut restarted, id), Status::Done);
    let jobs = restarted.jobs.len();
    assert!(
        restarted
            .launch_agent(agent("codex"), false, "[image:/missing.png]")
            .is_err()
    );
    assert_eq!(restarted.jobs.len(), jobs, "an unreadable attachment starts no job");
    assert!(restarted.ask(&prompt).unwrap_err().contains("@claude"));
}

/// What the fake claude was last sent, and whether it resumed a conversation.
fn claude_heard(claude: &Path) -> (String, bool) {
    let line: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(format!("{}.stdin", claude.display())).unwrap()).unwrap();
    let argv = fs::read_to_string(format!("{}.argv", claude.display())).unwrap();
    (
        line["message"]["content"].as_str().unwrap().to_string(),
        argv.lines().any(|a| a == "--resume"),
    )
}

fn said(s: &mut Session, who: &str, text: &str) -> usize {
    let id = s.launch_agent(agent(who), false, text).unwrap();
    assert_eq!(wait(s, id), Status::Done);
    id
}

#[test]
fn short_messages_after_restart_compact_oversized_claude_context() {
    let r = repo("restart-oversized-claude");
    let claude = fake(&root(), "restart-oversized-claude", CLAUDE_TALKS);
    let mut s = session(&r, agent("claude"), &claude);
    s.set_compaction(ringo_cli::context_policy::Compaction::Adaptive);
    s.resume(
        &[("claude".into(), "old-thread".into())],
        &[],
        &[(
            "claude".into(),
            285_000,
            "Earlier instruction: preserve local edits.".into(),
        )],
    );

    said(&mut s, "claude", "hello");
    let (payload, resumed) = claude_heard(&claude);
    assert!(!resumed);
    assert!(payload.contains("Earlier instruction: preserve local edits."));
    assert!(payload.ends_with("The owner's new message:\nhello"));
}

#[test]
fn a_restart_drops_nothing_from_the_shared_conversation() {
    let r = repo("restart");
    let (codex, claude) = (
        fake(&root(), "codex-restart", &codex_ok()),
        fake(&root(), "claude-restart", CLAUDE_TALKS),
    );
    let open = || {
        let mut s = session(&r, agent("claude"), &claude);
        s.programs.insert(agent("codex"), codex.clone());
        s.codex_home = root().join("codex-home-golden");
        s
    };
    let mut s = open();
    said(&mut s, "claude", "fix it");
    said(&mut s, "codex", "take it from here");
    // /restart: the next shell gets each conversation and what each agent had yet to hear, as this one would tell it
    let (threads, told, records) = (s.threads(), s.carry(), s.carry_record());
    let mut next = open();
    next.resume(&threads, &told, &records);
    said(&mut next, "claude", "and now");
    let (heard, resumed) = claude_heard(&claude);
    assert!(
        resumed && heard.starts_with("Before Ringo restarted, other turns were taken"),
        "{heard}"
    );
    assert!(
        heard.contains("#2 · the owner to codex: take it from here\ncodex: all done\n") && !heard.contains("#1 ·"),
        "only what it had not heard: {heard}"
    );
    assert!(heard.ends_with("The owner's new message:\nand now"), "{heard}");
    said(&mut next, "claude", "again");
    assert_eq!(claude_heard(&claude), ("again".into(), true), "told once");
}

#[test]
fn a_picked_record_reaches_the_agent_with_the_command_and_the_lines_to_open() {
    let r = repo("picked-record");
    let talks = CLAUDE_TALKS.replace(
        r#""command":"true""#,
        r#""command":"make drain SHARD_ID=shard-07","description":"Run the drain check""#,
    );
    let claude = fake(&root(), "claude-picked-record", &talks);
    let heard_with = |select: bool| {
        let mut s = session(&r, agent("claude"), &claude);
        s.select_record = select;
        let first = said(&mut s, "claude", "BASH");
        let job = s.job(first).unwrap();
        assert!(job.ran);
        assert_eq!(job.commands.len(), usize::from(select));
        for n in 0..7 {
            let log = format!("12:00:0{n}.250 INFO pool-{n} finished a request in 12ms\n").repeat(200);
            said(&mut s, "claude", &format!("Never restart pool {n} by hand.\n{log}"));
        }
        said(&mut s, "claude", "what does […] mean here?");
        said(&mut s, "claude", "GROW"); // its window passes the handoff size
        let id = said(&mut s, "claude", "then");
        let (heard, resumed) = claude_heard(&claude);
        assert!(!resumed && heard.ends_with("The owner's new message:\nthen"), "{heard}");
        let whole = fs::read_to_string(s.job(id).unwrap().dir.join("record.md")).unwrap();
        (heard, whole)
    };
    let (recent, _) = heard_with(false);
    let (picked, whole) = heard_with(true);
    assert!(
        !recent.contains("SHARD_ID") && !recent.contains("marks where something is left out"),
        "off unless it is asked for: {recent}"
    );
    assert!(picked.contains("$ make drain SHARD_ID=shard-07"), "{picked}");
    assert!(
        (0..7).all(|n| picked.contains(&format!("Never restart pool {n} by hand."))),
        "{picked}"
    );
    assert!(picked.contains("[…] marks where something is left out"), "{picked}");
    let (_, rest) = picked.split_once("#3 · the owner to claude: [lines ").expect(&picked);
    let line: usize = rest.split('-').next().unwrap().parse().unwrap();
    let there = whole.lines().nth(line - 1).unwrap();
    assert_eq!(there, "#3 · the owner to claude: Never restart pool 1 by hand.");
}

#[test]
fn a_fresh_start_can_open_what_its_earlier_commands_printed_and_so_can_the_next_turn() {
    let r = repo("kept-outputs");
    let talks = CLAUDE_TALKS.replace(r#""content":"ok""#, r#""content":"42 rows late""#);
    let claude = fake(&root(), "claude-kept-outputs", &talks);
    for on in [false, true] {
        let mut s = session(&r, agent("claude"), &claude);
        s.record_outputs = on;
        let argv = || fs::read_to_string(format!("{}.argv", claude.display())).unwrap();
        said(&mut s, "claude", "BASH");
        said(&mut s, "claude", "GROW"); // its window passes the handoff size
        assert!(
            !argv().contains("outputs.md"),
            "a conversation that goes on has its output"
        );
        let id = said(&mut s, "claude", "then");
        let file = s.job(id).unwrap().dir.join("outputs.md");
        let (heard, resumed) = claude_heard(&claude);
        assert!(!resumed && heard.ends_with("The owner's new message:\nthen"), "{heard}");
        assert_eq!((file.exists(), heard.contains("outputs.md")), (on, on), "{heard}");
        let rule = format!("Read(/{})", file.display());
        assert_eq!(argv().lines().any(|a| a == rule), on, "{}", argv());
        if on {
            assert!(fs::read_to_string(&file).unwrap().contains("$ true\n42 rows late\n"));
        }
        said(&mut s, "claude", "again");
        let (heard, resumed) = claude_heard(&claude);
        assert_eq!((heard.as_str(), resumed), ("again", true), "told once");
        assert_eq!(argv().lines().any(|a| a == rule), on, "{}", argv());
    }
}

#[test]
fn a_long_conversation_starts_fresh_after_a_restart_and_keeps_the_turns_before_it() {
    let r = repo("restart-long");
    let (codex, claude) = (
        fake(&root(), "codex-restart-long", &codex_ok()),
        fake(&root(), "claude-restart-long", CLAUDE_TALKS),
    );
    let open = || {
        let mut s = session(&r, agent("claude"), &claude);
        s.programs.insert(agent("codex"), codex.clone());
        s.codex_home = root().join("codex-home-golden");
        s
    };
    let mut s = open();
    let long = format!("fix it {}", "x".repeat(5000)); // longer than the record keeps inline
    said(&mut s, "claude", &long);
    said(&mut s, "claude", "GROW"); // its window passes 64k
    said(&mut s, "codex", "take it from here"); // which claude has yet to hear
    let (threads, told, records) = (s.threads(), s.carry(), s.carry_record());
    let mut next = open();
    next.resume(&threads, &told, &records);
    // The first turn after the restart starts fresh, as it would have without one: the 70k conversation is not
    // re-read at every call.
    let id = said(&mut next, "claude", "then");
    let (heard, resumed) = claude_heard(&claude);
    assert!(
        !resumed && heard.starts_with("Ringo's record of this conversation so far, which you start fresh from"),
        "{heard}"
    );
    assert!(
        [
            "#1 · the owner to claude: fix it",
            "#2 · the owner to claude: GROW",
            "#3 · the owner to codex: take it from here"
        ]
        .iter()
        .all(|t| heard.contains(t)),
        "{heard}"
    );
    assert!(
        !heard.contains("Before Ringo restarted") && heard.matches("#3 · the owner to codex").count() == 1,
        "the turn it had not heard is told once, in the record: {heard}"
    );
    assert!(heard.ends_with("The owner's new message:\nthen"), "{heard}");
    let log = &next.job(id).unwrap().log;
    assert!(
        log.iter()
            .any(|l| l.starts_with("handoff: claude starts fresh from Ringo's record of the turns before the restart")),
        "{log:?}"
    );
    // the record inline is cut; the one it names is whole, and this shell's whole record names it too
    assert!(
        !heard.contains(&long) && heard.contains("(cut; the whole is in the record)"),
        "{heard}"
    );
    let uncut = heard
        .split("(these turns uncut: ")
        .nth(1)
        .and_then(|r| r.split(')').next())
        .expect(&heard);
    assert!(fs::read_to_string(uncut).unwrap().contains(&long), "{uncut}");
    let whole = fs::read_to_string(next.job(id).unwrap().dir.join("record.md")).unwrap();
    assert!(whole.contains(&format!("(these turns uncut: {uncut})")), "{whole}");
    said(&mut next, "claude", "after");
    assert_eq!(
        claude_heard(&claude),
        ("after".into(), true),
        "the new conversation goes on"
    );
    // A later fresh start still holds the turns before the restart, then the ones since.
    said(&mut next, "claude", "GROW");
    said(&mut next, "claude", "later");
    let (heard, resumed) = claude_heard(&claude);
    let since = heard
        .find("(Ringo restarted here; the turns since are numbered from #1 again)")
        .expect(&heard);
    assert!(
        !resumed && heard[..since].contains("#3 · the owner to codex: take it from here"),
        "{heard}"
    );
    assert!(
        heard[since..].contains("#1 · the owner to claude: then")
            && heard[since..].contains("#3 · the owner to claude: GROW"),
        "{heard}"
    );
    // /clear: a new conversation hears nothing from before the restart either
    next.forget();
    said(&mut next, "codex", "new");
    assert_eq!(turn_text(&codex), "new");
}

/// A record tells a step by its head, and a step run more than once once, with how many times it ran: in two real
/// 11-turn sessions the step echoes were 71-75% of the record's characters (measured 2026-11-14), and most of an old
/// command's tail is globs and paths the changed files and the diff already tell — while the step's whole text stays
/// in the job's events file. A failed step's cut keeps its end, why it failed. The count still says how many steps
/// there were.
#[test]
fn a_record_tells_a_step_by_its_head_and_a_repeat_once_with_its_count() {
    let r = repo("record-steps");
    // a command whose parsed step (capped at 300 by the parser) is longer than what a record keeps; its tail is
    // distinctive, not a repeat of the head's pattern
    let long = format!(
        "rg -n --hidden needle {}echo found-the-needle",
        "very/long/path/part/".repeat(12)
    );
    // a long command that fails: its step ends in the tool's error, past where a record cuts
    let failing = format!(
        "cargo test --locked {}--no-fail-fast",
        "another/long/path/part/".repeat(10)
    );
    let call = |id: &str, cmd: &str, error: bool| {
        format!(
            r#"echo '{{"type":"assistant","message":{{"id":"a-{id}","content":[{{"type":"tool_use","id":"tu-{id}","name":"Bash","input":{{"command":"{cmd}"}}}}]}},"parent_tool_use_id":null}}'
echo '{{"type":"user","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"tu-{id}","content":"{}","is_error":{error}}}]}},"parent_tool_use_id":null}}'"#,
            if error { "Exit code 101" } else { "ok" }
        )
    };
    let script = format!(
        r#"#!/bin/sh
for a in "$@"; do printf '%s\n' "$a"; done > "$0.argv"
head -n 1 > "$0.stdin"
echo '{{"type":"system","subtype":"init","session_id":"s-1","apiKeySource":"none"}}'
{}
{}
{}
{}
echo '{{"type":"assistant","message":{{"id":"m","content":[],"usage":{{"input_tokens":10,"output_tokens":5}}}},"parent_tool_use_id":null}}'
echo '{{"type":"result","subtype":"success","is_error":false,"result":"done"}}'
"#,
        call("1", &long, false),
        call("2", "pwd", false),
        call("3", &long, false),
        call("4", &failing, true)
    );
    let (claude, codex) = (
        fake(&root(), "claude-record-steps", &script),
        fake(&root(), "codex-record-steps", &codex_ok()),
    );
    let mut s = session(&r, agent("claude"), &claude);
    s.programs.insert(agent("codex"), codex.clone());
    said(&mut s, "claude", "look around");
    let id = said(&mut s, "codex", "and?"); // codex has yet to hear claude's turn: it goes in as its record
    let whole = fs::read_to_string(s.job(id).unwrap().dir.join("record.md")).unwrap();
    let head = long.chars().take(140).collect::<String>();
    let tail: String = long.chars().skip(200).collect();
    assert!(
        whole.contains("steps (4 in all):") && whole.contains(&head) && whole.contains("$ pwd"),
        "{whole}"
    );
    assert!(
        !whole.contains(&tail),
        "the tail of a long step is not in the record: {whole}"
    );
    assert_eq!(
        whole.matches(&head).count(),
        1,
        "the step run twice is told once: {whole}"
    );
    assert!(
        whole.contains("… (2 times) | $ pwd"),
        "a cut step is marked, and a repeat says how many times it ran: {whole}"
    );
    assert!(!whole.contains("same again"), "{whole}");
    // the failed step is cut, but its end — why it failed — is kept
    assert!(
        whole.contains("✗ $ cargo test --locked another/long/path/part/") && whole.contains("… · Exit code 101"),
        "{whole}"
    );
    assert!(
        !whole.contains("--no-fail-fast"),
        "the failed step's middle is cut: {whole}"
    );
}

#[test]
fn a_fresh_start_after_an_older_shells_restart_still_hears_the_turns_before_it() {
    let r = repo("restart-older");
    let (codex, claude) = (
        fake(&root(), "codex-restart-older", &codex_ok()),
        fake(&root(), "claude-restart-older", CLAUDE_TALKS),
    );
    let open = || {
        let mut s = session(&r, agent("claude"), &claude);
        s.programs.insert(agent("codex"), codex.clone());
        s.codex_home = root().join("codex-home-golden");
        s
    };
    let mut s = open();
    said(&mut s, "claude", "fix it"); // codex has no conversation yet
    // a shell from before records were handed on: conversations and what each agent had yet to hear, no records
    let (threads, told) = (s.threads(), s.carry());
    let mut next = open();
    next.resume(&threads, &told, &[]);
    said(&mut next, "claude", "and now");
    said(&mut next, "codex", "your turn");
    let heard = turn_text(&codex);
    let since = heard
        .find("(Ringo restarted here; the turns since are numbered from #1 again)")
        .expect(&heard);
    assert!(
        heard.starts_with("Ringo's record of this conversation so far")
            && heard[..since].contains("the owner to claude: fix it"),
        "{heard}"
    );
    assert!(
        heard[since..].contains("#1 · the owner to claude: and now") && !heard.contains("Before Ringo restarted"),
        "{heard}"
    );
    // /clear right after such a restart: the new conversation hears none of what codex had yet to be told
    let mut cleared = open();
    cleared.resume(&threads, &told, &[]);
    cleared.forget();
    said(&mut cleared, "codex", "new");
    assert_eq!(turn_text(&codex), "new");
}

#[test]
fn a_conversation_kept_after_each_turn_goes_on_after_a_crash() {
    let r = repo("crash");
    let (codex, claude) = (
        fake(&root(), "codex-crash", &codex_ok()),
        fake(&root(), "claude-crash", CLAUDE_TALKS),
    );
    let open = || {
        let mut s = session(&r, agent("claude"), &claude);
        s.programs.insert(agent("codex"), codex.clone());
        s.codex_home = root().join("codex-home-golden");
        s
    };
    let state = root().join("state");
    let mut s = open();
    said(&mut s, "claude", "fix it");
    let path = s.keep(None).unwrap(); // the shell keeps it after every turn
    said(&mut s, "codex", "take it from here");
    assert_eq!(s.keep(None).unwrap(), path, "one file per shell, replaced whole");
    let (dir, folder) = (s.dir.clone(), s.repo.clone());
    drop(s); // a crash: nothing more is written
    // `ringo --resume` lists it for this folder alone, by the owner's latest message
    let listed = kept(&state, &folder);
    let ours: Vec<&Kept> = listed.iter().filter(|k| k.path == path).collect();
    assert_eq!(ours.len(), 1, "{listed:?}");
    assert_eq!(ours[0].about, "take it from here");
    assert!(!kept(&state, &root().join("elsewhere")).iter().any(|k| k.path == path));
    let mut next = open();
    assert!(next.go_on(&path).is_some());
    said(&mut next, "claude", "and now");
    let (heard, resumed) = claude_heard(&claude);
    assert!(
        resumed && heard.contains("#2 · the owner to codex: take it from here") && !heard.contains("#1 ·"),
        "{heard}"
    );
    // once the new shell keeps its own, the crashed one is no longer listed: one conversation, one entry
    let own = next.keep(None).unwrap();
    let listed = kept(&state, &folder);
    assert!(
        listed.iter().any(|k| k.path == own && k.about == "and now") && !listed.iter().any(|k| k.path == path),
        "{listed:?}"
    );
    assert!(dir.join("resumed.json").exists());
    // newest first, so Enter takes the latest: an older conversation of the same folder comes after
    let older = state.join("shell").join("0-older");
    fs::create_dir_all(&older).unwrap();
    fs::write(
        older.join("resume.json"),
        serde_json::json!({"folder": folder, "saved": 1, "about": "older"}).to_string(),
    )
    .unwrap();
    let mine: Vec<String> = kept(&state, &folder)
        .into_iter()
        .map(|k| k.about)
        .filter(|a| a == "older" || a == "and now")
        .collect();
    assert_eq!(mine, ["and now", "older"]);
    fs::remove_dir_all(&older).unwrap();
    // a shell that goes on and keeps before a turn of its own (a /restart right away) is still listed by the latest
    let mut again = open();
    again.go_on(&own).unwrap();
    let theirs = again.keep(None).unwrap();
    assert!(
        kept(&state, &folder)
            .iter()
            .any(|k| k.path == theirs && k.about == "and now")
    );
    // /separate goes on as /separate: neither agent is then told what the other does
    let mut alone = open();
    alone.separate = true;
    said(&mut alone, "claude", "alone");
    let mut after = open();
    after.go_on(&alone.keep(None).unwrap()).unwrap();
    assert!(after.separate && !again.separate);
}

#[test]
fn a_task_attaches_a_finished_agent_job_and_survives_resume() {
    let r = repo("task-attach");
    let claude = fake(&root(), "claude-task", CLAUDE_TALKS);
    let state = root().join("task-attach-state");
    let open = || {
        let mut s = Session::with_state_home(&r, &state, &state).unwrap();
        s.programs.insert(agent("claude"), claude.clone());
        s
    };
    let mut s = open();
    let id = said(&mut s, "claude", "fix it");
    let store = s.task_store().unwrap();
    let made = store.create("task-create", "Ship the task engine").unwrap();
    s.select_task(&made.id).unwrap();
    let job = JobRef::from_job(s.job(id).unwrap()).unwrap();
    assert_eq!((job.shell_id, job.agent.as_str(), job.write), (id, "claude", false));
    assert!(job.evidence.iter().any(|e| e.reference.ends_with("reply.md")));
    let attached = store
        .attach(&made.id, made.revision, "task-attach-1", job.clone())
        .unwrap();
    assert_eq!((attached.revision, attached.jobs.len()), (2, 1));
    let path = s.keep(None).unwrap();
    drop(s);

    // The job's shell number and folder are not restored with the conversation, but its durable reference is.
    let mut next = open();
    next.go_on(&path).unwrap();
    let task = next.selected_task().unwrap().unwrap();
    assert_eq!(task.jobs, vec![job]);
    assert!(task.concise_view().contains("completion does not accept the task"));
    assert!(next.selected_task_error.is_none());
}

#[test]
fn task_assignments_cross_agents_and_restart_with_immutable_evidence_and_native_deltas() {
    let r = repo("task-context");
    let (codex, claude) = (
        fake(&root(), "codex-task-context", &codex_ok()),
        fake(&root(), "claude-task-context", CLAUDE_TALKS),
    );
    let state = root().join("task-context-state");
    let open = || {
        let mut s = Session::with_state_home(&r, &state, &state).unwrap();
        s.programs.insert(agent("codex"), codex.clone());
        s.programs.insert(agent("claude"), claude.clone());
        s.codex_home = root().join("codex-home-golden");
        s
    };
    let mut s = open();
    let claude_job = said(&mut s, "claude", "fix it before the task exists");
    assert_eq!(
        claude_heard(&claude),
        ("fix it before the task exists".into(), false),
        "no-task chat stays lean"
    );
    let store = s.task_store().unwrap();
    let mut task = store
        .create("context-create", "  Preserve the exact objective 🌍.  ")
        .unwrap();
    s.select_task(&task.id).unwrap();
    for (request, update) in [
        (
            "context-constraint",
            TaskUpdate::AddConstraint("Never weaken authentication.".into()),
        ),
        (
            "context-decision",
            TaskUpdate::AddDecision {
                text: "Reuse the existing parser.".into(),
                status: DecisionStatus::Accepted,
            },
        ),
        (
            "context-issue",
            TaskUpdate::AddIssue("The owner must choose the rollout.".into()),
        ),
        ("context-next", TaskUpdate::NextAction("Continue with Codex.".into())),
    ] {
        task = store.update(&task.id, task.revision, request, update).unwrap();
    }
    task = store
        .attach(
            &task.id,
            task.revision,
            "context-attach",
            JobRef::from_job(s.job(claude_job).unwrap()).unwrap(),
        )
        .unwrap();
    let private_job = s.job(claude_job).unwrap().dir.clone();
    said(&mut s, "codex", "take over this task");
    let full = turn_text(&codex);
    assert!(full.starts_with("RINGO TASK ASSIGNMENT\nKind: full"), "{full}");
    for expected in [
        "  Preserve the exact objective 🌍.  ",
        "Never weaken authentication.",
        "Reuse the existing parser.",
        "The owner must choose the rollout.",
        "Continue with Codex.",
        "ATTRIBUTED AGENT CLAIM",
        "e-",
    ] {
        assert!(full.contains(expected), "missing {expected:?}:\n{full}");
    }
    assert!(
        !full.contains(&private_job.to_string_lossy().into_owned()),
        "private paths are not evidence capabilities"
    );
    assert!(threads(&codex).last().unwrap()["method"] == "thread/start");

    // Only acknowledged state becomes the resume baseline. Survive a shell restart and persist a second owner change.
    task = store
        .update(
            &task.id,
            task.revision,
            "context-pending",
            TaskUpdate::AddConstraint("Preserve undo as well.".into()),
        )
        .unwrap();
    let kept = s.keep(None).unwrap();
    drop(s);
    let mut s = open();
    s.go_on(&kept).unwrap();
    let store = s.task_store().unwrap();
    task = store
        .update(
            &task.id,
            task.revision,
            "context-after-restart",
            TaskUpdate::NextAction("Retry the pending delta.".into()),
        )
        .unwrap();
    said(&mut s, "codex", "after restart");
    let delta = turn_text(&codex);
    assert!(delta.starts_with("RINGO TASK ASSIGNMENT\nKind: delta"), "{delta}");
    assert!(
        delta.contains("Preserve undo as well.") && delta.contains("Retry the pending delta."),
        "{delta}"
    );
    assert!(
        !delta.contains("Never weaken authentication.") && !delta.contains("ATTRIBUTED AGENT CLAIM"),
        "unchanged state was repeated:\n{delta}"
    );
    assert!(threads(&codex).last().unwrap()["method"] == "thread/resume");
    said(&mut s, "codex", "no task changes");
    assert!(
        !turn_text(&codex).contains("RINGO TASK ASSIGNMENT"),
        "an unchanged resume repeats no assignment"
    );

    // Reverse direction: Claude already has a native thread, but no task cursor on it, so it gets a complete assignment.
    let codex_job = s
        .jobs
        .iter()
        .find(|j| matches!(j.kind, ringo_cli::Kind::Agent { agent: who, .. } if who == agent("codex")))
        .unwrap()
        .id;
    let _task = store
        .attach(
            &task.id,
            task.revision,
            "reverse-attach",
            JobRef::from_job(s.job(codex_job).unwrap()).unwrap(),
        )
        .unwrap();
    said(&mut s, "claude", "take it back");
    let (reverse, resumed) = claude_heard(&claude);
    assert!(
        resumed && reverse.starts_with("RINGO TASK ASSIGNMENT\nKind: full"),
        "{reverse}"
    );
    assert!(
        reverse.contains("Preserve undo as well.") && reverse.contains("Retry the pending delta."),
        "{reverse}"
    );
}

/// A Codex thread "t-1" whose cumulative usage grows by 100 input tokens a turn. Before its model acts it emits what
/// `$0.before` holds (once), after its model acts what `$0.after` holds (once); `$0.fail` makes the turn fail.
fn codex_compacting() -> String {
    codex_script(
        "",
        r#"n=$(cat "$0.n" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$0.n"
if [ -f "$0.before" ]; then cat "$0.before"; rm "$0.before"; fi
if [ -f "$0.fail" ]; then rm "$0.fail"
  echo '{"method":"turn/completed","params":{"threadId":"t-1","turn":{"status":"failed","error":{"message":"stopped after compaction"}}}}'; exit 0; fi
echo '{"method":"item/started","params":{"threadId":"t-1","item":{"type":"commandExecution","command":"ls"}}}'
if [ -f "$0.after" ]; then cat "$0.after"; rm "$0.after"; fi
echo '{"method":"item/completed","params":{"threadId":"t-1","item":{"type":"agentMessage","text":"ok"}}}'
echo '{"method":"thread/tokenUsage/updated","params":{"threadId":"t-1","tokenUsage":{"total":{"inputTokens":'$((n*100))',"cachedInputTokens":0,"outputTokens":'$n'}}}}'
echo '{"method":"turn/completed","params":{"threadId":"t-1","turn":{"status":"completed"}}}'"#,
    )
}

const CODEX_COMPACTED: &str =
    "{\"method\":\"item/completed\",\"params\":{\"threadId\":\"t-1\",\"item\":{\"type\":\"contextCompaction\"}}}\n";

#[test]
fn a_native_compaction_makes_the_next_turn_resend_the_full_assignment_on_the_same_thread() {
    let r = repo("task-compaction");
    let codex = fake(&root(), "codex-task-compaction", &codex_compacting());
    let state = root().join("task-compaction-state");
    let open = || {
        let mut s = Session::with_state_home(&r, &state, &state).unwrap();
        s.programs.insert(agent("codex"), codex.clone());
        s.codex_home = root().join("codex-home-task-compaction");
        s.context_mode = ringo_cli::context_policy::Mode::Static;
        s
    };
    let mut s = open();
    let store = s.task_store().unwrap();
    let mut task = store
        .create("compaction-create", "Keep the owner's state across compaction 🌍")
        .unwrap();
    task = store
        .update(
            &task.id,
            task.revision,
            "compaction-c1",
            TaskUpdate::AddConstraint("Never drop rollback.".into()),
        )
        .unwrap();
    s.select_task(&task.id).unwrap();
    said(&mut s, "codex", "begin");
    assert!(turn_text(&codex).starts_with("RINGO TASK ASSIGNMENT\nKind: full"));
    // delivery: a delta reaches the model (acknowledged by its action), then the provider compacts the thread
    task = store
        .update(
            &task.id,
            task.revision,
            "compaction-c2",
            TaskUpdate::AddConstraint("Keep the API stable.".into()),
        )
        .unwrap();
    fs::write(format!("{}.after", codex.display()), CODEX_COMPACTED).unwrap();
    let compacted = said(&mut s, "codex", "work on it");
    assert!(turn_text(&codex).starts_with("RINGO TASK ASSIGNMENT\nKind: delta"));
    let job = s.job(compacted).unwrap();
    assert_eq!(job.compactions, 1);
    assert!(
        job.log
            .iter()
            .any(|l| l.contains("task assignment cursor(s) on this conversation invalidated")),
        "{:?}",
        job.log
    );
    // cumulative usage is untouched by the compaction: the turn counts what it added, as any resumed turn
    assert_eq!(
        job.tokens,
        Tokens {
            input: 100,
            cache_read: 0,
            cache_write: 0,
            output: 1
        }
    );
    // a restart: the invalidation is durable, not only this process's memory
    let kept = s.keep(None).unwrap();
    drop(s);
    let mut s = open();
    s.go_on(&kept).unwrap();
    // same task revision, same thread (resumed, never reset): the complete owner state again
    said(&mut s, "codex", "go on");
    let refresh = turn_text(&codex);
    assert!(refresh.starts_with("RINGO TASK ASSIGNMENT\nKind: full"), "{refresh}");
    assert!(
        refresh.contains(&format!("Task: {} at revision {}", task.id, task.revision)),
        "{refresh}"
    );
    assert!(
        refresh.contains("Never drop rollback.") && refresh.contains("Keep the API stable."),
        "{refresh}"
    );
    assert_eq!(threads(&codex).last().unwrap()["method"], "thread/resume");
    assert_eq!(threads(&codex).last().unwrap()["params"]["threadId"], "t-1");
    // acknowledged: nothing new is repeated, and a later change is a delta again
    said(&mut s, "codex", "nothing changed");
    assert!(
        !turn_text(&codex).contains("RINGO TASK ASSIGNMENT"),
        "{}",
        turn_text(&codex)
    );
    store
        .update(
            &task.id,
            task.revision,
            "compaction-c3",
            TaskUpdate::NextAction("Ship it.".into()),
        )
        .unwrap();
    said(&mut s, "codex", "next");
    let delta = turn_text(&codex);
    assert!(
        delta.starts_with("RINGO TASK ASSIGNMENT\nKind: delta") && delta.contains("Ship it."),
        "{delta}"
    );
    assert!(!delta.contains("Never drop rollback."), "{delta}");
}

/// The task's acknowledgement cursor files under `state` (`<task>/cursors/*.json`), by path.
fn cursor_files(state: &Path, task: &str) -> Vec<PathBuf> {
    fn walk(dir: &Path, task: &str, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, task, out);
            } else if path.extension().is_some_and(|e| e == "json")
                && path
                    .parent()
                    .is_some_and(|p| p.ends_with(Path::new(task).join("cursors")))
            {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(state, task, &mut out);
    out.sort();
    out
}

#[test]
fn a_pending_refresh_survives_a_restart_even_when_a_stale_cursor_is_back_at_the_same_revision() {
    let r = repo("task-compaction-restart");
    let codex = fake(&root(), "codex-task-compaction-restart", &codex_compacting());
    let state = root().join("task-compaction-restart-state");
    let open = || {
        let mut s = Session::with_state_home(&r, &state, &state).unwrap();
        s.programs.insert(agent("codex"), codex.clone());
        s.codex_home = root().join("codex-home-task-compaction-restart");
        s.context_mode = ringo_cli::context_policy::Mode::Static;
        s
    };
    let mut s = open();
    let store = s.task_store().unwrap();
    let mut task = store.create("restart-create", "Refresh after a restart").unwrap();
    task = store
        .update(
            &task.id,
            task.revision,
            "restart-c1",
            TaskUpdate::AddConstraint("Keep the audit log.".into()),
        )
        .unwrap();
    s.select_task(&task.id).unwrap();
    said(&mut s, "codex", "begin");
    assert!(turn_text(&codex).starts_with("RINGO TASK ASSIGNMENT\nKind: full"));
    // the cursor the full assignment left, at the task's current revision (nothing changes from here on)
    let cursors = cursor_files(&state, &task.id);
    assert_eq!(cursors.len(), 1, "{cursors:?}");
    let stale = fs::read(&cursors[0]).unwrap();
    // the provider compacts the thread on a turn with no new owner state
    fs::write(format!("{}.after", codex.display()), CODEX_COMPACTED).unwrap();
    let compacted = said(&mut s, "codex", "work on it");
    assert!(!turn_text(&codex).contains("RINGO TASK ASSIGNMENT"));
    assert_eq!(s.job(compacted).unwrap().compactions, 1);
    assert!(
        cursor_files(&state, &task.id).is_empty(),
        "the compaction removes the cursor"
    );
    let usage_before = s.job(compacted).unwrap().tokens;
    // the stale cursor is back on disk (a removal that did not hold), and the shell restarts
    fs::write(&cursors[0], &stale).unwrap();
    let kept = s.keep(None).unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&kept).unwrap()).unwrap();
    assert_eq!(saved["refresh"], serde_json::json!([["codex", "t-1"]]), "{saved}");
    drop(s);
    let mut s = open();
    s.go_on(&kept).unwrap();
    // the restored refresh removed the stale cursor again; the provider thread and its running usage go on
    assert!(
        cursor_files(&state, &task.id).is_empty(),
        "the stale cursor is not resumed"
    );
    let refreshed = said(&mut s, "codex", "go on");
    let refresh = turn_text(&codex);
    assert!(refresh.starts_with("RINGO TASK ASSIGNMENT\nKind: full"), "{refresh}");
    assert!(
        refresh.contains(&format!("Task: {} at revision {}", task.id, task.revision)),
        "{refresh}"
    );
    assert!(refresh.contains("Keep the audit log."), "{refresh}");
    assert_eq!(threads(&codex).last().unwrap()["method"], "thread/resume");
    assert_eq!(threads(&codex).last().unwrap()["params"]["threadId"], "t-1");
    // the third turn adds 100 input tokens over the running total the restart handed on, not all 300 again
    assert_eq!(
        usage_before,
        Tokens {
            input: 100,
            cache_read: 0,
            cache_write: 0,
            output: 1
        }
    );
    assert_eq!(
        s.job(refreshed).unwrap().tokens,
        Tokens {
            input: 100,
            cache_read: 0,
            cache_write: 0,
            output: 1
        }
    );
    // acknowledged once more: the refresh is done, and a later restart owes nothing
    said(&mut s, "codex", "nothing changed");
    assert!(
        !turn_text(&codex).contains("RINGO TASK ASSIGNMENT"),
        "{}",
        turn_text(&codex)
    );
    let kept = s.keep(None).unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&kept).unwrap()).unwrap();
    assert_eq!(saved["refresh"], serde_json::json!([]), "{saved}");
}

#[test]
fn a_refresh_stays_owed_to_every_task_on_the_thread_until_all_its_cursors_are_gone() {
    let r = repo("task-compaction-two");
    let codex = fake(&root(), "codex-task-compaction-two", &codex_compacting());
    let state = root().join("task-compaction-two-state");
    let mut s = Session::with_state_home(&r, &state, &state).unwrap();
    s.programs.insert(agent("codex"), codex.clone());
    s.codex_home = root().join("codex-home-task-compaction-two");
    s.context_mode = ringo_cli::context_policy::Mode::Static;
    let store = s.task_store().unwrap();
    let mut a = store.create("two-a-create", "Task A").unwrap();
    a = store
        .update(
            &a.id,
            a.revision,
            "two-a-c1",
            TaskUpdate::AddConstraint("A keeps its audit log.".into()),
        )
        .unwrap();
    let mut b = store.create("two-b-create", "Task B").unwrap();
    b = store
        .update(
            &b.id,
            b.revision,
            "two-b-c1",
            TaskUpdate::AddConstraint("B never drops rollback.".into()),
        )
        .unwrap();
    // both tasks are delivered and acknowledged on the same Codex thread t-1
    s.select_task(&b.id).unwrap();
    said(&mut s, "codex", "begin B");
    assert!(turn_text(&codex).starts_with("RINGO TASK ASSIGNMENT\nKind: full"));
    s.select_task(&a.id).unwrap();
    said(&mut s, "codex", "begin A");
    assert!(turn_text(&codex).starts_with("RINGO TASK ASSIGNMENT\nKind: full"));
    let b_cursors = cursor_files(&state, &b.id);
    assert_eq!(b_cursors.len(), 1, "{b_cursors:?}");
    let b_cursor = b_cursors[0].clone();
    let b_stale = fs::read(&b_cursor).unwrap();
    // a deterministic removal fault (independent of permissions): B's cursor path is a non-empty directory
    fs::remove_file(&b_cursor).unwrap();
    fs::create_dir_all(b_cursor.join("held")).unwrap();
    fs::write(b_cursor.join("held").join("x"), "x").unwrap();
    // the provider compacts t-1 during A's turn; B's cursor cannot be removed
    fs::write(format!("{}.after", codex.display()), CODEX_COMPACTED).unwrap();
    let compacted = said(&mut s, "codex", "work on A");
    let log = &s.job(compacted).unwrap().log;
    assert!(
        log.iter().any(|l| l.contains("could not be invalidated on disk")),
        "{log:?}"
    );
    // A's refresh is complete, but the retried invalidation fails again: nothing is acknowledged, the marker stays
    let refreshed = said(&mut s, "codex", "go on A");
    let refresh = turn_text(&codex);
    assert!(
        refresh.starts_with("RINGO TASK ASSIGNMENT\nKind: full") && refresh.contains("A keeps its audit log."),
        "{refresh}"
    );
    let log = &s.job(refreshed).unwrap().log;
    assert!(
        log.iter()
            .any(|l| l.contains("task assignment was not acknowledged") && l.contains("compacted")),
        "{log:?}"
    );
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(s.keep(None).unwrap()).unwrap()).unwrap();
    assert_eq!(saved["refresh"], serde_json::json!([["codex", "t-1"]]), "{saved}");
    // the fault clears and B's stale cursor is back at B's unchanged revision: B is still owed the complete state
    fs::remove_dir_all(&b_cursor).unwrap();
    fs::write(&b_cursor, &b_stale).unwrap();
    s.select_task(&b.id).unwrap();
    said(&mut s, "codex", "go on B");
    let refresh = turn_text(&codex);
    assert!(refresh.starts_with("RINGO TASK ASSIGNMENT\nKind: full"), "{refresh}");
    assert!(
        refresh.contains(&format!("Task: {} at revision {}", b.id, b.revision))
            && refresh.contains("B never drops rollback."),
        "{refresh}"
    );
    assert_eq!(threads(&codex).last().unwrap()["params"]["threadId"], "t-1");
    // now every cursor on t-1 was removed before B's acknowledgement: the refresh is done
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(s.keep(None).unwrap()).unwrap()).unwrap();
    assert_eq!(saved["refresh"], serde_json::json!([]), "{saved}");
    said(&mut s, "codex", "nothing changed for B");
    assert!(
        !turn_text(&codex).contains("RINGO TASK ASSIGNMENT"),
        "{}",
        turn_text(&codex)
    );
    // A was never acknowledged after the compaction, so it gets its complete state once more
    s.select_task(&a.id).unwrap();
    said(&mut s, "codex", "back to A");
    assert!(
        turn_text(&codex).starts_with("RINGO TASK ASSIGNMENT\nKind: full"),
        "{}",
        turn_text(&codex)
    );
}

#[test]
fn a_compaction_before_delivery_is_never_acknowledged_and_a_subagents_compaction_changes_nothing() {
    let r = repo("task-compaction-fail");
    let codex = fake(&root(), "codex-task-compaction-fail", &codex_compacting());
    let state = root().join("task-compaction-fail-state");
    let mut s = Session::with_state_home(&r, &state, &state).unwrap();
    s.programs.insert(agent("codex"), codex.clone());
    s.codex_home = root().join("codex-home-task-compaction-fail");
    s.context_mode = ringo_cli::context_policy::Mode::Static;
    let store = s.task_store().unwrap();
    let mut task = store
        .create("compaction-fail-create", "Survive a failed compacted turn")
        .unwrap();
    s.select_task(&task.id).unwrap();
    said(&mut s, "codex", "begin");
    // a subagent's compaction (another thread) does not invalidate the parent: the next turn sends nothing new
    fs::write(format!("{}.after", codex.display()),
              "{\"method\":\"item/completed\",\"params\":{\"threadId\":\"t-sub\",\"item\":{\"type\":\"contextCompaction\"}}}\n").unwrap();
    let sub = said(&mut s, "codex", "with a subagent");
    assert_eq!(s.job(sub).unwrap().compactions, 0);
    said(&mut s, "codex", "after the subagent");
    assert!(
        !turn_text(&codex).contains("RINGO TASK ASSIGNMENT"),
        "{}",
        turn_text(&codex)
    );
    // a delta is prepared; the provider compacts before the model acts, and the turn fails
    task = store
        .update(
            &task.id,
            task.revision,
            "compaction-fail-c1",
            TaskUpdate::AddConstraint("Pending through failure.".into()),
        )
        .unwrap();
    fs::write(format!("{}.before", codex.display()), CODEX_COMPACTED).unwrap();
    fs::write(format!("{}.fail", codex.display()), "").unwrap();
    let failed = s.launch_agent(agent("codex"), false, "this turn fails").unwrap();
    assert!(matches!(wait(&mut s, failed), Status::Failed(_)));
    assert!(turn_text(&codex).starts_with("RINGO TASK ASSIGNMENT\nKind: delta"));
    assert!(
        s.job(failed)
            .unwrap()
            .log
            .iter()
            .any(|l| l.contains("is not counted as retained")),
        "{:?}",
        s.job(failed).unwrap().log
    );
    // the next turn is complete (not a delta from the pre-compaction cursor), and carries the pending constraint
    said(&mut s, "codex", "retry");
    let retry = turn_text(&codex);
    assert!(
        retry.starts_with("RINGO TASK ASSIGNMENT\nKind: full") && retry.contains("Pending through failure."),
        "{retry}"
    );
    let _ = task;
}

#[test]
fn every_turn_reports_its_assembly_and_an_opt_in_ceiling_refuses_before_any_model_call() {
    let r = repo("task-assembly");
    let codex = fake(&root(), "codex-task-assembly", &codex_compacting());
    let state = root().join("task-assembly-state");
    let mut s = Session::with_state_home(&r, &state, &state).unwrap();
    s.programs.insert(agent("codex"), codex.clone());
    s.codex_home = root().join("codex-home-task-assembly");
    s.context_mode = ringo_cli::context_policy::Mode::Static;
    let store = s.task_store().unwrap();
    let task = store.create("assembly-create", "Account for every byte").unwrap();
    s.select_task(&task.id).unwrap();
    let message = "héllo 🌍 wörld";
    let first = said(&mut s, "codex", message);
    let sent = turn_text(&codex);
    let a = s.job(first).unwrap().assembly.clone().unwrap();
    assert_eq!(
        a["total"].as_u64().unwrap() as usize,
        sent.len(),
        "exact UTF-8 bytes of what was sent"
    );
    assert_eq!(a["current_message"].as_u64().unwrap() as usize, message.len());
    assert_eq!(a["assignment_kind"], "full");
    let parts: u64 = ["assignment", "anchor_record", "envelope", "current_message"]
        .iter()
        .map(|k| a[*k].as_u64().unwrap())
        .sum();
    assert_eq!(parts, a["total"].as_u64().unwrap());
    assert!(a["estimate_tokens"]["method"].as_str().unwrap().contains("estimate"));
    assert!(a["provider_overhead"].as_str().unwrap().starts_with("unknown"));
    assert!(
        a.get("output_reserve").is_none(),
        "no output reserve is known, so none is claimed"
    );
    let rows = usage_rows(&state);
    assert_eq!(rows.last().unwrap()["assembly"]["total"], a["total"]);
    assert!(
        s.context_report(&[agent("codex")])
            .contains(&format!("last turn sent {} bytes", sent.len()))
    );
    // an opt-in ceiling: a turn over it is refused before dispatch, nothing clipped, nothing acknowledged
    let calls = fs::read_to_string(format!("{}.n", codex.display())).unwrap();
    store
        .update(
            &task.id,
            task.revision,
            "assembly-c1",
            TaskUpdate::AddConstraint("x".repeat(3_000)),
        )
        .unwrap();
    s.prompt_ceiling = Some(1_000);
    let before_report = s.context_report(&[agent("codex")]);
    let before_assignments = fs::read_dir(
        cursor_files(&state, &task.id)[0]
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("assignments"),
    )
    .unwrap()
    .count();
    let err = s.launch_agent(agent("codex"), false, "a long one").unwrap_err();
    assert!(
        err.contains("over RINGO_PROMPT_MAX_BYTES=1000")
            && err.contains("your message 10")
            && err.contains("no model call"),
        "{err}"
    );
    assert_eq!(
        fs::read_to_string(format!("{}.n", codex.display())).unwrap(),
        calls,
        "the provider was never started"
    );
    assert_eq!(
        s.context_report(&[agent("codex")]),
        before_report,
        "refused text is never labelled sent"
    );
    let after_assignments = fs::read_dir(
        cursor_files(&state, &task.id)[0]
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("assignments"),
    )
    .unwrap()
    .count();
    assert_eq!(
        before_assignments, after_assignments,
        "refused prompts publish no assignment"
    );
    // the refused turn left the conversation and the pending delta as they were
    s.prompt_ceiling = None;
    said(&mut s, "codex", "now it fits");
    let delta = turn_text(&codex);
    assert!(
        delta.starts_with("RINGO TASK ASSIGNMENT\nKind: delta") && delta.contains(&"x".repeat(3_000)),
        "{delta}"
    );
    assert_eq!(threads(&codex).last().unwrap()["method"], "thread/resume");
    // a malformed ceiling refuses rather than silently running without one
    s.prompt_ceiling_error = ringo_cli::prompt_ceiling_from(Some("lots")).err();
    assert!(
        s.launch_agent(agent("codex"), false, "x")
            .unwrap_err()
            .contains("not a positive whole number")
    );
    assert_eq!(ringo_cli::prompt_ceiling_from(Some(" 4096 ")), Ok(Some(4096)));
    assert_eq!(ringo_cli::prompt_ceiling_from(None), Ok(None));
    assert!(ringo_cli::prompt_ceiling_from(Some("0")).is_err());
}

#[test]
fn unchanged_cumulative_usage_does_not_acknowledge_an_undelivered_delta() {
    let r = repo("task-stale-usage");
    let working = fake(&root(), "codex-stale-usage-working", &codex_ok());
    // A resumed thread that reports the same total as before, does no model work and fails.
    let idle = fake(
        &root(),
        "codex-stale-usage-idle",
        &codex_script(
            "",
            r#"echo '{"method":"thread/tokenUsage/updated","params":{"threadId":"t-1","tokenUsage":{"total":{"inputTokens":10,"cachedInputTokens":4,"outputTokens":2}}}}'
echo '{"method":"turn/completed","params":{"threadId":"t-1","turn":{"status":"failed","error":{"message":"no model work"}}}}'"#,
        ),
    );
    let state = root().join("task-stale-usage-state");
    let mut s = Session::with_state_home(&r, &state, &state).unwrap();
    s.programs.insert(agent("codex"), working.clone());
    s.codex_home = root().join("codex-home-stale-usage");
    let store = s.task_store().unwrap();
    let task = store.create("stale-create", "Keep the pending delta.").unwrap();
    s.select_task(&task.id).unwrap();
    said(&mut s, "codex", "begin the task");
    assert!(turn_text(&working).starts_with("RINGO TASK ASSIGNMENT\nKind: full"));

    // A fresh owner change is pending when the resumed turn repeats its earlier cumulative total and fails.
    let _task = store
        .update(
            &task.id,
            task.revision,
            "stale-constraint",
            TaskUpdate::AddConstraint("Still pending.".into()),
        )
        .unwrap();
    s.programs.insert(agent("codex"), idle.clone());
    let failed = s.launch_agent(agent("codex"), false, "do no work").unwrap();
    assert_eq!(wait(&mut s, failed), Status::Failed("codex: no model work".into()));

    // The cursor did not advance: the next turn is still a delta carrying the change the failed turn never received.
    s.programs.insert(agent("codex"), working.clone());
    said(&mut s, "codex", "retry the task");
    let delta = turn_text(&working);
    assert!(delta.starts_with("RINGO TASK ASSIGNMENT\nKind: delta"), "{delta}");
    assert!(
        delta.contains("Still pending."),
        "the undelivered change was lost:\n{delta}"
    );
}

#[test]
fn a_restarted_shell_cannot_acknowledge_from_a_provider_total_it_never_observed() {
    // The crash window: the provider thread advanced after the shell's last keep, so the restored watermark lags
    // the thread. A resumed turn that only repeats that historical total and fails did no work here: its first
    // cumulative report is untrusted until this process has observed the thread's earlier total, or a model
    // action or reply settles the turn.
    let r = repo("task-restart-usage");
    let working = fake(&root(), "codex-restart-usage-working", &codex_ok());
    let ahead = fake(
        &root(),
        "codex-restart-usage-ahead",
        &codex_script(
            "",
            r#"echo '{"method":"thread/tokenUsage/updated","params":{"threadId":"t-1","tokenUsage":{"total":{"inputTokens":20,"cachedInputTokens":8,"outputTokens":4}}}}'
echo '{"method":"turn/completed","params":{"threadId":"t-1","turn":{"status":"failed","error":{"message":"no model work"}}}}'"#,
        ),
    );
    let state = root().join("task-restart-usage-state");
    let open = || {
        let mut s = Session::with_state_home(&r, &state, &state).unwrap();
        s.codex_home = root().join("codex-home-restart-usage");
        s
    };
    let mut s = open();
    s.programs.insert(agent("codex"), working.clone());
    let store = s.task_store().unwrap();
    let task = store
        .create("restart-create", "Keep the pending delta across a crash.")
        .unwrap();
    s.select_task(&task.id).unwrap();
    said(&mut s, "codex", "begin the task");
    assert!(turn_text(&working).starts_with("RINGO TASK ASSIGNMENT\nKind: full"));
    // The shell kept its watermark at the first turn's total (10/4/2), then crashed: the provider thread is ahead.
    let kept = s.keep(None).unwrap();
    drop(s);
    let _task = store
        .update(
            &task.id,
            task.revision,
            "restart-constraint",
            TaskUpdate::AddConstraint("Survives the crash window.".into()),
        )
        .unwrap();
    let mut next = open();
    assert!(next.go_on(&kept).is_some());
    next.programs.insert(agent("codex"), ahead.clone());
    let failed = next.launch_agent(agent("codex"), false, "do no work").unwrap();
    assert_eq!(wait(&mut next, failed), Status::Failed("codex: no model work".into()));
    // The historical total did not acknowledge: the next turn is still a delta carrying the owner's change.
    next.programs.insert(agent("codex"), working.clone());
    said(&mut next, "codex", "retry the task");
    let delta = turn_text(&working);
    assert!(delta.starts_with("RINGO TASK ASSIGNMENT\nKind: delta"), "{delta}");
    assert!(
        delta.contains("Survives the crash window."),
        "the undelivered change was lost:\n{delta}"
    );
}

#[test]
fn a_task_update_that_cannot_start_stays_pending_and_required_overflow_makes_no_provider_request() {
    let r = repo("task-pending");
    let claude = fake(&root(), "claude-task-pending", CLAUDE_TALKS);
    let state = root().join("task-pending-state");
    let mut s = Session::with_state_home(&r, &state, &state).unwrap();
    s.programs.insert(agent("claude"), claude.clone());
    let store = s.task_store().unwrap();
    let mut task = store.create("pending-create", "Preserve pending updates.").unwrap();
    task = store
        .update(
            &task.id,
            task.revision,
            "initial-constraint",
            TaskUpdate::AddConstraint("Keep auth.".into()),
        )
        .unwrap();
    s.select_task(&task.id).unwrap();
    said(&mut s, "claude", "begin");

    task = store
        .update(
            &task.id,
            task.revision,
            "pending-constraint",
            TaskUpdate::AddConstraint("Keep own work.".into()),
        )
        .unwrap();
    let broken = root().join("claude-task-broken");
    fs::write(&broken, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&broken, fs::Permissions::from_mode(0o644)).unwrap();
    s.programs.insert(agent("claude"), broken);
    assert!(s.launch_agent(agent("claude"), false, "must not be delivered").is_err());
    let _task = store
        .update(
            &task.id,
            task.revision,
            "pending-next",
            TaskUpdate::NextAction("Retry both pending fields.".into()),
        )
        .unwrap();
    s.programs.insert(agent("claude"), claude.clone());
    said(&mut s, "claude", "retry");
    let (delta, resumed) = claude_heard(&claude);
    assert!(
        resumed && delta.starts_with("RINGO TASK ASSIGNMENT\nKind: delta"),
        "{delta}"
    );
    assert!(
        delta.contains("Keep own work.") && delta.contains("Retry both pending fields."),
        "{delta}"
    );
    assert!(
        !delta.contains("Keep auth."),
        "the unchanged constraint was repeated: {delta}"
    );

    let huge = store.create("overflow-create", &"🌍".repeat(9_000)).unwrap();
    fs::write(r.join("huge-note.md"), "a readable artifact").unwrap();
    let huge = store
        .update(
            &huge.id,
            huge.revision,
            "huge-artifact",
            TaskUpdate::AddArtifact(ArtifactRef {
                reference: "huge-note.md".into(),
                identity: None,
            }),
        )
        .unwrap();
    s.select_task(&huge.id).unwrap();
    let missing = fake(&root(), "claude-overflow-runs", CLAUDE_TALKS);
    // Remove its observation files to prove that the required overflow returns before spawning this otherwise valid fake.
    let _ = fs::remove_file(format!("{}.stdin", missing.display()));
    let _ = fs::remove_file(format!("{}.argv", missing.display()));
    s.programs.insert(agent("claude"), missing.clone());
    let error = s
        .launch_agent(agent("claude"), false, "this cannot make a model call")
        .unwrap_err();
    assert!(
        error.contains("required task state needs") && error.contains("nothing was sent or truncated"),
        "{error}"
    );
    assert!(!PathBuf::from(format!("{}.stdin", missing.display())).exists());
    // A refused preparation publishes no evidence identity and no assignment, even though it could read the artifact.
    let evidence = ringo_cli::evidence::EvidenceStore::new(&state, &huge.repository).unwrap();
    assert!(
        evidence.registered(&huge).unwrap().is_empty(),
        "a refused preparation must not publish evidence"
    );
    // The staged bytes may exist, but even a caller that knows the staged ID gets no read through the gateway.
    let staged_id = evidence.stage_task(&huge).unwrap().pop().unwrap().evidence_id.unwrap();
    let gateway = ringo_cli::gateway::Gateway::new(&state, &huge.repository).unwrap();
    let response = gateway.dispatch(&serde_json::json!({
        "protocol": 1, "request_id": "staged", "op": "evidence_read",
        "params": { "task_id": huge.id, "evidence_id": staged_id }}));
    assert_eq!(response["ok"], serde_json::json!(false), "{response}");
    assert_eq!(
        response["error"]["code"],
        serde_json::json!("unknown_evidence"),
        "{response}"
    );
}

#[test]
fn a_read_only_batch_serves_the_same_evidence_across_agents_and_a_restart_without_a_model_call() {
    let r = repo("task-gateway");
    let (codex, claude) = (
        fake(&root(), "codex-task-gateway", &codex_ok()),
        fake(&root(), "claude-task-gateway", CLAUDE_TALKS),
    );
    let state = root().join("task-gateway-state");
    let open = || {
        let mut s = Session::with_state_home(&r, &state, &state).unwrap();
        s.programs.insert(agent("codex"), codex.clone());
        s.programs.insert(agent("claude"), claude.clone());
        s.codex_home = root().join("codex-home-gateway");
        s
    };
    let mut s = open();
    let store = s.task_store().unwrap();
    let mut task = store.create("gateway-create", "Share bounded evidence.").unwrap();
    fs::write(r.join("spec.md"), "the spec").unwrap();
    task = store
        .update(
            &task.id,
            task.revision,
            "gateway-artifact",
            TaskUpdate::AddArtifact(ArtifactRef {
                reference: "spec.md".into(),
                identity: None,
            }),
        )
        .unwrap();
    task = store
        .update(
            &task.id,
            task.revision,
            "gateway-constraint",
            TaskUpdate::AddConstraint("Never send a raw path.".into()),
        )
        .unwrap();
    s.select_task(&task.id).unwrap();
    let claude_job = said(&mut s, "claude", "read the spec first");
    task = store
        .attach(
            &task.id,
            task.revision,
            "gateway-attach",
            JobRef::from_job(s.job(claude_job).unwrap()).unwrap(),
        )
        .unwrap();
    said(&mut s, "codex", "take over");
    let handoff = turn_text(&codex);
    assert!(handoff.starts_with("RINGO TASK ASSIGNMENT\nKind: full"), "{handoff}");
    // Both the artifact and the attributed reply are named by opaque, task-scoped evidence IDs.
    let evidence = ringo_cli::evidence::EvidenceStore::new(&state, &task.repository).unwrap();
    let registered = evidence.registered(&task).unwrap();
    let spec = registered
        .iter()
        .find(|r| r.origin == ringo_cli::evidence::artifact_origin("spec.md"))
        .and_then(|r| r.evidence_id.clone())
        .expect("the artifact is registered");
    let reply = registered
        .iter()
        .find(|r| r.origin.starts_with("job:") && r.origin.ends_with(":reply.md"))
        .and_then(|r| r.evidence_id.clone())
        .expect("the attached reply is registered");
    assert!(
        handoff.contains(&spec) && handoff.contains(&reply),
        "the handoff names both ids:\n{handoff}"
    );

    let runs_before = fs::read_to_string(format!("{}.args", codex.display()))
        .unwrap_or_default()
        .lines()
        .count();
    // A host transport, not a model: one read-only batch over the CLI adapter.
    let discovery = tools(
        &state,
        &r,
        &serde_json::json!({
            "protocol": 1, "request_id": "discover", "op": "discover", "params": {},
        }),
    );
    assert_eq!(discovery["ok"], serde_json::json!(true), "{discovery}");
    let names: Vec<&str> = discovery["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "discover",
            "task_read",
            "evidence_read",
            "evidence_search",
            "batch_read"
        ]
    );
    assert!(
        handoff.contains("evidence_search"),
        "the assignment names the tool its agent can reach:\n{handoff}"
    );
    let batch = tools(
        &state,
        &r,
        &serde_json::json!({
            "protocol": 1, "request_id": "batch", "op": "batch_read", "params": { "steps": [
                { "tool": "task_read", "params": { "task_id": task.id } },
                { "tool": "evidence_read", "params": { "task_id": task.id, "evidence_id": spec } },
                { "tool": "evidence_read", "params": { "task_id": task.id, "evidence_id": reply, "max_bytes": 64 } },
                { "tool": "evidence_search", "params": { "task_id": task.id, "evidence_id": spec, "query": "spec" } },
            ] },
        }),
    );
    assert_eq!(batch["ok"], serde_json::json!(true), "{batch}");
    assert_eq!(batch["task_revision"], serde_json::json!(task.revision));
    assert_eq!(batch["result"]["complete"], serde_json::json!(true), "{batch}");
    let results = batch["result"]["results"].as_array().unwrap();
    assert_eq!(results.len(), 4);
    assert_eq!(results[0]["result"]["revision"], serde_json::json!(task.revision));
    assert_eq!(results[1]["result"]["content"], serde_json::json!("the spec"));
    assert_eq!(results[2]["result"]["content"], serde_json::json!("done"));
    assert_eq!(
        results[3]["result"]["matches"][0]["excerpt"],
        serde_json::json!("the spec")
    );
    assert_eq!(results[3]["result"]["matches"][0]["start"], serde_json::json!(4));
    // A structured refusal is a response, not a crash or a model call.
    let refusal = tools(
        &state,
        &r,
        &serde_json::json!({
            "protocol": 1, "request_id": "missing", "op": "task_read", "params": { "task_id": "t-000000000000000000000000" },
        }),
    );
    assert_eq!(refusal["ok"], serde_json::json!(false));
    assert_eq!(refusal["error"]["code"], serde_json::json!("unknown_task"));
    assert_eq!(
        fs::read_to_string(format!("{}.args", codex.display()))
            .unwrap_or_default()
            .lines()
            .count(),
        runs_before,
        "a read-only batch makes no model call"
    );

    // Restart the shell; a fresh gateway process still resolves the same task revision and evidence bytes.
    let kept = s.keep(None).unwrap();
    drop(s);
    let mut resumed = open();
    resumed.go_on(&kept).unwrap();
    assert_eq!(resumed.selected_task().unwrap().unwrap().id, task.id);
    let after = tools(
        &state,
        &r,
        &serde_json::json!({
            "protocol": 1, "request_id": "after-restart", "op": "evidence_read",
            "params": { "task_id": task.id, "evidence_id": spec, "task_revision": task.revision },
        }),
    );
    assert_eq!(after["ok"], serde_json::json!(true), "{after}");
    assert_eq!(after["result"]["content"], serde_json::json!("the spec"));
    assert_eq!(after["task_revision"], serde_json::json!(task.revision));
}

/// Run one gateway request through the `ringo tools` adapter: a separate process, no model, no mutation.
fn tools(state: &Path, repo: &Path, request: &serde_json::Value) -> serde_json::Value {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new(env!("CARGO_BIN_EXE_ringo"))
        .args([
            "tools",
            "--repo",
            repo.to_str().unwrap(),
            "--state",
            state.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("ringo tools starts");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(request.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "ringo tools failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("the adapter writes one JSON response")
}

#[test]
fn agents_share_one_conversation_and_a_long_one_starts_fresh_from_ringos_record() {
    let r = repo("handoff");
    let (codex, claude) = (
        fake(&root(), "codex-handoff", &codex_ok()),
        fake(&root(), "claude-handoff", CLAUDE_TALKS),
    );
    let mut s = session(&r, agent("claude"), &claude);
    s.programs.insert(agent("codex"), codex.clone());
    s.codex_home = root().join("codex-home-golden");
    said(&mut s, "claude", "fix it");
    assert_eq!(claude_heard(&claude), ("fix it".into(), false), "nothing to tell yet");
    // Codex's first turn hears the conversation so far, from Ringo's own record: no model call writes it.
    said(&mut s, "codex", "take it from here");
    let told = turn_text(&codex);
    assert!(
        told.starts_with("Ringo's record of this conversation so far, which you start fresh from"),
        "{told}"
    );
    assert!(
        told.contains("#1 · the owner to claude: fix it\nclaude: done\n"),
        "{told}"
    );
    assert!(told.ends_with("The owner's new message:\ntake it from here"), "{told}");
    // Claude goes on with its own conversation and hears only what happened since its last turn: the words, the
    // reply, the files and the change itself.
    said(&mut s, "claude", "and now");
    let (told, resumed) = claude_heard(&claude);
    assert!(
        resumed && told.starts_with("While you were away, other agents took turns"),
        "{told}"
    );
    assert!(
        told.contains("#2 · the owner to codex: take it from here\ncodex: all done\n") && !told.contains("#1 ·"),
        "{told}"
    );
    assert!(
        told.contains("changed: b.txt, c.bin, made.txt") && told.contains("+made"),
        "{told}"
    );
    let id = said(&mut s, "claude", "GROW");
    assert_eq!(
        claude_heard(&claude),
        ("GROW".into(), true),
        "nothing new since its own turn"
    );
    // Its window passed 64k: the next turn starts fresh from the record of the whole conversation.
    let id2 = said(&mut s, "claude", "then");
    let (told, resumed) = claude_heard(&claude);
    assert!(
        !resumed && told.starts_with("Ringo's record of this conversation so far, which you start fresh from"),
        "{told}"
    );
    assert!(
        ["#1 · ", "#2 · ", "#3 · ", &format!("#{id} · the owner to claude: GROW")]
            .iter()
            .all(|t| told.contains(t)),
        "{told}"
    );
    assert!(told.ends_with("The owner's new message:\nthen"));
    assert!(
        s.job(id2)
            .unwrap()
            .log
            .iter()
            .any(|l| l.starts_with("handoff: claude starts fresh"))
    );
    let whole = fs::read_to_string(s.job(id2).unwrap().dir.join("record.md")).unwrap();
    assert!(
        whole.contains("#2 · the owner to codex: take it from here") && whole.contains("+made"),
        "the record uncut"
    );
    said(&mut s, "claude", "after");
    assert_eq!(
        claude_heard(&claude),
        ("after".into(), true),
        "the new conversation goes on as any other"
    );
    // Past the threshold, but the record would not be half the window: claude resumes, still told what codex did.
    said(&mut s, "claude", "HUGE");
    s.handoff_at = 200; // past it, but the whole record is more than half of 305 tokens
    said(&mut s, "codex", "meanwhile");
    let id = said(&mut s, "claude", "and so");
    let (told, resumed) = claude_heard(&claude);
    assert!(
        resumed && told.starts_with("While you were away") && told.contains("the owner to codex: meanwhile"),
        "{told}"
    );
    assert!(
        s.job(id)
            .unwrap()
            .log
            .iter()
            .any(|l| l.starts_with("told claude what #"))
    );
    // /clear: a new conversation, which hears nothing of the old one.
    s.forget();
    said(&mut s, "codex", "new");
    assert_eq!(turn_text(&codex), "new");
}

#[test]
fn together_agents_work_side_by_side_and_each_hears_every_turn_it_missed() {
    // a slow turn edits again after its wait, once the quick one beside it has ended
    const LATE: &str = r#"case "$turn" in *SLOW*) sleep 1; echo late > late.txt
  echo "{\"method\":\"item/started\",\"params\":{\"threadId\":\"t-1\",\"item\":{\"type\":\"fileChange\",\"changes\":[{\"path\":\"$PWD/late.txt\"}]}}}" ;; esac"#;
    let r = repo("side");
    let codex = fake(
        &root(),
        "codex-side",
        &codex_script(&format!("{CODEX_EDITS}\n{LATE}"), &codex_done("all done", (10, 4, 2))),
    );
    let claude = fake(&root(), "claude-side", CLAUDE_TALKS);
    let mut s = session(&r, agent("claude"), &claude);
    s.programs.insert(agent("codex"), codex.clone());
    s.codex_home = root().join("codex-home-golden");
    let slow = s.launch_agent(agent("codex"), false, "SLOW").unwrap();
    assert!(
        s.launch_agent(agent("codex"), false, "again")
            .unwrap_err()
            .contains(&format!("#{slow}")),
        "each agent one turn at a time"
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    while s.job(slow).unwrap().touched.is_empty() {
        assert!(Instant::now() < deadline, "codex said no edit");
        s.pump();
        std::thread::sleep(Duration::from_millis(10));
    }
    // Claude starts while Codex works, in the same conversation: told what is still at work, and ends first.
    let quick = s.launch_agent(agent("claude"), false, "WRITE-O").unwrap();
    assert_eq!(wait(&mut s, quick), Status::Done);
    assert!(s.job(slow).unwrap().running(), "codex still works");
    let (told, resumed) = claude_heard(&claude);
    assert!(
        !resumed && told.starts_with("Still at work in this folder as you start"),
        "{told}"
    );
    assert!(
        told.contains(&format!("#{slow} codex, asked: \"SLOW\"; edited so far: made.txt\n")),
        "{told}"
    );
    assert!(told.ends_with("The owner's new message:\nWRITE-O"), "{told}");
    assert!(
        s.job(quick)
            .unwrap()
            .log
            .iter()
            .any(|l| l == "told claude which turns are still at work here")
    );
    assert_eq!(wait(&mut s, slow), Status::Done);
    // an agent with no conversation yet hears the whole change up to the turn that ended last, which is not the last
    // listed: Codex's late file came after Claude's quick turn ended
    let agy_owed = s.carry().into_iter().find(|(a, _)| a == "agy").unwrap().1;
    assert!(agy_owed.contains("+late") && agy_owed.contains("+o"), "{agy_owed}");
    // Codex goes on with its conversation and hears Claude's turn, which ended while it worked: its file is Claude's
    // own (Codex said it edited another and had run no command yet).
    said(&mut s, "codex", "next");
    let told = turn_text(&codex);
    assert!(
        told.starts_with("While you were away") && told.contains(&format!("#{quick} · the owner to claude: WRITE-O")),
        "{told}"
    );
    assert!(
        told.contains("changed: o.txt") && !told.contains(&format!("#{slow} ·")),
        "{told}"
    );
    // Claude hears both of Codex's turns: the one that ended after its own began, which a place in the lane would
    // miss, and the one since; never its own, and nothing twice.
    let now = said(&mut s, "claude", "and now");
    let (told, resumed) = claude_heard(&claude);
    assert!(
        resumed
            && told.contains(&format!("#{slow} · the owner to codex: SLOW"))
            && told.contains("the owner to codex: next"),
        "{told}"
    );
    assert!(
        !told.contains(&format!("#{quick} ·")) && !told.contains("Still at work"),
        "{told}"
    );
    said(&mut s, "claude", "again");
    assert_eq!(claude_heard(&claude), ("again".into(), true), "each turn told once");
    // /restart hands on the same: claude has heard every turn; codex has yet to hear claude's last two
    let carry = s.carry();
    assert!(!carry.iter().any(|(a, _)| a == "claude"), "{carry:?}");
    let codex_owed = &carry.iter().find(|(a, _)| a == "codex").unwrap().1;
    assert!(
        codex_owed.starts_with(&format!("#{now} · the owner to claude: and now"))
            && !codex_owed.contains(&format!("#{quick} ·")),
        "{codex_owed}"
    );
    // a turn started in /separate stays its agent's own after /together: it is not named to the others
    s.separate = true;
    let alone = s.launch_agent(agent("codex"), false, "SLOW alone").unwrap();
    s.separate = false;
    said(&mut s, "claude", "meanwhile");
    assert_eq!(
        claude_heard(&claude),
        ("meanwhile".into(), true),
        "nothing to tell, and no separate task named"
    );
    assert_eq!(wait(&mut s, alone), Status::Done);
}

#[test]
fn a_turn_that_cannot_start_leaves_its_handoff_for_the_next() {
    let r = repo("no-start");
    let (codex, claude) = (
        fake(&root(), "codex-no-start", &codex_ok()),
        fake(&root(), "claude-no-start", CLAUDE_TALKS),
    );
    let mut s = session(&r, agent("claude"), &claude);
    s.programs.insert(agent("codex"), codex.clone());
    s.codex_home = root().join("codex-home-golden");
    said(&mut s, "claude", "fix it");
    let theirs = said(&mut s, "codex", "take it from here");
    // Claude's program is there but cannot run: the turn does not start, so it was told nothing
    let broken = root().join("claude-not-executable");
    fs::write(&broken, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&broken, fs::Permissions::from_mode(0o644)).unwrap();
    s.programs.insert(agent("claude"), broken);
    assert!(s.launch_agent(agent("claude"), false, "and now").is_err());
    s.programs.insert(agent("claude"), claude.clone());
    said(&mut s, "claude", "and now");
    let (told, resumed) = claude_heard(&claude);
    assert!(
        resumed && told.contains(&format!("#{theirs} · the owner to codex: take it from here")),
        "{told}"
    );
}

#[test]
fn the_record_names_the_files_a_turn_edited_where_git_cannot_see_them() {
    // a folder with a git project inside it gets no /undo, so no snapshot says what a turn changed
    let dir = root().join("no-undo");
    fs::create_dir_all(dir.join("inner/.git")).unwrap();
    let state = root().join("no-undo-state");
    let (codex, claude) = (
        fake(&root(), "codex-no-undo", &codex_ok()),
        fake(&root(), "claude-no-undo", CLAUDE_TALKS),
    );
    let mut s = Session::with_state_home(&dir, &state, &root()).unwrap();
    assert!(!s.undoable());
    s.programs.insert(agent("claude"), claude.clone());
    s.programs.insert(agent("codex"), codex.clone());
    s.codex_home = root().join("codex-home-golden");
    said(&mut s, "claude", "WRITE-O");
    said(&mut s, "codex", "take it from here");
    let told = turn_text(&codex);
    assert!(
        told.contains("#1 · the owner to claude: WRITE-O\nclaude: done\n")
            && told.contains("\nedited (as it reported): o.txt\n")
            && !told.contains("changed:"),
        "{told}"
    );
}

#[test]
fn codex_suppresses_native_compaction_on_new_and_resumed_turns_unless_the_owner_set_it() {
    let r = repo("codex-compact");
    let codex = fake(&root(), "codex-compact", &codex_ok());
    let mut s = session(&r, agent("codex"), &codex);
    let home = root().join("codex-home-compact");
    fs::create_dir_all(&home).unwrap();
    s.codex_home = home.clone();
    let args = |s: &mut Session| {
        said(s, "codex", "go");
        fs::read_to_string(codex.with_extension("argv")).unwrap()
    };
    assert!(
        args(&mut s)
            .lines()
            .any(|l| l == "model_auto_compact_token_limit=1000000")
    );
    assert_eq!(threads(&codex).last().unwrap()["method"], "thread/start");
    assert!(
        args(&mut s)
            .lines()
            .any(|l| l == "model_auto_compact_token_limit=1000000")
    );
    assert_eq!(threads(&codex).last().unwrap()["method"], "thread/resume");
    // a window chosen with /compaction: Codex compacts at nine tenths of it, past Ringo's start at four fifths
    s.set_compaction(ringo_cli::context_policy::Compaction::Window(1_000_000));
    assert!(
        args(&mut s)
            .lines()
            .any(|l| l == "model_auto_compact_token_limit=900000")
    );
    s.set_compaction(ringo_cli::context_policy::Compaction::Adaptive);
    fs::write(
        home.join("config.toml"),
        "model = \"x\"\nmodel_auto_compact_token_limit = 350000\n",
    )
    .unwrap();
    assert!(
        !args(&mut s).contains("model_auto_compact_token_limit"),
        "the owner's own limit stands"
    );
}

#[test]
fn separate_agents_work_at_once_and_undo_keeps_their_work_apart() {
    let r = repo("separate");
    // The slow turn waits for the test to let it go (up to 30s), not for a fixed second a busy machine can outlast.
    let gate = root().join("separate-gate");
    let _ = fs::remove_file(&gate);
    let codex = fake(
        &root(),
        "codex-separate",
        &codex_script(
            &format!(
                "case \"$turn\" in *SLOW*) i=0; while [ ! -e '{}' ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done ;; esac\n{CODEX_EDITS}",
                gate.display()
            ),
            &codex_done("all done", (10, 4, 2)),
        ),
    );
    let claude = fake(&root(), "claude-separate", CLAUDE_TALKS);
    let mut s = session(&r, agent("claude"), &claude);
    s.programs.insert(agent("codex"), codex.clone());
    s.codex_home = root().join("codex-home-golden");
    s.separate = true;
    let slow = s.launch_agent(agent("codex"), false, "SLOW").unwrap();
    let other = s.launch_agent(agent("claude"), false, "WRITE-O").unwrap();
    assert!(
        s.launch_agent(agent("codex"), false, "again")
            .unwrap_err()
            .contains(&format!("#{slow}")),
        "each agent one turn at a time"
    );
    assert_eq!(wait(&mut s, other), Status::Done);
    assert!(
        s.job(slow).unwrap().running(),
        "claude finished while codex still works"
    );
    fs::write(&gate, "").unwrap();
    assert_eq!(
        claude_heard(&claude),
        ("WRITE-O".into(), false),
        "neither is told what the other does"
    );
    assert_eq!(wait(&mut s, slow), Status::Done);
    assert_eq!(turn_text(&codex), "SLOW");
    // Each keeps the files it said it edited; what neither said it edited (codex's b.txt and c.bin, written by a
    // command) stays out of /undo, said in its log.
    assert_eq!(s.job(other).unwrap().changed, ["o.txt"]);
    assert_eq!(s.job(slow).unwrap().changed, ["made.txt"]);
    assert!(
        s.job(slow)
            .unwrap()
            .log
            .iter()
            .any(|l| l == &format!("b.txt, c.bin, o.txt changed while #{other} worked here too, so /undo leaves them"))
    );
    assert!(s.undo().unwrap().contains(&format!("undid #{other}")));
    assert!(!r.join("o.txt").exists() && r.join("made.txt").exists());
    assert!(s.undo().unwrap().contains(&format!("undid #{slow}")));
    assert!(
        !r.join("made.txt").exists() && r.join("b.txt").exists(),
        "only its own file went back"
    );
    // A command the other turn ran could have written any file without saying so: the turn keeps none for /undo.
    fs::remove_file(&gate).unwrap();
    let slow = s.launch_agent(agent("codex"), false, "SLOW again").unwrap();
    let other = s.launch_agent(agent("claude"), false, "BASH").unwrap();
    assert_eq!(wait(&mut s, other), Status::Done);
    fs::write(&gate, "").unwrap();
    assert_eq!(wait(&mut s, slow), Status::Done);
    assert!(
        s.job(slow).unwrap().changed.is_empty(),
        "made.txt came back, but #{other} ran a command meanwhile"
    );
    assert!(
        s.job(slow)
            .unwrap()
            .log
            .iter()
            .any(|l| l == &format!("made.txt changed while #{other} ran commands here too, so /undo leaves it"))
    );
    // Back together, the next turn hears nothing of what the others did on their own.
    s.separate = false;
    said(&mut s, "codex", "together");
    assert_eq!(turn_text(&codex), "together");
}

#[test]
fn a_conversation_that_goes_on_after_a_restart_counts_only_what_each_turn_added() {
    let r = repo("usage-restart");
    // A resumed thread reports its usage so far, as the real Codex does: 12 after the first turn, 24 after the second.
    let events = format!(
        "case \"$thread\" in *thread/resume*)\n{}\n;; *)\n{}\n;; esac",
        codex_done("all done", (20, 8, 4)),
        codex_done("all done", (10, 4, 2))
    );
    let codex = fake(&root(), "codex-usage-restart", &codex_script("", &events));
    let open = || {
        let mut s = session(&r, agent("codex"), &codex);
        s.codex_home = root().join("codex-home-golden");
        s
    };
    let mut s = open();
    let first = said(&mut s, "codex", "what is a.txt?");
    assert_eq!(s.job(first).unwrap().tokens.total(), 12);
    let kept = s.keep(None).unwrap();
    drop(s); // a /restart, a quit or a crash: the next shell goes on from what was kept
    let mut next = open();
    next.go_on(&kept).unwrap();
    let second = said(&mut next, "codex", "and then?");
    assert_eq!(
        next.job(second).unwrap().tokens.total(),
        12,
        "the 12 counted before the restart are not counted again"
    );
    // a conversation that is no longer the agent's (a /clear, a fresh start) hands on no total
    next.forget();
    let cleared = next.keep(None).unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&fs::read(cleared).unwrap()).unwrap()["usage"],
        serde_json::json!([])
    );
}

/// An agy conversation kept by a shell from before agy's cache reads were counted in full (it took them as part of
/// the input, so its kept total holds no more of them than the input) goes on here counting only what each turn
/// added: the turn's model calls, summed. Taking the old total off the conversation's new one would count all of its
/// earlier cache reads in the first turn again.
#[test]
fn an_agy_conversation_kept_before_cache_reads_were_counted_counts_only_its_turn() {
    let r = repo("agy-old-total");
    const RECORD: &str = "for a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$0.argv\"\ncat > \"$0.stdin\"\n";
    let event = |usage: &str, result: &str| {
        format!(
            "echo '{{\"event\":\"init\",\"conversation_id\":\"c-1\",\"init\":{{\"cwd\":\"x\"}}}}'\n\
         echo '{{\"event\":\"step_update\",\"step_update\":{{\"conversation_id\":\"c-1\",\"step_index\":1,\"state\":\"DONE\",\"step_type\":\"agent_response\",\"usage\":{usage}}}}}'\n\
         echo '{{\"event\":\"result\",\"result\":{{\"status\":\"SUCCESS\",\"response\":\"done\",\"usage\":{result}}}}}'"
        )
    };
    // the first turn: one call, 5,000 cache reads on 100 input; the second, resumed: one call of its own, and the
    // conversation's total so far
    let first = event(
        r#"{"input_tokens":100,"cache_read_tokens":5000,"output_tokens":10}"#,
        r#"{"input_tokens":100,"cache_read_tokens":5000,"output_tokens":10}"#,
    );
    let second = event(
        r#"{"input_tokens":50,"cache_read_tokens":6000,"output_tokens":5}"#,
        r#"{"input_tokens":150,"cache_read_tokens":11000,"output_tokens":15}"#,
    );
    let script = format!("#!/bin/sh\n{RECORD}case \"$*\" in *--conversation*)\n{second}\n;; *)\n{first}\n;; esac\n");
    let agy = fake(&root(), "agy-old-total", &script);
    let mut s = session(&r, agent("agy"), &agy);
    let one = s.launch_agent(agent("agy"), false, "what is a.txt?").unwrap();
    assert_eq!(wait(&mut s, one), Status::Done);
    assert_eq!(s.job(one).unwrap().tokens.total(), 5_110);
    let kept = s.keep(None).unwrap();
    drop(s);
    // as the older shell kept it: the 5,000 cache reads cut to the 100 input, and taken out of it
    let mut file: serde_json::Value = serde_json::from_slice(&fs::read(&kept).unwrap()).unwrap();
    assert_eq!(file["usage"], serde_json::json!([["agy", "c-1", [100, 0, 5000, 10]]]));
    file["usage"] = serde_json::json!([["agy", "c-1", [0, 0, 100, 10]]]);
    fs::write(&kept, file.to_string()).unwrap();
    let mut next = session(&r, agent("agy"), &agy);
    next.go_on(&kept).unwrap();
    let two = next.launch_agent(agent("agy"), false, "and then?").unwrap();
    assert_eq!(wait(&mut next, two), Status::Done);
    assert_eq!(
        next.job(two).unwrap().tokens,
        Tokens {
            input: 50,
            cache_read: 6_000,
            cache_write: 0,
            output: 5
        },
        "the turn's own call, not the first turn's 4,900 cache reads again"
    );
    // the conversation's total kept from here on is its new one
    let file: serde_json::Value = serde_json::from_slice(&fs::read(next.keep(None).unwrap()).unwrap()).unwrap();
    assert_eq!(file["usage"], serde_json::json!([["agy", "c-1", [150, 0, 11000, 15]]]));
}

#[test]
fn a_turn_that_cannot_start_after_a_restart_is_still_told_the_turns_before_it() {
    let r = repo("no-start-restart");
    let (codex, claude) = (
        fake(&root(), "codex-no-start-restart", &codex_ok()),
        fake(&root(), "claude-no-start-restart", CLAUDE_TALKS),
    );
    let open = || {
        let mut s = session(&r, agent("claude"), &claude);
        s.programs.insert(agent("codex"), codex.clone());
        s.codex_home = root().join("codex-home-golden");
        s
    };
    let mut s = open();
    said(&mut s, "claude", "fix it");
    said(&mut s, "codex", "take it from here");
    let kept = s.keep(None).unwrap();
    drop(s);
    let mut next = open();
    next.go_on(&kept).unwrap();
    // Claude's program is there but cannot run: the turn does not start, so it was told nothing
    let broken = root().join("claude-not-executable-restart");
    fs::write(&broken, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&broken, fs::Permissions::from_mode(0o644)).unwrap();
    next.programs.insert(agent("claude"), broken);
    assert!(next.launch_agent(agent("claude"), false, "and now").is_err());
    next.programs.insert(agent("claude"), claude.clone());
    said(&mut next, "claude", "and now");
    let (told, resumed) = claude_heard(&claude);
    assert!(
        resumed && told.contains("#2 · the owner to codex: take it from here"),
        "{told}"
    );
}

#[test]
fn what_a_restart_carries_for_an_agent_stays_bounded() {
    let r = repo("carry-cap");
    let (codex, claude) = (
        fake(&root(), "codex-carry-cap", &codex_ok()),
        fake(&root(), "claude-carry-cap", CLAUDE_TALKS),
    );
    let mut s = session(&r, agent("claude"), &claude);
    s.programs.insert(agent("codex"), codex);
    s.codex_home = root().join("codex-home-golden");
    // Claude has a conversation and was away for several restarts: what it is owed came to 150,000 characters
    let old: String = (0..2_500)
        .map(|n| format!("#{n} · the owner to codex: {}\n", "x".repeat(40)))
        .collect();
    assert!(old.len() > 150_000);
    s.resume(&[("claude".into(), "s-1".into())], &[("claude".into(), old)], &[]);
    let latest = said(&mut s, "codex", "take it from here");
    let carried = s.carry().into_iter().find(|(name, _)| name == "claude").unwrap().1;
    assert!(
        carried.len() <= 60_100,
        "the sum had no limit: {} characters",
        carried.len()
    );
    assert!(
        carried.starts_with("(the earliest turns before the restart are cut)\n"),
        "{}",
        &carried[..80]
    );
    assert!(
        carried.contains("#2499 · the owner to codex") && !carried.contains("#0 · the owner to codex"),
        "the newest stay"
    );
    assert!(
        carried.contains(&format!("#{latest} · the owner to codex: take it from here")),
        "and the turn since"
    );
}

#[test]
fn a_turn_that_dies_while_starting_leaves_its_handoff_for_the_next() {
    let r = repo("dies-starting");
    let (codex, claude) = (
        fake(&root(), "codex-dies-starting", &codex_ok()),
        fake(&root(), "claude-dies-starting", CLAUDE_TALKS),
    );
    let mut s = session(&r, agent("claude"), &claude);
    s.programs.insert(agent("codex"), codex.clone());
    s.codex_home = root().join("codex-home-golden");
    said(&mut s, "claude", "fix it");
    let theirs = said(&mut s, "codex", "take it from here");
    // Claude's program starts and dies before it reads a word: the turn was told nothing, though it did start
    let dies = fake(
        &root(),
        "claude-dies",
        "#!/bin/sh\nhead -n 1 >/dev/null\necho 'cannot reach the login service' >&2\nexit 1\n",
    );
    s.programs.insert(agent("claude"), dies);
    let failed = s.launch_agent(agent("claude"), false, "and now").unwrap();
    assert!(matches!(wait(&mut s, failed), Status::Failed(_)));
    assert!(
        s.job(failed)
            .unwrap()
            .log
            .iter()
            .any(|l| l.contains("failed before it read its message")),
        "{:?}",
        s.job(failed).unwrap().log
    );
    s.programs.insert(agent("claude"), claude.clone());
    said(&mut s, "claude", "and now");
    let (told, resumed) = claude_heard(&claude);
    assert!(
        resumed && told.contains(&format!("#{theirs} · the owner to codex: take it from here")),
        "{told}"
    );
    // told once: a turn that did read its message keeps what it was told
    said(&mut s, "claude", "again");
    assert_eq!(claude_heard(&claude), ("again".into(), true));
}

#[test]
fn a_crashed_agent_says_why_instead_of_no_result_event() {
    let r = repo("crash-says-why");
    // a Node-style crash: the error first, its frames under it, the runtime's version last
    let crash = fake(
        &root(),
        "claude-says-why-crash",
        "#!/bin/sh\nhead -n 1 >/dev/null\nprintf 'Error: connect ECONNREFUSED 127.0.0.1:443\\n    at TCPConnectWrap.afterConnect (node:net:1555:16)\\n\\nNode.js v22.1.0\\n' >&2\nexit 1\n",
    );
    // warm (a read-only turn) and one-shot (a turn that writes) processes alike
    for write in [false, true] {
        let mut s = session(&r, agent("claude"), &crash);
        let id = s.launch_agent(agent("claude"), write, "go").unwrap();
        assert_eq!(
            wait(&mut s, id),
            Status::Failed("exit 1: Error: connect ECONNREFUSED 127.0.0.1:443".into()),
            "write {write}"
        );
    }
    // a warm process that closes its output and lingers is stopped by Ringo: that kill is not the turn's cause
    let lingers = fake(
        &root(),
        "claude-says-why-lingers",
        "#!/bin/sh\nhead -n 1 >/dev/null\nexec 1>&-\necho 'still here' >&2\nsleep 6\n",
    );
    let mut s = session(&r, agent("claude"), &lingers);
    let id = s.launch_agent(agent("claude"), false, "go").unwrap();
    assert_eq!(wait(&mut s, id), Status::Failed("no result event".into()));
    // one that closes its output and fails only once Ringo closes its input: that exit is Ringo's doing too
    let waits = fake(
        &root(),
        "claude-says-why-waits",
        "#!/bin/sh\nhead -n 1 >/dev/null\nexec 1>&-\ncat >/dev/null\necho 'Error: input closed' >&2\nexit 1\n",
    );
    let mut s = session(&r, agent("claude"), &waits);
    let id = s.launch_agent(agent("claude"), false, "go").unwrap();
    assert_eq!(wait(&mut s, id), Status::Failed("no result event".into()));
    // a process that ends cleanly having said nothing still names the gap in its stream
    let quiet = fake(
        &root(),
        "claude-says-why-quiet",
        "#!/bin/sh\nhead -n 1 >/dev/null\nexit 0\n",
    );
    let mut s = session(&r, agent("claude"), &quiet);
    let id = s.launch_agent(agent("claude"), false, "go").unwrap();
    assert_eq!(wait(&mut s, id), Status::Failed("no result event".into()));
}

#[test]
fn a_manual_claude_compaction_without_init_or_assignment_still_refreshes_its_thread() {
    let r = repo("manual-compact-no-init");
    // grows past the handoff size on GROW; /compact answers with the boundary Claude Code sends and no words
    let claude = fake(
        &root(),
        "claude-manual-no-init",
        r#"#!/bin/sh
for a in "$@"; do printf '%s\n' "$a"; done > "$0.argv"
head -n 1 > "$0.stdin"
case "$(cat "$0.stdin")" in
  *'/compact"}}') echo '{"type":"system","subtype":"compact_boundary","compact_metadata":{"trigger":"manual","pre_tokens":70005}}'
    echo '{"type":"result","subtype":"success","is_error":false,"result":""}'; exit 0 ;;
  *'GROW"}}') big=70000 ;; *) big=10 ;; esac
echo '{"type":"system","subtype":"init","session_id":"s-1","apiKeySource":"none"}'
echo '{"type":"assistant","message":{"id":"m1","content":[],"usage":{"input_tokens":'$big',"output_tokens":5}},"parent_tool_use_id":null}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"done"}'
"#,
    );
    let mut s = session(&r, agent("claude"), &claude);
    s.context_mode = ringo_cli::context_policy::Mode::Static;
    let store = s.task_store().unwrap();
    let task = store
        .create("manual-compact-task", "Keep this objective exact.")
        .unwrap();
    s.select_task(&task.id).unwrap();
    said(&mut s, "claude", "begin");
    assert!(claude_heard(&claude).0.starts_with("RINGO TASK ASSIGNMENT\nKind: full"));
    s.selected_task = None;
    let compact = said(&mut s, "claude", "/compact");
    assert_eq!(s.job(compact).unwrap().compactions, 1);
    assert_eq!(claude_heard(&claude).0, "/compact", "the provider control is exact");
    s.select_task(&task.id).unwrap();
    said(&mut s, "claude", "continue");
    let (text, resumed) = claude_heard(&claude);
    assert!(
        resumed && text.starts_with("RINGO TASK ASSIGNMENT\nKind: full"),
        "{text}"
    );
    assert!(text.contains("Keep this objective exact."));
}

#[test]
fn a_compacted_conversation_goes_on_instead_of_starting_fresh() {
    let r = repo("compacted");
    // grows past the handoff size on GROW; /compact answers with the boundary Claude Code sends and no words
    let claude = fake(
        &root(),
        "claude-compacted",
        r#"#!/bin/sh
for a in "$@"; do printf '%s\n' "$a"; done > "$0.argv"
head -n 1 > "$0.stdin"
echo '{"type":"system","subtype":"init","session_id":"s-1","apiKeySource":"none"}'
case "$(cat "$0.stdin")" in
  *'/compact"}}') echo '{"type":"system","subtype":"compact_boundary","compact_metadata":{"trigger":"manual","pre_tokens":70005}}'
    echo '{"type":"result","subtype":"success","is_error":false,"result":""}'; exit 0 ;;
  *'GROW"}}') big=170000 ;; *) big=10 ;; esac
echo '{"type":"assistant","message":{"id":"m1","content":[],"usage":{"input_tokens":'$big',"output_tokens":5}},"parent_tool_use_id":null}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"done"}'
"#,
    );
    let mut s = session(&r, agent("claude"), &claude);
    said(&mut s, "claude", "GROW");
    said(&mut s, "claude", "/compact");
    said(&mut s, "claude", "and now");
    // before, the size from before the compaction stood, so this turn started fresh and the compaction was thrown away
    assert_eq!(
        claude_heard(&claude),
        ("and now".into(), true),
        "the compacted conversation goes on"
    );
    // a conversation still past the size after a turn starts fresh, as ever
    said(&mut s, "claude", "GROW");
    said(&mut s, "claude", "next");
    let (told, resumed) = claude_heard(&claude);
    assert!(
        !resumed && told.starts_with("Ringo's record of this conversation so far"),
        "{told}"
    );
}

#[test]
fn codex_keeps_its_compacted_summary_when_no_later_call_reports_context() {
    let r = repo("codex-compacted");
    let events = r#"
echo '{"method":"thread/tokenUsage/updated","params":{"tokenUsage":{"total":{"inputTokens":70000,"cachedInputTokens":60000,"outputTokens":5},"last":{"inputTokens":70000,"outputTokens":5}}}}'
echo '{"method":"item/completed","params":{"item":{"type":"contextCompaction"}}}'
echo '{"method":"item/completed","params":{"item":{"type":"agentMessage","text":"done"}}}'
echo '{"method":"turn/completed","params":{"turn":{"status":"completed"}}}'
"#;
    let codex = fake(&root(), "codex-compacted", &codex_script("", events));
    let mut s = session(&r, agent("codex"), &codex);
    said(&mut s, "codex", "go");
    assert_eq!(
        s.job(1).unwrap().tokens,
        Tokens {
            input: 10_000,
            cache_read: 60_000,
            cache_write: 0,
            output: 5
        }
    );
    said(&mut s, "codex", "continue");
    assert_eq!(threads(&codex).last().unwrap()["method"], "thread/resume");
    assert_eq!(
        turn_text(&codex),
        "continue",
        "the old pre-compaction size must not discard the native summary"
    );
}

fn usage_rows(state: &Path) -> Vec<serde_json::Value> {
    fs::read_to_string(state.join("usage.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn the_usage_record_says_what_its_counts_are_of_and_keeps_a_turn_that_reported_none() {
    let r = repo("usage-rows");
    let state = root().join("usage-rows-state");
    let _ = fs::remove_dir_all(&state);
    let counted = fake(
        &root(),
        "claude-usage-rows",
        "#!/bin/sh\nhead -n 1 >/dev/null\n\
        echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-u\",\"apiKeySource\":\"none\",\"model\":\"claude-test-1\"}'\n\
        echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\",\"model_usage_since_last_result\":{\"claude-test-1\":{\"inputTokens\":5,\"outputTokens\":6}}}'\n",
    );
    // a turn that ends well and reports no count anywhere
    let silent = fake(
        &root(),
        "claude-usage-silent",
        "#!/bin/sh\nhead -n 1 >/dev/null\n\
        echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-u\",\"apiKeySource\":\"none\"}'\n\
        echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\"}'\n",
    );
    let mut s = Session::with_state(&r, &state).unwrap();
    s.programs.insert(agent("claude"), counted);
    s.tier = ringo_cli::Tier::Deep;
    let first = said(&mut s, "claude", "work");
    s.tier = ringo_cli::Tier::Standard;
    s.programs.insert(agent("claude"), silent);
    let second = said(&mut s, "claude", "more");
    let rows = usage_rows(&state);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(
        (
            rows[0]["agent"].as_str(),
            rows[0]["tier"].as_str(),
            rows[0]["model"].as_str()
        ),
        (Some("claude"), Some("deep"), Some("claude-test-1"))
    );
    assert_eq!(
        (rows[0]["input"].as_u64(), rows[0]["output"].as_u64()),
        (Some(5), Some(6))
    );
    assert_eq!(rows[0]["job"].as_str(), s.job(first).unwrap().dir.to_str());
    assert!(rows[0].get("unknown").is_none());
    // unknown is not zero: the row is there, says so, and holds no counts
    assert_eq!(
        (rows[1]["unknown"].as_bool(), rows[1]["tier"].as_str()),
        (Some(true), Some("standard"))
    );
    assert!(
        rows[1].get("input").is_none() && rows[1].get("model").is_none(),
        "{}",
        rows[1]
    );
    assert_eq!(rows[1]["job"].as_str(), s.job(second).unwrap().dir.to_str());
    assert_eq!(
        s.used_since(86_400).0.get("claude").map(|t| t.total()),
        Some(11),
        "/usage sums what was counted"
    );
}

/// How a run of `observed_scenario` treats the decision ledger.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Ledger {
    On,
    Off,
    Denied,
}

/// Offline: fake agents through the real session, no model and no measure of quality. New, resumed, fresh, compacted
/// and restarted turns with a task selected. Returns what each turn was sent and did, with this run's own paths and
/// ids named alike, then the usage rows less what differs by run, then every decision as the ledger joins it.
fn observed_scenario(
    r: &Path,
    ledger: Ledger,
) -> (
    Vec<String>,
    Vec<serde_json::Value>,
    Vec<ringo_cli::decision_ledger::Joined>,
) {
    let name = format!("observed-{ledger:?}");
    // a run that resumes nothing is a conversation of its own: s-1, then s-2; a version probe is no run
    let talks = CLAUDE_TALKS
        .replace("#!/bin/sh\n", "#!/bin/sh\n[ \"$1\" = --version ] && exit 0\n")
        .replace(
            "head -n 1",
            "echo run >> \"$0.runs\"\nn=$(cat \"$0.news\" 2>/dev/null || echo 0)\n\
        grep -q -x -e --resume \"$0.argv\" || { n=$((n+1)); echo $n > \"$0.news\"; }\nhead -n 1",
        )
        .replace("\"session_id\":\"s-1\"", "\"session_id\":\"s-'$n'\"");
    let claude = fake(&root(), &format!("claude-{name}"), &talks);
    let codex = fake(&root(), &format!("codex-{name}"), &codex_compacting());
    let state = root().join(format!("{name}-state"));
    let open = || {
        let mut s = Session::with_state_home(r, &state, &state).unwrap();
        s.programs.insert(agent("claude"), claude.clone());
        s.programs.insert(agent("codex"), codex.clone());
        s.codex_home = root().join("codex-home-observed");
        s.context_mode = ringo_cli::context_policy::Mode::Static;
        s.observe_decisions = ledger != Ledger::Off;
        s
    };
    let mut s = open();
    let store = s.task_store().unwrap();
    let mut task = store.create("observed-create", "Observe without touching").unwrap();
    task = store
        .update(
            &task.id,
            task.revision,
            "observed-c1",
            TaskUpdate::AddConstraint("Never drop rollback.".into()),
        )
        .unwrap();
    s.select_task(&task.id).unwrap();
    let (mut trace, mut decisions) = (Vec::new(), Vec::new());
    let turns = [
        ("claude", "begin"),
        ("claude", "owner words GROW"),
        ("claude", "next"),
        ("claude", "after"),
        ("codex", "start"),
        ("codex", "work COMPACT"),
        ("restart", ""),
        ("codex", "go on"),
        ("codex", "unchanged"),
        ("claude", "go on"),
    ];
    for (who, text) in turns {
        if who == "restart" {
            let kept = s.keep(None).unwrap();
            drop(s);
            s = open();
            s.go_on(&kept).unwrap();
            continue;
        }
        if text == "owner words GROW" {
            task = store
                .update(
                    &task.id,
                    task.revision,
                    "observed-c2",
                    TaskUpdate::AddConstraint("Keep the API stable.".into()),
                )
                .unwrap();
        }
        if text.ends_with("COMPACT") {
            fs::write(format!("{}.after", codex.display()), CODEX_COMPACTED).unwrap();
        }
        if ledger == Ledger::Denied {
            // where the ledger's file would be is a directory: it can be neither opened nor written
            fs::create_dir_all(
                s.dir
                    .join("jobs")
                    .join((s.jobs.len() + 1).to_string())
                    .join("decisions.jsonl"),
            )
            .unwrap();
        }
        let id = said(&mut s, who, text);
        let job = s.job(id).unwrap();
        let (sent, resumed) = if who == "claude" {
            claude_heard(&claude)
        } else {
            (
                turn_text(&codex),
                threads(&codex).last().unwrap()["method"] == "thread/resume",
            )
        };
        trace.push(
            format!(
                "{who} {text} resumed={resumed} status={:?} reply={} tokens={:?} compactions={} cursors={}\n{sent}",
                job.status,
                job.reply(),
                job.tokens,
                job.compactions,
                cursor_files(&state, &task.id).len()
            )
            .replace(&s.dir.display().to_string(), "SHELL")
            .replace(&task.id, "TASK"),
        );
        let found = ringo_cli::decision_ledger::read(&job.dir);
        for d in &found {
            let row = usage_rows(&state)
                .into_iter()
                .find(|u| u["job"].as_str() == job.dir.to_str())
                .unwrap();
            assert_eq!(
                row["decision_id"], d.planned["decision_id"],
                "the usage row joins its own decision"
            );
            let end = d.end.as_ref().expect("the turn ended");
            assert_eq!(end["decision_id"], d.planned["decision_id"]);
            assert_eq!(
                end["task"],
                serde_json::json!({"id": task.id, "revision": task.revision})
            );
            let raw = fs::read_to_string(job.dir.join("decisions.jsonl")).unwrap();
            for private in [
                "owner words",
                "Never drop",
                "Observe without",
                "\"s-1\"",
                "\"s-2\"",
                "\"t-1\"",
                r.to_str().unwrap(),
            ] {
                assert!(!raw.contains(private), "{private}: {raw}");
            }
        }
        decisions.extend(found);
    }
    for (program, file, calls) in [(&claude, "runs", 5), (&codex, "args", 4)] {
        let runs = fs::read_to_string(format!("{}.{file}", program.display()))
            .unwrap()
            .lines()
            .count();
        assert_eq!(runs, calls, "one program run a turn");
    }
    let rows = usage_rows(&state)
        .into_iter()
        .map(|mut u| {
            let o = u.as_object_mut().unwrap();
            for key in ["at", "job", "ttft_ms", "host_slept_s"] {
                o.remove(key);
            }
            u
        })
        .collect();
    (trace, rows, decisions)
}

#[test]
fn observing_decisions_changes_nothing_a_turn_sends_or_does_and_joins_its_usage() {
    let r = repo("observed");
    let (trace, rows, decisions) = observed_scenario(&r, Ledger::On);
    let (off_trace, off_rows, off_decisions) = observed_scenario(&r, Ledger::Off);
    let (denied_trace, denied_rows, denied_decisions) = observed_scenario(&r, Ledger::Denied);
    assert_eq!(
        trace, off_trace,
        "unobserved: the same prompts, resumes, acknowledgements, replies and counts"
    );
    assert_eq!(
        trace, denied_trace,
        "a ledger that cannot be written changes nothing either"
    );
    let joinless = |rows: Vec<serde_json::Value>| {
        rows.into_iter()
            .map(|mut u| {
                u.as_object_mut().unwrap().remove("decision_id");
                u
            })
            .collect::<Vec<_>>()
    };
    assert!(off_rows.iter().all(|u| u.get("decision_id").is_none()));
    assert_eq!(
        rows.iter().filter(|u| u.get("decision_id").is_some()).count(),
        7,
        "nine turns, two of them new conversations"
    );
    assert_eq!(joinless(rows.clone()), joinless(off_rows.clone()));
    assert_eq!(joinless(denied_rows), joinless(off_rows));
    assert!(off_decisions.is_empty() && denied_decisions.is_empty());
    // the scenario did what it names
    assert!(
        trace[1].contains("Kind: delta") && trace[1].contains("Keep the API stable."),
        "{}",
        trace[1]
    );
    assert!(
        trace[2].contains("resumed=false")
            && trace[2].contains("Kind: full")
            && trace[2].contains("Never drop rollback."),
        "{}",
        trace[2]
    );
    assert!(trace[5].contains("compactions=1"), "{}", trace[5]);
    assert!(
        trace[6].contains("resumed=true") && trace[6].contains("Kind: full"),
        "the compaction's refresh: {}",
        trace[6]
    );
    assert!(!trace[7].contains("RINGO TASK ASSIGNMENT"), "{}", trace[7]);
    let selected: Vec<&str> = decisions
        .iter()
        .map(|d| d.planned["selected"].as_str().unwrap())
        .collect();
    assert_eq!(
        selected,
        ["resume", "fresh", "resume", "resume", "resume", "resume", "resume"]
    );
    for d in &decisions {
        let end = d.end.as_ref().unwrap();
        assert_eq!(
            (end["outcome"].as_str(), end["requested"].as_str()),
            (Some("done"), d.planned["selected"].as_str())
        );
        assert_eq!(
            (end["delivered"].as_bool(), &end["observed"]),
            (Some(true), &d.planned["selected"])
        );
        assert_eq!(d.planned["policy_revision"], ringo_cli::context_policy::REVISION);
        assert_eq!(
            d.planned["repo_scope"], decisions[0].planned["repo_scope"],
            "one repository, one scope"
        );
        assert_eq!(
            (d.planned["mode"].as_str(), d.planned["control"].as_str()),
            (Some("static"), Some("static"))
        );
        assert!(end.get("quality").is_none() && end.get("success").is_none());
    }
    assert_eq!(decisions[1].planned["signals"]["context_fill"].as_u64(), Some(170_005));
    // the record alone: less than the usage row's count, which includes the text around it
    let fresh = rows
        .iter()
        .find(|u| u["decision_id"] == decisions[1].planned["decision_id"])
        .unwrap();
    assert!(
        decisions[1].planned["record_inline_bytes"]
            .as_u64()
            .is_some_and(|n| n > 0 && n < fresh["record_inline_bytes"].as_u64().unwrap())
    );
    assert!(decisions[0].planned["record_inline_bytes"].is_null());
    assert_eq!(decisions[3].end.as_ref().unwrap()["native_compactions"], 1);
}

#[test]
fn a_decisions_end_says_how_the_process_ended_and_claims_nothing_more() {
    let r = repo("decision-ends");
    let state = root().join("decision-ends-state");
    let claude = fake(&root(), "claude-decision-ends", CLAUDE_TALKS);
    let mut s = Session::with_state_home(&r, &state, &state).unwrap();
    s.context_mode = ringo_cli::context_policy::Mode::Static;
    s.programs.insert(agent("claude"), claude.clone());
    let only = |s: &Session, id: usize| {
        let mut found = ringo_cli::decision_ledger::read(&s.job(id).unwrap().dir);
        assert_eq!(found.len(), 1);
        found.remove(0)
    };
    let none = |s: &Session, id: usize| assert!(!s.job(id).unwrap().dir.join("decisions.jsonl").exists());
    let row = |s: &Session, id: usize| {
        usage_rows(&state)
            .into_iter()
            .find(|u| u["job"].as_str() == s.job(id).unwrap().dir.to_str())
    };
    // nothing to resume, a manual compaction, an edits job of its own: no decision
    let first = said(&mut s, "claude", "begin");
    none(&s, first);
    let compact = said(&mut s, "claude", "/compact");
    none(&s, compact);
    let write = s.launch_agent(agent("claude"), true, "edit").unwrap();
    wait(&mut s, write);
    none(&s, write);
    // a program that cannot start
    let broken = root().join("claude-decision-ends-broken");
    fs::write(&broken, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&broken, fs::Permissions::from_mode(0o644)).unwrap();
    s.programs.insert(agent("claude"), broken);
    assert!(s.launch_agent(agent("claude"), false, "one").is_err());
    let failed = s.jobs.last().unwrap().id;
    let d = only(&s, failed);
    let end = d.end.unwrap();
    assert_eq!(
        (
            end["outcome"].as_str(),
            end["process"].as_str(),
            end["requested"].as_str()
        ),
        (Some("never_dispatched"), Some("failed"), Some("resume"))
    );
    assert_eq!(
        (
            end["usage"]["row"].as_str(),
            end["usage"]["counts"].as_str(),
            end["conversation"].as_str()
        ),
        (Some("none"), Some("unknown"), Some("unknown"))
    );
    assert!(end["delivered"] == false && end["observed"].is_null());
    assert!(row(&s, failed).is_none());
    // a process that dies: it started, and that is all that is known
    s.programs.insert(
        agent("claude"),
        fake(
            &root(),
            "claude-decision-dies",
            "#!/bin/sh\nhead -n 1 >/dev/null\nexit 1\n",
        ),
    );
    let died = s.launch_agent(agent("claude"), false, "one").unwrap();
    assert!(matches!(wait(&mut s, died), Status::Failed(_)));
    let retry = only(&s, died);
    assert_ne!(
        retry.planned["decision_id"], d.planned["decision_id"],
        "a retry is its own attempt"
    );
    let end = retry.end.unwrap();
    assert!(
        end["outcome"] == "failed" && end["delivered"] == false && end["observed"].is_null(),
        "{end}"
    );
    // planned before dispatch, incomplete until it ends; then stopped, with no count
    s.programs.insert(
        agent("claude"),
        fake(
            &root(),
            "claude-decision-sleeps",
            "#!/bin/sh\nhead -n 1 >/dev/null\nexec sleep 30\n",
        ),
    );
    let stopped = s.launch_agent(agent("claude"), false, "two").unwrap();
    assert_eq!(only(&s, stopped).end, None);
    s.kill(stopped).unwrap();
    assert_eq!(wait(&mut s, stopped), Status::Cancelled);
    let end = only(&s, stopped).end.unwrap();
    assert_eq!(
        (
            end["outcome"].as_str(),
            end["usage"]["row"].as_str(),
            end["usage"]["counts"].as_str()
        ),
        (Some("cancelled"), Some("none"), Some("unknown"))
    );
    assert!(end["delivered"] == false && end["observed"].is_null(), "{end}");
    // ends well and reports no count: done is the process's word, the usage unknown, never zero
    s.programs.insert(agent("claude"), fake(&root(), "claude-decision-silent", "#!/bin/sh\nhead -n 1 >/dev/null\n\
        echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-2\",\"apiKeySource\":\"none\",\"model\":\"claude-test-1\"}'\n\
        echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\"}'\n"));
    let silent = said(&mut s, "claude", "three");
    let d = only(&s, silent);
    let end = d.end.unwrap();
    assert_eq!(
        (
            end["outcome"].as_str(),
            end["usage"]["row"].as_str(),
            end["usage"]["counts"].as_str(),
            end["model"].as_str()
        ),
        (Some("done"), Some("written"), Some("unknown"), Some("claude-test-1"))
    );
    assert_eq!(
        end["conversation"], "different",
        "the provider named another conversation than the one to resume"
    );
    // no step, reply text or count came before its end, so even a turn that ends well has no evidence of delivery
    assert_eq!(
        (
            end["requested"].as_str(),
            end["delivered"].as_bool(),
            end["observed"].as_str()
        ),
        (Some("resume"), Some(false), None),
        "what was asked and what was seen stay apart"
    );
    assert!(end["task"].is_null());
    let usage = row(&s, silent).unwrap();
    assert_eq!(
        (usage["unknown"].as_bool(), &usage["decision_id"]),
        (Some(true), &d.planned["decision_id"])
    );
}

#[test]
fn a_pinned_handoff_decision_is_not_recorded_as_a_cost_model_proposal() {
    let r = repo("decision-pinned");
    let state = root().join("decision-pinned-state");
    let codex = fake(&root(), "codex-decision-pinned", &codex_ok());
    let mut s = Session::with_state_home(&r, &state, &state).unwrap();
    s.programs.insert(agent("codex"), codex);
    s.codex_home = root().join("codex-home-decision-pinned");
    s.set_turn_policy(
        ringo_cli::turn_policy::TurnPolicy::from_json(&serde_json::json!({"handoff_at": 64_000})).unwrap(),
    );
    s.context_mode = ringo_cli::context_policy::Mode::Adaptive;
    s.resume(
        &[("codex".into(), "seed-thread".into())],
        &[],
        &[("codex".into(), 90_000, "Keep the public API stable.".into())],
    );
    let id = said(&mut s, "codex", "inspect and verify the complete implementation");
    let rows = ringo_cli::decision_ledger::read(&s.job(id).unwrap().dir);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].planned["control"], "pinned");
    assert_eq!(rows[0].planned["selected"], "fresh");
    assert!(rows[0].planned["proposal"].is_null());
    assert_eq!(rows[0].end.as_ref().unwrap()["requested"], "fresh");
}

#[test]
fn a_decision_is_delivered_by_provider_activity_not_by_a_created_thread() {
    let r = repo("decision-delivery");
    let state = root().join("decision-delivery-state");
    let codex = fake(&root(), "codex-decision-delivery", &codex_compacting());
    let mut s = Session::with_state_home(&r, &state, &state).unwrap();
    s.programs.insert(agent("codex"), codex.clone());
    s.codex_home = root().join("codex-home-decision-delivery");
    s.context_mode = ringo_cli::context_policy::Mode::Static;
    said(&mut s, "codex", "begin");
    // Creating or compacting the thread before failure does not prove delivery of this request.
    for compacted in [false, true] {
        if compacted {
            fs::write(format!("{}.before", codex.display()), CODEX_COMPACTED).unwrap();
        }
        fs::write(format!("{}.fail", codex.display()), "").unwrap();
        let id = s.launch_agent(agent("codex"), false, "work on the parser").unwrap();
        assert!(matches!(wait(&mut s, id), Status::Failed(_)));
        let found = ringo_cli::decision_ledger::read(&s.job(id).unwrap().dir);
        let end = found[0].end.as_ref().unwrap();
        assert_eq!(
            (
                end["outcome"].as_str(),
                end["requested"].as_str(),
                end["conversation"].as_str()
            ),
            (Some("failed"), Some("resume"), Some("same")),
            "{end}"
        );
        assert_eq!(
            (
                end["delivered"].as_bool(),
                end["observed"].as_str(),
                end["native_compactions"].as_u64()
            ),
            (Some(false), None, Some(compacted as u64)),
            "{end}"
        );
        let raw = fs::read_to_string(s.job(id).unwrap().dir.join("decisions.jsonl")).unwrap();
        assert!(
            !raw.contains("stopped after compaction") && !raw.contains("t-1\""),
            "{raw}"
        );
    }
}

#[test]
fn an_older_claude_that_reports_a_running_total_is_counted_once() {
    let r = repo("claude-running-total");
    let state = root().join("claude-running-total-state");
    let _ = fs::remove_dir_all(&state);
    // Claude Code before 2.1.316: modelUsage alone, the whole session's so far (100, then 150 after a second turn)
    let claude = fake(
        &root(),
        "claude-running-total",
        "#!/bin/sh\n[ \"$1\" = --version ] && exit 0\nhead -n 1 >/dev/null\n\
        n=$(cat \"$0.n\" 2>/dev/null || echo 0); n=$((n + 1)); echo $n > \"$0.n\"\n\
        echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-o\",\"apiKeySource\":\"none\"}'\n\
        echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\",\"modelUsage\":{\"m\":{\"inputTokens\":'$((50 + 50 * n))',\"outputTokens\":0}}}'\n",
    );
    let mut s = Session::with_state(&r, &state).unwrap();
    s.programs.insert(agent("claude"), claude);
    let (first, second) = (said(&mut s, "claude", "one"), said(&mut s, "claude", "two"));
    assert_eq!(
        (
            s.job(first).unwrap().tokens.total(),
            s.job(second).unwrap().tokens.total()
        ),
        (100, 50),
        "the first turn's 100 counted again"
    );
    assert_eq!(s.used_since(86_400).0.get("claude").map(|t| t.total()), Some(150));
}

#[test]
fn a_pipeline_call_without_counts_is_marked_in_the_usage_record() {
    let r = repo("uncounted");
    let state = root().join("uncounted-state");
    let _ = fs::remove_dir_all(&state);
    // a stand-in ringo.py: two finished calls, the second (first run) or both (later runs) without token counts
    let home = root().join("fake-uncounted-home");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("ringo.py"),
        "import json, sys, pathlib\n\
        a = sys.argv[1:]\n\
        val = lambda k: a[a.index(k) + 1]\n\
        here = pathlib.Path(sys.argv[0]).parent\n\
        n = len(list(here.glob('ran-*'))) + 1\n\
        (here / f'ran-{n}').write_text('')\n\
        first = {'input': 900, 'cache_write': 0, 'cache_read': 0, 'output': 40} if n == 1 else {'cost_usd': None}\n\
        t = pathlib.Path(val('--trace')); t.mkdir(parents=True, exist_ok=True)\n\
        (t / 'trace.jsonl').write_text(json.dumps({'step': 'a', 'status': 'ok', 'usage': first}) + '\\n' +\n\
            json.dumps({'step': 'b', 'status': 'ok', 'usage': None}) + '\\n')\n\
        pathlib.Path(val('--out')).write_text('answer\\n')\n",
    )
    .unwrap();
    let mut s = Session::with_state(&r, &state).unwrap();
    s.ringo_home = home;
    for question in ["one?", "two?"] {
        let id = s.ask(question).unwrap();
        assert_eq!(wait(&mut s, id), Status::Done);
    }
    let rows = usage_rows(&state);
    assert_eq!(rows.len(), 2, "{rows:?}");
    // counts of the call that reported them, and a mark that another call's are missing
    assert_eq!(
        (
            rows[0]["input"].as_u64(),
            rows[0]["output"].as_u64(),
            rows[0]["uncounted_calls"].as_u64()
        ),
        (Some(900), Some(40), Some(1))
    );
    assert_eq!(
        (rows[0]["agent"].as_str(), rows[0]["command"].as_str()),
        (Some("ringo"), Some("ask"))
    );
    assert!(rows[0].get("unknown").is_none());
    // no call reported any: unknown, with how many
    assert_eq!(
        (rows[1]["unknown"].as_bool(), rows[1]["uncounted_calls"].as_u64()),
        (Some(true), Some(2))
    );
    assert!(rows[1].get("input").is_none(), "{}", rows[1]);
    assert_eq!(s.jobs[0].tokens.total(), 940);
}

#[test]
fn the_usage_record_names_its_surface_billing_and_calls() {
    let r = repo("usage-surface");
    let state = root().join("usage-surface-state");
    let _ = fs::remove_dir_all(&state);
    // Claude: two assistant messages (two model calls), then the turn's result
    let claude = fake(
        &root(),
        "claude-surface",
        "#!/bin/sh\nhead -n 1 >/dev/null\n\
        echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-s\",\"apiKeySource\":\"none\",\"model\":\"claude-test-1\"}'\n\
        echo '{\"type\":\"assistant\",\"parent_tool_use_id\":null,\"message\":{\"id\":\"m1\",\"content\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}'\n\
        echo '{\"type\":\"assistant\",\"parent_tool_use_id\":null,\"message\":{\"id\":\"m2\",\"content\":[],\"usage\":{\"input_tokens\":7,\"cache_read_input_tokens\":100,\"output_tokens\":1}}}'\n\
        echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\",\"model_usage_since_last_result\":{\"claude-test-1\":{\"inputTokens\":12,\"cacheReadInputTokens\":100,\"outputTokens\":2}}}'\n",
    );
    let codex = fake(
        &root(),
        "codex-surface",
        &codex_script("", &codex_done("done", (10, 4, 2))),
    );
    let tool = fake(&root(), "ledgertool", "#!/bin/sh\ncat >/dev/null\necho done\n");
    let added = ringo_cli::add_custom_agent(&state, serde_json::json!({"name": "ledgertool"})).unwrap();
    let home = root().join("fake-surface-home");
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join("ringo.py"), "import json, sys, pathlib\n\
        a = sys.argv[1:]\n\
        val = lambda k: a[a.index(k) + 1]\n\
        t = pathlib.Path(val('--trace')); t.mkdir(parents=True, exist_ok=True)\n\
        u = {'input': 900, 'cache_write': 0, 'cache_read': 0, 'output': 40}\n\
        (t / 'trace.jsonl').write_text(json.dumps({'step': 'a', 'status': 'ok', 'usage': u}) + '\\n' + json.dumps({'step': 'b', 'status': 'ok', 'usage': u}) + '\\n')\n\
        pathlib.Path(val('--out')).write_text('answer\\n')\n").unwrap();
    let mut s = Session::with_state(&r, &state).unwrap();
    s.context_mode = ringo_cli::context_policy::Mode::Static;
    s.programs.insert(agent("claude"), claude);
    s.programs.insert(agent("codex"), codex);
    s.programs.insert(added, tool);
    s.ringo_home = home;
    said(&mut s, "claude", "work");
    said(&mut s, "codex", "work");
    let id = s.launch_agent(added, true, "do it").unwrap();
    assert_eq!(wait(&mut s, id), Status::Done);
    let id = s.ask("one?").unwrap();
    assert_eq!(wait(&mut s, id), Status::Done);
    let rows = usage_rows(&state);
    let by = |agent: &str| {
        rows.iter()
            .find(|r| r["agent"] == agent)
            .unwrap_or_else(|| panic!("{agent}: {rows:?}"))
    };
    let who = |agent: &str| {
        (
            by(agent)["surface"].as_str().unwrap().to_string(),
            by(agent)["billing"].as_str().unwrap().to_string(),
            by(agent)["calls"].as_u64(),
        )
    };
    assert_eq!(who("claude"), ("cli:claude".into(), "subscription".into(), Some(2)));
    assert_eq!(by("codex")["surface"], "cli:codex");
    assert_eq!(by("codex")["billing"], "subscription");
    assert_eq!(who("ringo"), ("pipeline".into(), "unknown".into(), Some(2)));
    assert_eq!(who("ledgertool"), ("plain".into(), "unknown".into(), None));
    assert!(
        by("ledgertool").get("calls").is_none(),
        "a plain agent reports no calls: absent, never zero"
    );
    assert_eq!(
        (by("claude")["input"].as_u64(), by("claude")["output"].as_u64()),
        (Some(12), Some(2)),
        "the counts are as they were"
    );
}

#[test]
fn old_and_new_usage_rows_read_alike() {
    let r = repo("usage-old-new");
    let state = root().join("usage-old-new-state");
    let _ = fs::remove_dir_all(&state);
    let s = Session::with_state(&r, &state).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let rows = [
        serde_json::json!({"at":now - 100,"agent":"codex","tier":"standard","job":"/old","input":10,"cache_read":20,"cache_write":0,"output":5}),
        serde_json::json!({"at":now - 90,"agent":"codex","tier":"standard","job":"/new","input":1,"cache_read":2,"cache_write":3,"output":4,
            "surface":"cli:codex","billing":"subscription","calls":3,"ctx_base":13022,"ctx_fixed":100,"ctx_carry":50,"ctx_growth":25,
            "record_inline_bytes":900,"record_whole_bytes":4000}),
        serde_json::json!({"at":now - 80,"agent":"claude","tier":"standard","job":"/unk","unknown":true,"surface":"cli:claude","billing":"subscription"}),
    ];
    fs::write(
        state.join("usage.jsonl"),
        rows.iter().map(|r| r.to_string()).collect::<Vec<_>>().join("\n") + "\n",
    )
    .unwrap();
    let (windows, first) = s.used_windows(&[86_400]);
    assert_eq!(first, Some(now - 100));
    let codex = windows[0].get("codex").unwrap();
    assert_eq!(
        (codex.input, codex.cache_read, codex.cache_write, codex.output),
        (11, 22, 3, 9),
        "the sums over both kinds of row"
    );
    assert_eq!(
        windows[0].get("claude").map(|t| t.total()),
        Some(0),
        "an unknown row adds no tokens"
    );
    let old = s.job_usage(std::path::Path::new("/old"));
    let new = s.job_usage(std::path::Path::new("/new"));
    assert!(old.recorded && new.recorded && !old.unknown && !new.unknown);
    assert_eq!(
        (
            new.tokens.input,
            new.tokens.cache_read,
            new.tokens.cache_write,
            new.tokens.output
        ),
        (1, 2, 3, 4)
    );
    let unknown = s.job_usage(std::path::Path::new("/unk"));
    assert!(unknown.recorded && unknown.unknown);
}

#[test]
fn an_older_claude_write_job_counts_a_repeated_running_total_once() {
    let r = repo("claude-write-total");
    // one run that ends in two results (a line taken in while it worked), each with the session's total so far
    let claude = fake(
        &root(),
        "claude-write-total",
        "#!/bin/sh\nhead -n 1 >/dev/null\n\
        echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-w\",\"apiKeySource\":\"none\"}'\n\
        echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"one\",\"modelUsage\":{\"m\":{\"inputTokens\":100,\"outputTokens\":0}}}'\n\
        echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\",\"modelUsage\":{\"m\":{\"inputTokens\":150,\"outputTokens\":0}}}'\n",
    );
    let mut s = session(&r, agent("claude"), &claude);
    let id = s.launch_agent(agent("claude"), true, "write it").unwrap();
    assert_eq!(wait(&mut s, id), Status::Done);
    assert_eq!(
        s.job(id).unwrap().tokens.total(),
        150,
        "100 then 150 is 150 in all, not 250"
    );
}

/// /model: the owner's choice of model goes to each agent its own way, on a new conversation and on one it goes on
/// with; an agent with no choice is started as it always was. Codex's list of models is read from its own answer.
#[test]
fn each_agent_is_started_on_the_model_its_owner_chose() {
    let r = repo("models");
    let codex = fake(
        &root(),
        "codex-models",
        &codex_script("", &codex_done("done", (1, 0, 1))),
    );
    let claude = fake(
        &root(),
        "claude-models",
        "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$0.argv\"\n\
        head -n 1 > /dev/null\n\
        echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-m\",\"apiKeySource\":\"none\"}'\n\
        echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\"}'\n",
    );
    let mut s = session(&r, agent("codex"), &codex);
    s.programs.insert(agent("claude"), claude.clone());
    let run = |s: &mut Session| {
        for name in ["codex", "claude"] {
            let id = s.launch_agent(agent(name), false, "the task").unwrap();
            assert_eq!(wait(s, id), Status::Done);
        }
        let thread = threads(&codex).pop().unwrap();
        let argv: Vec<String> = fs::read_to_string(format!("{}.argv", claude.display()))
            .unwrap()
            .lines()
            .map(String::from)
            .collect();
        let chosen = argv.iter().position(|a| a == "--model").map(|at| argv[at + 1].clone());
        (
            thread["method"].as_str().unwrap().to_string(),
            thread["params"]["model"].as_str().map(String::from),
            chosen,
        )
    };
    assert_eq!(
        run(&mut s),
        ("thread/start".into(), None, None),
        "no choice: each on its own default"
    );
    s.models.insert(agent("codex"), "gpt-test".into());
    s.models.insert(agent("claude"), "opus".into());
    assert_eq!(
        run(&mut s),
        ("thread/start".into(), Some("gpt-test".into()), Some("opus".into())),
        "a changed model starts a fresh provider conversation"
    );
    s.forget();
    assert_eq!(
        run(&mut s),
        ("thread/start".into(), Some("gpt-test".into()), Some("opus".into())),
        "and a new one starts on it"
    );
    // back to its own: no model is named, and the conversation starts again, because one under way keeps its model
    s.models.clear();
    assert!(s.start_over(agent("codex")) && s.start_over(agent("claude")) && !s.start_over(agent("claude")));
    assert_eq!(run(&mut s), ("thread/start".into(), None, None));

    let lister = fake(
        &root(),
        "codex-model-list",
        "#!/bin/sh\nread -r hello; read -r ready; read -r ask\n\
        echo '{\"id\":1,\"result\":{}}'\n\
        echo '{\"id\":2,\"result\":{\"data\":[{\"id\":\"a\",\"model\":\"m-big\",\"description\":\"the big one\",\"isDefault\":true},\
              {\"id\":\"b\",\"model\":\"m-hidden\",\"hidden\":true},{\"id\":\"m-small\",\"description\":\"small\"}]}}'\n",
    );
    let listed: Vec<(String, String, bool)> = ringo_cli::models(agent("codex"), &lister)
        .unwrap()
        .into_iter()
        .map(|m| (m.name, m.what, m.default))
        .collect();
    assert_eq!(
        listed,
        [
            ("m-big".to_string(), "the big one".to_string(), true),
            ("m-small".into(), "small".into(), false)
        ]
    );
    assert!(
        ringo_cli::models(agent("claude"), &claude).is_err(),
        "Claude Code has no list to read"
    );
    for (name, ok) in [
        ("opus", true),
        ("claude-fable-5-2[1m]", true),
        ("gpt-6.1-sol", true),
        ("-p", false),
        ("a b", false),
        ("", false),
    ] {
        assert_eq!(ringo_cli::valid_model(name), ok, "{name}");
    }
}

/// An agent of the owner's own: a file of instructions makes Claude or Codex a specialist under its own name. The
/// text goes to its every turn the agent's own way (Claude: appended to the system prompt between the owner's rules
/// and the project's file; Codex: the thread's developer instructions), without a Claude Code agent file's opening
/// block, read anew each turn. A turn that cannot have them does not start. With `skills`, Claude loads the owner's
/// skills, plugins and connectors, but still not their CLAUDE.md.
#[test]
fn an_agent_of_the_owners_own_carries_its_instructions_into_every_turn() {
    let r = repo("own-agent");
    fs::write(r.join("AGENTS.md"), "Project rule.\n").unwrap();
    let state = root().join("state-own-agent");
    let file = root().join("specialist.md");
    fs::write(
        &file,
        "---\nname: specialist\ndescription: knows the billing code\n---\n\nYou know the billing code.\n",
    )
    .unwrap();
    let claude = fake(
        &root(),
        "claude-own",
        "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$0.argv\"\nenv > \"$0.env\"\n\
        rm -f \"$0.appended\"\nwhile [ $# -gt 0 ]; do [ \"$1\" = --append-system-prompt-file ] && cat \"$2\" > \"$0.appended\"; shift; done\n\
        head -n 1 > /dev/null\n\
        echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-o\",\"apiKeySource\":\"none\"}'\n\
        echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\"}'\n",
    );
    let codex = fake(&root(), "codex-own", &codex_script("", &codex_done("done", (1, 0, 1))));
    let entry = |name: &str, adapter: &str, skills: bool| {
        serde_json::json!({"name": name, "adapter": adapter, "read": true,
        "program": "claude", "instructions": file, "skills": skills})
    };
    for (bad, why) in [
        (
            serde_json::json!({"name": "own-agy", "adapter": "agy", "instructions": "x.md"}),
            "claude or codex",
        ),
        (
            serde_json::json!({"name": "own-plain", "instructions": "x.md"}),
            "claude or codex",
        ),
        (entry("own-skilled-codex", "codex", true), "Claude Code's"),
    ] {
        let e = ringo_cli::add_custom_agent(&state, bad).unwrap_err();
        assert!(e.contains(why), "{e}");
    }
    let on_claude = ringo_cli::add_custom_agent(&state, entry("own-claude", "claude", false)).unwrap();
    let skilled = ringo_cli::add_custom_agent(&state, entry("own-skilled", "claude", true)).unwrap();
    let on_codex = ringo_cli::add_custom_agent(&state, entry("own-codex", "codex", false)).unwrap();
    let mut s = Session::with_state(&r, &state).unwrap();
    for (agent, program) in [
        (on_claude, &claude),
        (skilled, &claude),
        (agent("claude"), &claude),
        (on_codex, &codex),
    ] {
        s.programs.insert(agent, program.clone());
    }
    let home = root().join("codex-home-own");
    fs::create_dir_all(&home).unwrap();
    s.codex_home = home.clone();
    let run = |s: &mut Session, agent: Agent| {
        let id = s.launch_agent(agent, false, "the task").unwrap();
        assert_eq!(wait(s, id), Status::Done);
        (
            fs::read_to_string(claude.with_extension("appended")).unwrap_or_default(),
            fs::read_to_string(format!("{}.argv", claude.display())).unwrap_or_default(),
        )
    };
    let (appended, argv) = run(&mut s, on_claude);
    assert_eq!(
        appended, "You know the billing code.\n\nProject rule.\n",
        "its instructions, then the project's; no opening block"
    );
    assert!(
        argv.lines().any(|a| a == "--safe-mode"),
        "as lean as any Claude turn: {argv}"
    );
    assert_eq!(
        run(&mut s, agent("claude")).0,
        "Project rule.\n",
        "claude itself is not the specialist"
    );
    fs::write(s.rules_path(), "My rule.\n").unwrap();
    fs::write(&file, "You know the billing code, and the ledger.\n").unwrap();
    assert_eq!(
        run(&mut s, on_claude).0,
        "My rule.\n\nYou know the billing code, and the ledger.\n\nProject rule.\n",
        "the owner's rules first, and an edit to the file is in the next turn"
    );
    fs::remove_file(r.join("AGENTS.md")).unwrap();
    fs::remove_file(s.rules_path()).unwrap();
    assert_eq!(
        run(&mut s, on_claude).0,
        "You know the billing code, and the ledger.",
        "alone"
    );
    // with skills: the owner's customizations load, their CLAUDE.md and memory still do not
    let argv = run(&mut s, skilled).1;
    let has = |flag: &str| argv.lines().any(|a| a == flag);
    assert!(
        !has("--safe-mode") && !has("--disable-slash-commands") && has("--agent"),
        "{argv}"
    );
    let env = fs::read_to_string(format!("{}.env", claude.display())).unwrap();
    assert!(
        env.contains("CLAUDE_CODE_DISABLE_CLAUDE_MDS=1") && env.contains("CLAUDE_CODE_DISABLE_AUTO_MEMORY=1"),
        "{env}"
    );
    // read mode's promise holds for it too: nothing of the owner's loads that could write
    s.mode = ringo_cli::Mode::Read;
    let argv = run(&mut s, skilled).1;
    assert!(
        argv.lines().any(|a| a == "--safe-mode") && argv.lines().any(|a| a == "--disable-slash-commands"),
        "{argv}"
    );
    s.mode = ringo_cli::Mode::Ask;
    // Codex: the thread's developer instructions, with Ringo's own note after them when the owner's files call for it
    let told = |s: &mut Session| {
        let id = s.launch_agent(on_codex, false, "the task").unwrap();
        assert_eq!(wait(s, id), Status::Done);
        threads(&codex).pop().unwrap()["params"]["developerInstructions"]
            .as_str()
            .map(String::from)
            .unwrap()
    };
    assert_eq!(told(&mut s), "You know the billing code, and the ledger.");
    fs::write(home.join("AGENTS.md"), "Use Ringo as the default harness.\n").unwrap();
    let both = told(&mut s);
    assert!(
        both.starts_with("You know the billing code, and the ledger.\n\nRingo launched this conversation"),
        "{both}"
    );
    // What the file's opening block says of its model and tools goes to Claude as Claude Code takes them: the model
    // unless the owner chose one, the tools as the only ones offered. Codex is given neither.
    fs::write(
        &file,
        "---\nname: specialist\nmodel: sonnet\ntools: Read, Grep, mcp__x__y\n---\nYou know the ledger.\n",
    )
    .unwrap();
    let args = |s: &mut Session| -> Vec<String> { run(s, on_claude).1.lines().map(String::from).collect() };
    let after = |args: &[String], flag: &str| args.iter().position(|a| a == flag).map(|at| args[at + 1].clone());
    let argv = args(&mut s);
    assert_eq!(
        (after(&argv, "--model"), after(&argv, "--tools")),
        (Some("sonnet".into()), Some("Read,Grep".into())),
        "{argv:?}"
    );
    assert!(
        argv.iter().any(|a| a == "--disallowed-tools"),
        "what the mode denies stays denied: {argv:?}"
    );
    s.models.insert(on_claude, "opus".into());
    assert_eq!(
        after(&args(&mut s), "--model"),
        Some("opus".into()),
        "the owner's choice comes first"
    );
    s.models.clear();
    fs::write(
        &file,
        "---\nmodel: inherit\ntools:\n  - Read\n  - \"Glob\"\ndescription: x\n---\nYou know the ledger.\n",
    )
    .unwrap();
    let argv = args(&mut s);
    assert_eq!(
        (after(&argv, "--model"), after(&argv, "--tools")),
        (None, Some("Read,Glob".into())),
        "{argv:?}"
    );
    assert!(threads(&codex).last().unwrap()["params"].get("model").is_none());
    assert!(
        told(&mut s).starts_with("You know the ledger.\n\nRingo launched"),
        "the block is not part of its text"
    );
    assert!(
        threads(&codex).last().unwrap()["params"].get("model").is_none(),
        "a Claude Code model is not Codex's"
    );
    // a tools line that names nothing Ringo can pass on offers nothing: written to narrow, it must not widen
    for none in ["tools: []", "tools:", "tools: mcp__x__y, --bare"] {
        fs::write(&file, format!("---\n{none}\n---\nYou know the ledger.\n")).unwrap();
        assert_eq!(after(&args(&mut s), "--tools"), Some(String::new()), "{none}");
    }
    fs::write(&file, "---\ntools: Read, default\n---\nYou know the ledger.\n").unwrap();
    assert_eq!(
        after(&args(&mut s), "--tools"),
        None,
        "Claude Code's word for its whole set: no restriction"
    );
    fs::write(&file, "You know the billing code, and the ledger.\n").unwrap();
    assert_eq!(
        (after(&args(&mut s), "--model"), after(&args(&mut s), "--tools")),
        (None, None),
        "no block, nothing added"
    );
    // no instructions, no turn: a turn without them would not be this agent's
    let jobs = s.jobs.len();
    fs::write(&file, "---\nname: specialist\n---\n \n").unwrap();
    assert!(
        s.launch_agent(on_claude, false, "the task")
            .unwrap_err()
            .contains("no text in it")
    );
    fs::remove_file(&file).unwrap();
    let e = s.launch_agent(on_codex, false, "the task").unwrap_err();
    assert!(
        e.contains("own-codex's instructions could not be read") && s.jobs.len() == jobs,
        "{e}"
    );
    // taken away: out of the owner's file, the other entries as they were
    assert_eq!(ringo_cli::remove_custom_agent(&state, "own-claude"), Ok(true));
    assert_eq!(ringo_cli::remove_custom_agent(&state, "own-claude"), Ok(false));
    let kept: serde_json::Value = serde_json::from_slice(&fs::read(state.join("agents.json")).unwrap()).unwrap();
    let names: Vec<&str> = kept["custom"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["name"].as_str())
        .collect();
    assert_eq!(names, ["own-skilled", "own-codex"]);
}

/// agy hears what the others did as any agent does. An edits turn (ask mode here) is not pointed at the whole
/// record and gains no folder. A read turn gains the job's folder (--add-dir, measured with agy 1.5.8), and is
/// pointed at the whole record only when the record it was handed was cut: an uncut record is already everything,
/// and agy opens what it is pointed at, so the pointer there would only spend tokens reading it again. The same
/// no-repeat rule applies to Codex and Claude: a complete inline record needs no pointer.
#[test]
fn agy_is_sent_to_the_whole_record_only_where_it_can_open_it() {
    let r = repo("agy-record");
    const RECORD: &str = "for a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$0.argv\"\ncat > \"$0.stdin\"\n";
    let codex = fake(
        &root(),
        "codex-agy-record",
        &codex_script("", &codex_done("all done", (1, 0, 1))),
    );
    let agy = fake(
        &root(),
        "agy-record",
        &format!(
            "#!/bin/sh\n{RECORD}\
        echo '{{\"event\":\"init\",\"conversation_id\":\"c-1\",\"init\":{{\"cwd\":\"x\"}}}}'\n\
        echo '{{\"event\":\"result\",\"result\":{{\"status\":\"SUCCESS\",\"response\":\"fine by me\",\"usage\":{{\"input_tokens\":7,\"output_tokens\":2}}}}}}'\n"
        ),
    );
    let mut s = session(&r, agent("codex"), &codex);
    s.programs.insert(agent("agy"), agy.clone());
    for (name, task) in [("codex", "look at a.txt"), ("agy", "and you?"), ("codex", "so?")] {
        let id = s.launch_agent(agent(name), false, task).unwrap();
        assert_eq!(wait(&mut s, id), Status::Done);
    }
    let heard = fs::read_to_string(format!("{}.stdin", agy.display())).unwrap();
    assert!(
        heard.contains("codex: all done") && heard.contains("and you?") && !heard.contains("record.md"),
        "{heard}"
    );
    assert!(
        !fs::read_to_string(format!("{}.argv", agy.display()))
            .unwrap()
            .contains("--add-dir"),
        "an edits turn gains no folder: its write_file(*) rule would reach Ringo's own state folder"
    );
    let heard = turn_text(&codex);
    assert!(
        heard.contains("agy: fine by me") && !heard.contains("record.md"),
        "a complete record needs no second read: {heard}"
    );

    // read mode: --add-dir makes the job's folder part of agy's workspace, and the pointer is given only when the
    // record it was handed was cut — with this small a conversation the record is whole, so pointing at the file
    // would only have agy read what it already holds
    let read_turn = |s: &mut Session, task: &str| -> (String, String) {
        let id = s.launch_agent(agent("agy"), false, task).unwrap();
        assert_eq!(wait(s, id), Status::Done);
        let dir = s.job(id).unwrap().dir.display().to_string();
        let argv = fs::read_to_string(format!("{}.argv", agy.display()))
            .unwrap()
            .replace(&dir, "JOB-DIR");
        let heard = fs::read_to_string(format!("{}.stdin", agy.display())).unwrap();
        (argv, heard)
    };
    s.mode = Mode::Read;
    let (argv, heard) = read_turn(&mut s, "once more?");
    assert!(
        heard.contains("once more?") && !heard.contains("The whole record, uncut, is in"),
        "the record it was handed is whole, so no pointer: {heard}"
    );
    let lines: Vec<&str> = argv.lines().collect();
    let at = lines
        .iter()
        .position(|a| *a == "--add-dir")
        .expect("a read turn's --add-dir");
    assert_eq!(lines[at + 1], "JOB-DIR");
    let permissions = lines
        .iter()
        .position(|a| *a == "--settings")
        .map_or("", |p| lines[p + 1]);
    assert!(
        permissions.contains("\"deny\"") && !permissions.contains("\"allow\""),
        "a read turn still denies every tool: {permissions}"
    );

    // the turns it has not heard grow past what a turn holds (the owner's words go in word for word): now the cut
    // turns are only in the file, and the pointer is what gets agy there
    let long = format!("consider this at length: {}", "and more detail. ".repeat(180));
    for n in 0..30 {
        let id = s.launch_agent(agent("codex"), false, &format!("{long} ({n})")).unwrap();
        assert_eq!(wait(&mut s, id), Status::Done);
    }
    let (argv, heard) = read_turn(&mut s, "and the record?");
    assert!(
        heard.contains("and the record?")
            && heard.contains("The whole record, uncut, is in")
            && heard.contains("record.md"),
        "a cut record is pointed at: {heard}"
    );
    assert!(argv.lines().any(|a| a == "--add-dir"), "{argv}");
}

/// A stand-in Claude Code that asks other agents as the real one does: it finds the ask server in its `--mcp-config`
/// and calls it, once for each `agent|question` line in its `.asks` file, with the environment Ringo gave it. Its
/// reply is what it heard.
const CLAUDE_ASKS_AGENTS: &str = r#"#!/bin/sh
for a in "$@"; do printf '%s\n' "$a"; done > "$0.argv"
env > "$0.env"
cfg=""; while [ $# -gt 0 ]; do [ "$1" = --mcp-config ] && cfg="$2"; shift; done
head -n 1 > /dev/null
echo '{"type":"system","subtype":"init","session_id":"s-asks","apiKeySource":"none"}'
said=""
if [ -n "$cfg" ] && [ -f "$0.asks" ]; then
  ringo=$(printf '%s' "$cfg" | sed 's/.*"command":"\([^"]*\)".*/\1/')
  dir=$(printf '%s' "$cfg" | sed 's/.*"ask-server","\([^"]*\)".*/\1/')
  n=0
  while IFS='|' read -r who what; do
    n=$((n+1))
    printf '{"jsonrpc":"2.0","id":%s,"method":"tools/call","params":{"name":"ask_agent","arguments":{"agent":"%s","question":"%s"}}}\n' "$n" "$who" "$what"
  done < "$0.asks" | "$ringo" ask-server "$dir" codex > "$0.answers"
  said=$(sed 's/.*"text":"\([^"]*\)".*/\1/' "$0.answers" | tr '\n' '/')
fi
printf '%s\n' "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"heard: $said\"}"
"#;

/// An agent asks another a question in the middle of its own turn: its program is given one tool, served by
/// `ringo ask-server` from the turn's own folder, and the shell that runs the turn starts the other agent's. That
/// turn looks and does not touch whatever the mode, is told who asks, cannot ask in its turn, and its reply is the
/// answer. One turn asks at most MAX_ASKS times, and an ask that cannot be served is answered with the reason.
#[test]
fn an_agent_asks_another_in_the_middle_of_its_turn() {
    let r = repo("asks");
    let codex = fake(
        &root(),
        "codex-asked",
        &codex_script("", &codex_done("all done", (1, 0, 1))),
    );
    let claude = fake(&root(), "claude-asks-agents", CLAUDE_ASKS_AGENTS);
    let mut s = session(&r, agent("codex"), &codex);
    s.programs.insert(agent("claude"), claude.clone());
    s.asker = env!("CARGO_BIN_EXE_ringo").into();
    let asks = format!("{}.asks", claude.display());
    fs::write(&asks, "codex|is a.txt fine?\n").unwrap();
    let turn = |s: &mut Session, write: bool| -> (usize, Vec<String>) {
        let id = s
            .launch_agent(agent("claude"), write, "Check a.txt, and ask Codex what it thinks.")
            .unwrap();
        assert_eq!(wait(s, id), Status::Done);
        (
            id,
            fs::read_to_string(format!("{}.argv", claude.display()))
                .unwrap()
                .lines()
                .map(String::from)
                .collect(),
        )
    };
    // no other agent set up to ask: the turn is as it always was
    let (id, argv) = turn(&mut s, false);
    assert!(
        argv.iter().any(|a| a == "--safe-mode") && !argv.iter().any(|a| a == "--mcp-config"),
        "{argv:?}"
    );
    assert!(!s.job(id).unwrap().can_ask && s.job(id).unwrap().reply() == "heard: ");
    // with one that the message does not name: still as it always was, to the argument
    s.peers = vec![agent("claude"), agent("codex")];
    let plain = s
        .launch_agent(
            agent("claude"),
            false,
            "the task, with no one named (codexes is another word)",
        )
        .unwrap();
    assert_eq!(wait(&mut s, plain), Status::Done);
    let unnamed = fs::read_to_string(format!("{}.argv", claude.display())).unwrap();
    assert!(
        unnamed.lines().any(|a| a == "--safe-mode")
            && !unnamed.contains("--mcp-config")
            && !s.job(plain).unwrap().can_ask,
        "{unnamed}"
    );
    // named: the tool, and what safe mode would drop is dropped piece by piece (safe mode drops the tool too), with
    // the owner's settings files still read, as safe mode reads them
    let (id, argv) = turn(&mut s, false);
    let has = |flag: &str| argv.iter().any(|a| a == flag);
    assert!(
        !has("--safe-mode")
            && has("--mcp-config")
            && has("--strict-mcp-config")
            && !has("--setting-sources")
            && has("--disable-slash-commands")
            && has("mcp__ringo__ask_agent"),
        "{argv:?}"
    );
    assert!(
        argv.iter().any(|a| a.contains("\"disableAllHooks\":true"))
            && argv.windows(2).any(|w| w == ["--agent", "claude"]),
        "{argv:?}"
    );
    let env = fs::read_to_string(format!("{}.env", claude.display())).unwrap();
    assert!(
        env.contains("CLAUDE_CODE_DISABLE_CLAUDE_MDS=1")
            && env.contains("CLAUDE_CODE_DISABLE_AUTO_MEMORY=1")
            && env.contains("RINGO_CHILD=1"),
        "the server runs inside a turn Ringo launched: {env}"
    );
    // a resumed turn with the ask tool waits for the MCP server to connect; the argument that resumes it is there too
    assert!(
        argv.iter().any(|a| a == "--resume") && env.lines().any(|l| l == "MCP_CONNECTION_NONBLOCKING=0"),
        "{argv:?}\n{env}"
    );
    assert_eq!(
        s.job(id).unwrap().reply(),
        "heard: all done/",
        "what codex said came back into the turn"
    );
    assert!(
        s.job(id).unwrap().log.iter().any(|l| l == "asks codex: is a.txt fine?"),
        "{:?}",
        s.job(id).unwrap().log
    );
    // the turn it asked for: codex's own, read-only though the session edits, told who asks, with no means to ask on
    let asked = s.jobs.last().unwrap();
    assert_eq!(
        (asked.id, &asked.kind, &asked.status, asked.can_ask),
        (
            id + 1,
            &ringo_cli::Kind::Agent {
                agent: agent("codex"),
                write: false
            },
            &Status::Done,
            false
        )
    );
    assert_eq!(asked.asked_by.as_ref().map(|(by, _)| *by), Some(id));
    assert_eq!(
        (threads(&codex).last().unwrap()["params"]["sandbox"].as_str(), s.mode),
        (Some("read-only"), Mode::Ask)
    );
    let heard = turn_text(&codex);
    assert!(
        heard.contains(
            "claude is in the middle of a turn for me and asks you:\n\nis a.txt fine?\n\nAnswer claude directly"
        ),
        "{heard}"
    );
    // a new session (nothing to resume) is as it always was
    s.forget();
    let (_, argv) = turn(&mut s, false);
    let env = fs::read_to_string(format!("{}.env", claude.display())).unwrap();
    // Ringo adds nothing; a value the test itself inherited (it runs inside a resumed turn) passes through as is.
    let inherited = std::env::var("MCP_CONNECTION_NONBLOCKING")
        .ok()
        .map(|v| format!("MCP_CONNECTION_NONBLOCKING={v}"));
    assert!(
        !argv.iter().any(|a| a == "--resume")
            && argv.iter().any(|a| a == "--mcp-config")
            && env.lines().find(|l| l.starts_with("MCP_CONNECTION_NONBLOCKING=")) == inherited.as_deref(),
        "{argv:?}\n{env}"
    );
    // at most MAX_ASKS of them a turn: the next is told so, and no turn starts for it
    let before = s.jobs.len();
    fs::write(&asks, "codex|one\ncodex|two\ncodex|three\ncodex|four\n").unwrap();
    let (id, _) = turn(&mut s, false);
    assert_eq!(
        s.jobs.len() - before,
        1 + ringo_cli::MAX_ASKS,
        "its own turn and MAX_ASKS more, never another"
    );
    assert_eq!(
        s.job(id).unwrap().reply(),
        "heard: all done/all done/all done/this turn has asked 3 times already: go on with what you have/"
    );
    // an agent that is not here to ask: the reason comes back, and the turn goes on
    let before = s.jobs.len();
    fs::write(&asks, "nobody|x\nclaude|y\n").unwrap();
    let (id, _) = turn(&mut s, false);
    assert_eq!(
        s.job(id).unwrap().reply(),
        "heard: there is no agent nobody to ask here: codex/there is no agent claude to ask here: codex/"
    );
    assert_eq!(s.jobs.len() - before, 1);
    // Solo Codex turn that does not name a peer stays lean (no ask-server MCP mounted)
    let id = s.launch_agent(agent("codex"), false, "the task").unwrap();
    assert_eq!(wait(&mut s, id), Status::Done);
    let argv = fs::read_to_string(format!("{}.argv", codex.display())).unwrap();
    assert!(
        !argv.contains("mcp_servers.ringo") && !s.job(id).unwrap().can_ask,
        "{argv}"
    );
    // Codex turn that names a peer is given the same server, in its settings for the run
    let id = s
        .launch_agent(agent("codex"), false, "the task — ask claude what it thinks")
        .unwrap();
    assert_eq!(wait(&mut s, id), Status::Done);
    let argv = fs::read_to_string(format!("{}.argv", codex.display())).unwrap();
    let dir = s.job(id).unwrap().dir.display().to_string();
    assert!(
        argv.contains(&format!(
            "mcp_servers.ringo.command=\"{}\"",
            env!("CARGO_BIN_EXE_ringo")
        )) && argv.contains(&format!("mcp_servers.ringo.args=[\"ask-server\",\"{dir}\",\"claude\"]"))
            && argv.contains("mcp_servers.ringo.default_tools_approval_mode=\"approve\"")
            && s.job(id).unwrap().can_ask,
        "{argv}"
    );
    // a turn in its own copy hears no one, and is given no one to ask
    let (id, argv) = turn(&mut s, true);
    assert!(
        !argv.iter().any(|a| a == "--mcp-config") && !s.job(id).unwrap().can_ask,
        "{argv:?}"
    );
    // Ringo still does not start inside a turn it launched: only its ask server does
    let run = |arg: &str| {
        Command::new(env!("CARGO_BIN_EXE_ringo"))
            .arg(arg)
            .env("RINGO_CHILD", "1")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
            .status
            .code()
    };
    assert_eq!(
        (run("--version"), run("ask-server")),
        (Some(0), Some(2)),
        "version is informational; the server needs its folder"
    );
    let served = Command::new(env!("CARGO_BIN_EXE_ringo"))
        .args(["ask-server", "/nonexistent", "codex"])
        .env("RINGO_CHILD", "1")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        served.status.code(),
        Some(0),
        "with nothing asked it ends when its input does"
    );
}

/// A resumed Claude turn rebuilds its system prompt, so an edit to the instructions reaches it: Claude Code otherwise
/// sends the prompt it recorded on the first turn. Only for a CLI that takes the flag (2.1.257 on), asked at each
/// resume: an older one would refuse every resumed turn, and a conversation kept by an earlier Ringo gets it at once.
#[test]
fn a_resumed_claude_turn_rebuilds_its_prompt_when_the_cli_takes_the_flag() {
    let r = repo("snapshot");
    let claude = fake(
        &root(),
        "claude-snapshot",
        "#!/bin/sh\n\
        if [ \"$1\" = --version ]; then cat \"$0.version\"\n\
        grep -q hang \"$0.version\" && exec sleep 30; grep -q broken \"$0.version\" && exit 1; exit 0; fi\n\
        for a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$0.argv\"\nhead -n 1 >/dev/null\n\
        echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-1\",\"apiKeySource\":\"none\"}'\n\
        echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\"}'\n",
    );
    let off = |s: &mut Session, version: &str| -> bool {
        fs::write(format!("{}.version", claude.display()), version).unwrap();
        said(s, "claude", "a question");
        let argv = fs::read_to_string(format!("{}.argv", claude.display())).unwrap();
        argv.contains("--system-prompt-snapshot\noff\n")
    };
    let mut s = session(&r, agent("claude"), &claude);
    assert!(
        !off(&mut s, "2.1.332 (Claude Code)\n"),
        "a first turn has nothing recorded to replace"
    );
    assert!(off(&mut s, "2.1.332 (Claude Code)\n"));
    assert!(off(&mut s, "2.1.257\n"), "the first that takes it");
    assert!(off(&mut s, "3.0.0 (Claude Code)\n"));
    assert!(
        !off(&mut s, "2.1.256 (Claude Code)\n"),
        "a downgrade: the older CLI is not given a flag it refuses"
    );
    assert!(!off(&mut s, "not a version\n"));
    assert!(!off(&mut s, "2.1.332 broken\n"), "a probe that fails is no answer");
    assert!(
        !off(&mut s, "2.1.332 hang\n"),
        "a probe that never returns is killed and the turn runs"
    );
}

/// Claude Code 2.1.330 says "No conversation found with session ID" when the session a turn resumes is not in its
/// store any more (cleaned up, or another machine's). The turn fails, and the agent's next turn must not resume the
/// dead session again and fail the same way: it starts fresh from Ringo's record of the conversation. The error is in
/// an error result, or on stderr alone when Claude exits before it sends one.
#[test]
fn a_session_claude_no_longer_has_is_not_resumed_again() {
    let gone = "No conversation found with session ID: s-1";
    for (name, how) in [
        (
            "result",
            format!(
                "echo '{{\"type\":\"result\",\"subtype\":\"error_during_execution\",\"is_error\":true,\"errors\":[\"{gone}\"]}}'"
            ),
        ),
        ("stderr", format!("echo '{gone}' >&2; exit 1")),
        // the diagnostic in a result that does not call itself an error, then a failed exit
        (
            "stdout",
            format!("echo '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"{gone}\"}}'"),
        ),
    ] {
        let r = repo(&format!("lost-session-{name}"));
        let claude = fake(
            &root(),
            &format!("claude-lost-{name}"),
            &format!(
                "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$0.argv\"\n\
            head -n 1 > \"$0.stdin\"\n\
            if grep -qx -- --resume \"$0.argv\"; then {how}; exit 1; fi\n\
            echo '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-1\",\"apiKeySource\":\"none\"}}'\n\
            echo '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\"}}'\n"
            ),
        );
        let mut s = session(&r, agent("claude"), &claude);
        said(&mut s, "claude", "first question");
        assert!(s.has_conversation(agent("claude")));
        let id = s.launch_agent(agent("claude"), false, "second question").unwrap();
        assert!(matches!(wait(&mut s, id), Status::Failed(_)), "{name}");
        assert!(
            s.job(id)
                .unwrap()
                .log
                .iter()
                .any(|l| l.contains("the saved conversation is gone")),
            "{:?}",
            s.job(id).unwrap().log
        );
        assert!(
            !s.has_conversation(agent("claude")),
            "{name}: the dead session is forgotten"
        );
        said(&mut s, "claude", "third question");
        let (heard, resumed) = claude_heard(&claude);
        assert!(
            !resumed
                && heard.starts_with("Ringo's record of this conversation so far, which you start fresh from")
                && heard.contains("first question"),
            "{name}: {heard}"
        );
    }
}

/// A turn that runs into a limit says so plainly, keeps it on the job, and leaves a usage row with the limit in it
/// (nothing was used, but the row is how /usage knows which limit was hit and when it starts over). Codex tells the
/// reset in its live rate-limit snapshot before the error that ends the turn (codex-cli 0.170.0's shapes).
#[test]
fn a_usage_limit_is_named_on_the_job_and_in_the_usage_record() {
    let r = repo("limit-rows");
    let state = root().join("limit-rows-state");
    let _ = fs::remove_dir_all(&state);
    let events = r#"reset=$(( $(date +%s) + 3600 ))
echo '{"method":"account/rateLimits/updated","params":{"rateLimits":{"limitId":"codex","planType":"plus","primary":{"usedPercent":100,"windowDurationMins":300,"resetsAt":'$reset'}}}}'
echo '{"method":"error","params":{"threadId":"t-1","turnId":"u","willRetry":false,"error":{"message":"You hit your usage limit.","codexErrorInfo":"usageLimitExceeded"}}}'
echo '{"method":"turn/completed","params":{"threadId":"t-1","turn":{"id":"u","status":"failed","error":{"message":"You hit your usage limit.","codexErrorInfo":"usageLimitExceeded"}}}}'"#;
    let codex = fake(&root(), "codex-limit", &codex_script("", events));
    let mut s = Session::with_state(&r, &state).unwrap();
    s.programs.insert(agent("codex"), codex);
    let id = s.launch_agent(agent("codex"), false, "work").unwrap();
    let Status::Failed(why) = wait(&mut s, id) else {
        panic!("the turn must fail")
    };
    assert!(why.starts_with("codex: usage limit reached — resets at "), "{why}");
    let job = s.job(id).unwrap();
    let limit = job.limit.clone().expect("the job keeps the limit");
    assert_eq!(limit.kind, ringo_cli::limits::LimitKind::Usage);
    assert!(
        limit.resets_at.is_some_and(|r| r > ringo_cli::limits::unix_now()),
        "{limit:?}"
    );
    assert!(
        job.rate_limits
            .as_ref()
            .is_some_and(|l| l["primary"]["usedPercent"] == 100),
        "the live snapshot is the job's"
    );
    assert_eq!(
        s.codex_limits.as_ref().map(|l| l["planType"].clone()),
        Some("plus".into())
    );
    // the usage row: the limit, additive beside the counts (zero: nothing was used)
    let rows = usage_rows(&state);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        (
            rows[0]["agent"].as_str(),
            rows[0]["limit"]["kind"].as_str(),
            rows[0]["limit"]["resets_at"].as_u64(),
            rows[0]["input"].as_u64()
        ),
        (Some("codex"), Some("usage"), limit.resets_at, Some(0))
    );
    // /usage's line: the latest limit each agent hit in the last day
    let hit = s.limits_hit_since(86_400);
    assert_eq!(hit.len(), 1);
    assert_eq!(
        (hit[0].0.as_str(), hit[0].1.as_str(), hit[0].3),
        ("codex", "usage", limit.resets_at)
    );
    // an old row without the field reads as it always did
    let mut text = fs::read_to_string(state.join("usage.jsonl")).unwrap();
    text.push_str("{\"at\":1,\"agent\":\"codex\",\"input\":5,\"output\":1}\n");
    fs::write(state.join("usage.jsonl"), text).unwrap();
    assert_eq!(s.limits_hit_since(u64::MAX).len(), 1);
    assert_eq!(s.used_since(u64::MAX).0["codex"].total(), 6);
}

/// Claude's own loading of CLAUDE.md is off in Ringo's turns, so the repository's file is appended by Ringo: a
/// CLAUDE.md that is only `@AGENTS.md` must reach Claude as AGENTS.md's text (Claude Code 2.1.330 was asked for the
/// codeword in AGENTS.md and answered NONE with the import left literal). The file Claude is given is the job's own
/// expanded copy; the repository's files are untouched, and a file without imports is given as it is.
#[test]
fn a_claude_md_import_reaches_claude_expanded() {
    let r = repo("claude-import");
    fs::write(r.join("AGENTS.md"), "The codeword is KIWI.\n").unwrap();
    fs::write(r.join("CLAUDE.md"), "@AGENTS.md\n").unwrap();
    git(&r, &["add", "."]);
    git(
        &r,
        &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "rules"],
    );
    let claude = fake(&root(), "claude-import", CLAUDE_TALKS);
    let mut s = session(&r, agent("claude"), &claude);
    let given = |claude: &Path| -> String {
        let argv = fs::read_to_string(format!("{}.argv", claude.display())).unwrap();
        let lines: Vec<&str> = argv.lines().collect();
        let at = lines.iter().position(|a| *a == "--append-system-prompt-file").unwrap();
        fs::read_to_string(lines[at + 1]).unwrap()
    };
    let id = said(&mut s, "claude", "what is the codeword?");
    assert_eq!(given(&claude), "The codeword is KIWI.\n");
    assert!(
        s.job(id)
            .unwrap()
            .log
            .iter()
            .any(|l| l.contains("@imports are expanded for this turn: AGENTS.md")),
        "{:?}",
        s.job(id).unwrap().log
    );
    assert_eq!(fs::read_to_string(r.join("CLAUDE.md")).unwrap(), "@AGENTS.md\n");
    // no import: still a copy of the checked bytes in the job's folder, never the repository's own path
    fs::remove_file(r.join("CLAUDE.md")).unwrap();
    let id = said(&mut s, "claude", "again");
    assert_eq!(given(&claude), "The codeword is KIWI.\n");
    let argv = fs::read_to_string(format!("{}.argv", claude.display())).unwrap();
    assert!(
        argv.lines()
            .any(|a| a == s.job(id).unwrap().dir.join("project.md").to_string_lossy())
            && !argv.lines().any(|a| a == r.join("AGENTS.md").to_string_lossy()),
        "{argv}"
    );
}

/// A Codex turn that reports one `willRetry` error and then says nothing more sends no second error for the
/// parser to count ten minutes from, so the runner looks from outside: past the cap with no progress it stops the
/// turn, and the job fails with the last error. The time is the test's own.
#[test]
fn a_codex_turn_that_retries_and_goes_quiet_is_stopped_from_outside() {
    let r = repo("retry-stall");
    let events = r#"echo '{"method":"error","params":{"threadId":"t-1","turnId":"u","willRetry":true,"error":{"message":"stream disconnected"}}}'
sleep 60"#;
    let codex = fake(&root(), "codex-retry-stall", &codex_script("", events));
    let mut s = session(&r, agent("codex"), &codex);
    let id = s.launch_agent(agent("codex"), false, "work").unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    while !s.job(id).unwrap().log.iter().any(|l| l.starts_with("retrying:")) {
        assert!(Instant::now() < until, "the retry was never seen");
        s.pump();
        std::thread::sleep(Duration::from_millis(20));
    }
    s.check_retry_stalls(Instant::now() + Duration::from_secs(300));
    assert!(s.job(id).unwrap().running(), "five minutes is not the cap");
    s.check_retry_stalls(Instant::now() + Duration::from_secs(601));
    assert_eq!(
        wait(&mut s, id),
        Status::Failed("Codex kept retrying for 10 min: stream disconnected".into())
    );
}

/// A thread keeps the effort of the last `turn/start` that sent one (codex-cli 0.170.0, checked live: after a turn
/// with `high`, a new process resuming the thread reported `high` whatever `-c model_reasoning_effort` it was launched
/// with), so the standard tier sends one too: the owner's own setting, else the thread's model's default, else none
/// (and the job's log says so).
#[test]
fn the_standard_tier_sends_the_owners_effort_or_the_models_default() {
    let r = repo("standard-effort");
    let answer_with_model = codex_script("", &codex_done("ok", (1, 0, 1))).replace(
        r#"{"thread":{"id":"t-1"}}"#,
        r#"{"thread":{"id":"t-1"},"model":"gpt-6-sol"}"#,
    );
    let codex = fake(&root(), "codex-standard-effort", &answer_with_model);
    let turn_effort = |home: &str, setup: &dyn Fn(&Path)| -> (serde_json::Value, bool) {
        let dir = root().join(format!("codex-home-effort-{home}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        setup(&dir);
        let mut s = session(&r, agent("codex"), &codex);
        s.codex_home = dir;
        let id = s.launch_agent(agent("codex"), false, "go").unwrap();
        assert_eq!(wait(&mut s, id), Status::Done);
        let turn: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(format!("{}.turn", codex.display())).unwrap()).unwrap();
        let said = s
            .job(id)
            .unwrap()
            .log
            .iter()
            .any(|l| l.contains("could not tell which reasoning effort"));
        (turn["params"]["effort"].clone(), said)
    };
    let cache = r#"{"models":[{"slug":"gpt-6-luna","default_reasoning_level":"medium"},{"slug":"gpt-6-sol","default_reasoning_level":"high"}]}"#;
    // the owner's own setting first
    assert_eq!(
        turn_effort("config", &|d| {
            fs::write(d.join("config.toml"), "model_reasoning_effort = \"low\"\n").unwrap();
            fs::write(d.join("models_cache.json"), cache).unwrap();
        }),
        ("low".into(), false)
    );
    // else the model the thread answered with
    assert_eq!(
        turn_effort("cache", &|d| fs::write(d.join("models_cache.json"), cache).unwrap()),
        ("high".into(), false)
    );
    // else nothing, said once in the log
    assert_eq!(turn_effort("none", &|_| {}), (serde_json::Value::Null, true));
}

/// A Codex that reports a retry and then exits has been reaped by its output thread, and its pid may be anyone's: the
/// watchdog must not signal it or say it stopped it, even when its `Ended` is still queued and the clock is far past
/// the cap.
#[test]
fn the_retry_watchdog_leaves_a_process_that_has_exited_alone() {
    let r = repo("retry-exited");
    let events = r#"echo '{"method":"error","params":{"threadId":"t-1","turnId":"u","willRetry":true,"error":{"message":"stream disconnected"}}}'"#;
    let codex = fake(&root(), "codex-retry-exited", &codex_script("", events));
    let mut s = session(&r, agent("codex"), &codex);
    let id = s.launch_agent(agent("codex"), false, "work").unwrap();
    std::thread::sleep(Duration::from_millis(1500)); // exited and reaped; nothing has pumped its events yet
    assert!(s.job(id).unwrap().running(), "its end has not been taken in yet");
    s.check_retry_stalls(Instant::now() + Duration::from_secs(3600));
    assert!(
        !s.job(id).unwrap().log.iter().any(|l| l.starts_with("stopping:")),
        "{:?}",
        s.job(id).unwrap().log
    );
    let Status::Failed(why) = wait(&mut s, id) else {
        panic!("a turn with no completion fails")
    };
    assert!(!why.contains("kept retrying"), "{why}");
}

/// End-to-end safeguard & streamed-payload regression test for BOTH Claude and Codex:
/// 1. Both providers' native auto-compaction is held back to near the model's limit while Ringo compaction is active
///    (`CLAUDE_CODE_AUTO_COMPACT_WINDOW=800000` on Claude, `-c model_auto_compact_token_limit=1000000` on Codex).
/// 2. Once context crosses `HANDOFF_AT`, Ringo routes the next turn through its own compaction
///    (fresh thread, zero native compactions) and streams the exact ground-truth payload:
///    full `RINGO TASK ASSIGNMENT` (objective, constraint, accepted decision, rejected approach),
///    `### Ground truth (pinned across compaction)`, git diff of edits, and the current user message.
#[test]
fn ringo_compaction_holds_native_compactors_back_and_streams_exact_ground_truth_payload() {
    let r = repo("compaction-e2e-stream");
    fs::write(r.join("app.txt"), "v1\n").unwrap();
    let claude = fake(
        &root(),
        "claude-compaction-e2e",
        r#"#!/bin/sh
for a in "$@"; do printf '%s\n' "$a"; done > "$0.argv"
printf '%s|%s' "$DISABLE_AUTO_COMPACT" "$CLAUDE_CODE_AUTO_COMPACT_WINDOW" > "$0.env"
head -n 1 > "$0.stdin"
echo '{"type":"system","subtype":"init","session_id":"s-e2e","apiKeySource":"none"}'
case "$(cat "$0.stdin")" in
  *EDIT-APP*)
    printf 'v2\n' > app.txt
    echo '{"type":"assistant","message":{"id":"w1","content":[{"type":"tool_use","id":"tu1","name":"Write","input":{"file_path":"'"$PWD"'/app.txt","content":"v2\\n"}}]},"parent_tool_use_id":null}'
    big=175000 ;;
  *) big=12000 ;;
esac
echo '{"type":"assistant","message":{"id":"m1","content":[],"usage":{"input_tokens":'$big',"output_tokens":10}},"parent_tool_use_id":null}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"claude ok"}'
"#,
    );
    let codex_events = r#"
case "$turn" in
  *EDIT-CODEX*)
    printf 'v3\n' > app.txt
    echo '{"method":"item/completed","params":{"item":{"type":"fileChange","changes":[{"path":"app.txt"}]}}}'
    echo '{"method":"thread/tokenUsage/updated","params":{"tokenUsage":{"total":{"inputTokens":175000,"cachedInputTokens":100000,"outputTokens":10},"last":{"inputTokens":175000,"outputTokens":10}}}}' ;;
  *)
    echo '{"method":"thread/tokenUsage/updated","params":{"tokenUsage":{"total":{"inputTokens":12000,"cachedInputTokens":0,"outputTokens":10},"last":{"inputTokens":12000,"outputTokens":10}}}}' ;;
esac
echo '{"method":"item/completed","params":{"item":{"type":"agentMessage","text":"codex ok"}}}'
echo '{"method":"turn/completed","params":{"turn":{"status":"completed"}}}'
"#;
    let codex = fake(&root(), "codex-compaction-e2e", &codex_script("", codex_events));

    let mut s = Session::with_state(&r, &root().join("state-compaction-e2e")).unwrap();
    s.context_mode = ringo_cli::context_policy::Mode::Static;
    s.programs.insert(agent("claude"), claude.clone());
    s.programs.insert(agent("codex"), codex.clone());
    let codex_home = root().join("codex-home-compaction-e2e");
    fs::create_dir_all(&codex_home).unwrap();
    s.codex_home = codex_home;

    // Create a persistent task with objective, constraint, accepted decision, and rejected approach.
    let store = s.task_store().unwrap();
    let task = store
        .create("compaction-e2e", "Ship zero-token ground-truth compaction.")
        .unwrap();
    let task = store
        .update(
            &task.id,
            task.revision,
            "req-c1",
            ringo_cli::task::TaskUpdate::AddConstraint("Never silently truncate owner constraints.".into()),
        )
        .unwrap();
    let task = store
        .update(
            &task.id,
            task.revision,
            "req-d1",
            ringo_cli::task::TaskUpdate::AddDecision {
                text: "Use Ringo handoff instead of native LLM compaction.".into(),
                status: ringo_cli::task::DecisionStatus::Accepted,
            },
        )
        .unwrap();
    let task = store
        .update(
            &task.id,
            task.revision,
            "req-r1",
            ringo_cli::task::TaskUpdate::AddDecision {
                text: "Clamp Codex to 64k native auto-compact.".into(),
                status: ringo_cli::task::DecisionStatus::Rejected,
            },
        )
        .unwrap();
    s.select_task(&task.id).unwrap();

    // --- Claude path: turn 1 edits app.txt and grows past HANDOFF_AT; turn 2 compacts via Ringo ---
    let c1 = said(&mut s, "claude", "EDIT-APP");
    assert_eq!(s.job(c1).unwrap().compactions, 0);
    assert_eq!(fs::read_to_string(claude.with_extension("env")).unwrap(), "|800000");

    let c2 = said(&mut s, "claude", "verify claude handoff");
    assert_eq!(s.job(c2).unwrap().compactions, 0);
    assert_eq!(fs::read_to_string(claude.with_extension("env")).unwrap(), "|800000");
    let (c_payload, c_resumed) = claude_heard(&claude);
    assert!(
        !c_resumed,
        "Claude must start a fresh thread on Ringo compaction, not resume"
    );
    for needle in [
        "RINGO TASK ASSIGNMENT",
        "Kind: full",
        "Ship zero-token ground-truth compaction.",
        "Never silently truncate owner constraints.",
        "Use Ringo handoff instead of native LLM compaction.",
        "Clamp Codex to 64k native auto-compact.",
        "### Ground truth (pinned across compaction)",
        "Ringo's record of this conversation so far",
        "+v2",
        "The owner's new message:\nverify claude handoff",
    ] {
        assert!(
            c_payload.contains(needle),
            "Claude streamed payload missing {needle:?}:\n{c_payload}"
        );
    }

    // --- Codex path: turn 1 edits app.txt and grows past HANDOFF_AT; turn 2 compacts via Ringo ---
    let x1 = said(&mut s, "codex", "EDIT-CODEX");
    assert_eq!(s.job(x1).unwrap().compactions, 0);
    let x1_argv = fs::read_to_string(codex.with_extension("argv")).unwrap();
    assert!(
        x1_argv.lines().any(|l| l == "model_auto_compact_token_limit=1000000"),
        "Codex native auto-compact must be suppressed: {x1_argv}"
    );

    let x2 = said(&mut s, "codex", "verify codex handoff");
    assert_eq!(s.job(x2).unwrap().compactions, 0);
    let x2_argv = fs::read_to_string(codex.with_extension("argv")).unwrap();
    assert!(
        x2_argv.lines().any(|l| l == "model_auto_compact_token_limit=1000000"),
        "Codex native auto-compact must stay suppressed: {x2_argv}"
    );
    assert_eq!(
        threads(&codex).last().unwrap()["method"],
        "thread/start",
        "Codex must start a fresh thread on Ringo compaction"
    );
    let x_payload = turn_text(&codex);
    for needle in [
        "RINGO TASK ASSIGNMENT",
        "Kind: full",
        "Ship zero-token ground-truth compaction.",
        "Never silently truncate owner constraints.",
        "Use Ringo handoff instead of native LLM compaction.",
        "Clamp Codex to 64k native auto-compact.",
        "### Ground truth (pinned across compaction)",
        "Ringo's record of this conversation so far",
        "+v3",
        "The owner's new message:\nverify codex handoff",
    ] {
        assert!(
            x_payload.contains(needle),
            "Codex streamed payload missing {needle:?}:\n{x_payload}"
        );
    }
}

#[test]
fn base_prompt_refinements_preserve_cache_and_parity_across_claude_and_codex() {
    let r = repo("base-prompt-refinements");
    fs::write(r.join("CLAUDE.md"), "Always keep functions concise.\n").unwrap();
    let state = root().join("base-prompt-refinements-state");
    let _ = fs::remove_dir_all(&state);
    fs::create_dir_all(&state).unwrap();
    fs::write(state.join("rules.md"), "Never commit secrets.\n").unwrap();

    let claude = fake(
        &state,
        "claude-base-refine",
        r#"#!/usr/bin/env python3
import json, pathlib, sys
out = pathlib.Path(sys.argv[0])
out.with_suffix('.argv').write_text('\n'.join(sys.argv[1:]))
if '--append-system-prompt-file' in sys.argv:
    f = sys.argv[sys.argv.index('--append-system-prompt-file') + 1]
    out.with_suffix('.sys').write_text(pathlib.Path(f).read_text())
else:
    out.with_suffix('.sys').write_text('')
msg = json.loads(sys.stdin.readline())['message']['content']
out.with_suffix('.msg').write_text(msg if isinstance(msg, str) else json.dumps(msg))
print(json.dumps({'type':'system','subtype':'init','session_id':'c-base'}), flush=True)
print(json.dumps({'type':'assistant','message':{'content':[{'type':'text','text':'ok'}],'usage':{'input_tokens':9200,'output_tokens':5}}}), flush=True)
print(json.dumps({'type':'result','subtype':'success','is_error':False,'result':'ok','session_id':'c-base','usage':{'input_tokens':9200,'output_tokens':5}}), flush=True)
"#,
    );
    let codex = fake(
        &state,
        "codex-base-refine",
        r#"#!/usr/bin/env python3
import json, pathlib, sys
out = pathlib.Path(sys.argv[0])
for line in sys.stdin:
    m = json.loads(line)
    method = m.get('method')
    if method == 'initialize':
        print(json.dumps({'id': m['id'], 'result': {'userAgent': 'codex/0.170.0'}}), flush=True)
    elif method in ('thread/start', 'thread/resume'):
        out.with_suffix('.dev').write_text(m.get('params', {}).get('developerInstructions', ''))
        print(json.dumps({'id': m['id'], 'result': {'thread': {'id': 'x-base'}}}), flush=True)
    elif method == 'turn/start':
        out.with_suffix('.msg').write_text(json.dumps(m.get('params', {}).get('input', '')))
        print(json.dumps({'id': m['id'], 'result': {'turn': {'id': 't1'}}}), flush=True)
        print(json.dumps({'method': 'item/completed', 'params': {'item': {'type': 'agentMessage', 'text': 'ok'}}}), flush=True)
        print(json.dumps({'method': 'turn/completed', 'params': {'turn': {'id': 't1', 'status': 'completed'}, 'usage': {'input_tokens': 12500, 'output_tokens': 5}}}), flush=True)
        break
"#,
    );

    let mut s = Session::with_state(&r, &state).unwrap();
    s.programs.insert(agent("claude"), claude.clone());
    s.programs.insert(agent("codex"), codex.clone());
    s.workspace = Some(ringo_cli::workspace::WorkspaceTarget {
        name: "staging".into(),
        // This tests prompt placement with local fake agents. An SSH target would execute them remotely.
        kind: ringo_cli::workspace::TargetKind::Cloud {
            provider: "example".into(),
            endpoint: "https://staging.example.com".into(),
            path: "/srv/app".into(),
            preview_url: None,
        },
        local_url: None,
        notes: None,
    });

    // 1. Coding/math phrase ("linear interpolation") stays in --safe-mode on Claude, and carries
    //    rules.md + CLAUDE.md + /env workspace context inside --append-system-prompt-file (not user msg).
    let c1 = s
        .launch_agent(
            agent("claude"),
            false,
            "use linear interpolation for the email validation regex",
        )
        .unwrap();
    assert_eq!(wait(&mut s, c1), Status::Done);
    let c_argv = fs::read_to_string(claude.with_extension("argv")).unwrap();
    assert!(
        c_argv.contains("--safe-mode"),
        "coding phrase should stay in --safe-mode: {c_argv}"
    );
    let c_sys = fs::read_to_string(claude.with_extension("sys")).unwrap();
    assert!(
        c_sys.contains("Never commit secrets."),
        "Claude system prompt missing rules.md: {c_sys}"
    );
    assert!(
        c_sys.contains("Always keep functions concise."),
        "Claude system prompt missing CLAUDE.md: {c_sys}"
    );
    assert!(
        c_sys.contains("[Workspace context: staging"),
        "Claude system prompt missing /env context: {c_sys}"
    );
    let c_msg = fs::read_to_string(claude.with_extension("msg")).unwrap();
    assert!(
        !c_msg.contains("[Workspace context:"),
        "workspace context should be in system prefix, not user msg: {c_msg}"
    );

    // 2. Codex receives rules.md + /env workspace context in developerInstructions (parity with Claude).
    let x1 = s.launch_agent(agent("codex"), false, "check staging status").unwrap();
    assert_eq!(wait(&mut s, x1), Status::Done);
    let x_dev = fs::read_to_string(codex.with_extension("dev")).unwrap();
    assert!(
        x_dev.contains("Never commit secrets."),
        "Codex developerInstructions missing rules.md: {x_dev}"
    );
    assert!(
        x_dev.contains("[Workspace context: staging"),
        "Codex developerInstructions missing /env context: {x_dev}"
    );

    // 3. `/context` prints the base prompt breakdown for Claude and Codex.
    let report = s.context_report(&[agent("claude"), agent("codex")]);
    assert!(
        report.contains("CLAUDE.md") && report.contains("rules.md") && report.contains("env"),
        "{report}"
    );
}

#[test]
fn a_poisoned_resumed_claude_session_is_reset_across_restart_and_preserves_handoff() {
    let r = repo("poisoned-resumed-claude");
    let claude = fake(
        &root(),
        "claude-poisoned-empty",
        "#!/bin/sh\n[ \"$1\" = --version ] && exit 0\n\
         for a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$0.argv\"\n\
         IFS= read -r line || true\n\
         printf '%s\\n' \"$line\" > \"$0.stdin\"\n\
         if grep -qx -- --resume \"$0.argv\"; then\n\
           echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-poison\",\"apiKeySource\":\"none\"}'\n\
           echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"\",\"model_usage_since_last_result\":{}}'\n\
           exit 0\n\
         fi\n\
         echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-fresh\",\"apiKeySource\":\"none\"}'\n\
         echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"recovered\"}'\n",
    );
    let codex = fake(
        &root(),
        "codex-poisoned-peer",
        &codex_script("", &codex_done("codex fixed the build", (10, 4, 2))),
    );
    let mut s = session(&r, agent("claude"), &claude);
    s.programs.insert(agent("codex"), codex);

    // Turn 1: Claude establishes a session.
    said(&mut s, "claude", "initial task");
    assert!(s.has_conversation(agent("claude")));

    // Turn 2: Codex does work in the shared conversation.
    said(&mut s, "codex", "fix the build");

    // Turn 3: Resumed Claude returns empty result with 0 tokens (`model_usage_since_last_result: {}`).
    let id = s.launch_agent(agent("claude"), false, "continue work").unwrap();
    assert_eq!(wait(&mut s, id), Status::Failed("no final reply".into()));
    let job = s.job(id).unwrap();
    assert!(job.resume_lost, "poisoned resumed turn should mark resume_lost");
    assert!(job.retry_fresh, "zero-work poisoned turn should mark retry_fresh");
    assert!(
        !s.has_conversation(agent("claude")),
        "poisoned session must be cleared immediately"
    );

    // Simulated /restart: keep() + go_on() must NOT reload the poisoned session.
    let kept = s.keep(None).unwrap();
    let mut restarted = session(&r, agent("claude"), &claude);
    assert!(restarted.go_on(&kept).is_some());
    assert!(
        !restarted.has_conversation(agent("claude")),
        "restarted session must not reload the poisoned thread"
    );

    // Turn 4 after restart: starts fresh (no --resume) and still receives Codex's turn #2 handoff.
    said(&mut restarted, "claude", "continue work");
    let (heard, resumed) = claude_heard(&claude);
    assert!(!resumed, "turn after reset must start fresh, not --resume");
    assert!(
        heard.contains("codex fixed the build"),
        "handoff from #2 must be preserved when #3 did zero work: {heard}"
    );
}

#[test]
fn an_unresumable_tool_use_or_prompt_too_long_error_resets_resumed_session() {
    for (name, err) in [
        ("prompt-too-long", "Prompt is too long"),
        (
            "dangling-tool-use",
            "messages.4: tool_use ids were found without tool_result blocks immediately after",
        ),
    ] {
        let r = repo(&format!("unresumable-{name}"));
        let claude = fake(
            &root(),
            &format!("claude-unresumable-{name}"),
            &format!(
                "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$0.argv\"\n\
                 head -n 1 > \"$0.stdin\"\n\
                 if grep -qx -- --resume \"$0.argv\"; then\n\
                   echo '{{\"type\":\"result\",\"subtype\":\"error_during_execution\",\"is_error\":true,\"result\":\"\",\"errors\":[\"{err}\"]}}'\n\
                   exit 1\n\
                 fi\n\
                 echo '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-ok\",\"apiKeySource\":\"none\"}}'\n\
                 echo '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\"}}'\n"
            ),
        );
        let mut s = session(&r, agent("claude"), &claude);
        said(&mut s, "claude", "start");
        assert!(s.has_conversation(agent("claude")));

        let id = s.launch_agent(agent("claude"), false, "next").unwrap();
        let status = wait(&mut s, id);
        assert!(
            matches!(&status, Status::Failed(reason) if reason.contains(err)),
            "{name}: error detail should be surfaced: {status:?}"
        );
        assert!(
            !s.has_conversation(agent("claude")),
            "{name}: unresumable session must be cleared"
        );
        assert!(
            s.job(id).unwrap().retry_fresh,
            "{name}: zero-work turn should retry fresh"
        );

        said(&mut s, "claude", "next");
        let (_, resumed) = claude_heard(&claude);
        assert!(!resumed, "{name}: next turn must start fresh");
    }
}

#[test]
fn reported_context_window_survives_keep_and_go_on() {
    let r = repo("window-persist");
    let claude = fake(
        &root(),
        "claude-window-1m",
        "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$0.argv\"\n\
         head -n 1 > \"$0.stdin\"\n\
         echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-1m\",\"model\":\"claude-opus-4-6\",\"apiKeySource\":\"none\"}'\n\
         echo '{\"type\":\"assistant\",\"parent_tool_use_id\":null,\"message\":{\"id\":\"m1\",\"content\":[{\"type\":\"text\",\"text\":\"ok\"}],\"usage\":{\"input_tokens\":180000,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0,\"output_tokens\":20}}}'\n\
         echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\",\
           \"usage\":{\"input_tokens\":180000,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0,\"output_tokens\":20},\
           \"modelUsage\":{\"claude-opus-4-6\":{\"inputTokens\":180000,\"outputTokens\":20,\"contextWindow\":1000000}}}'\n",
    );
    let mut s = session(&r, agent("claude"), &claude);
    said(&mut s, "claude", "first");
    assert_eq!(s.context_window(agent("claude")), Some(1_000_000));
    assert_eq!(s.context_fill(agent("claude")).1, 800_000);

    let kept = s.keep(None).unwrap();
    let mut restarted = session(&r, agent("claude"), &claude);
    assert!(restarted.go_on(&kept).is_some());
    assert_eq!(restarted.context_window(agent("claude")), Some(1_000_000));
    assert_eq!(restarted.context_fill(agent("claude")).1, 800_000);

    // 180k fill is below 800k (80% of 1M), so the resumed session must continue instead of handing off at 160k.
    said(&mut restarted, "claude", "second");
    let (_, resumed) = claude_heard(&claude);
    assert!(
        resumed,
        "restarted 1M session at 180k fill must resume, not hand off at 160k"
    );

    // Older resume files without a `windows` key still load cleanly.
    let mut legacy: serde_json::Value = serde_json::from_str(&fs::read_to_string(&kept).unwrap()).unwrap();
    legacy.as_object_mut().unwrap().remove("windows");
    let legacy_path = kept.with_file_name("legacy-resume.json");
    fs::write(&legacy_path, serde_json::to_string(&legacy).unwrap()).unwrap();
    let mut older = session(&r, agent("claude"), &claude);
    assert!(older.go_on(&legacy_path).is_some());
    assert_eq!(older.context_window(agent("claude")), None);
}

#[test]
fn refused_fresh_handoff_rolls_back_compaction_counters() {
    let r = repo("rollback-compactions");
    let claude = fake(
        &root(),
        "claude-rollback-compactions",
        "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$0.argv\"\n\
         head -n 1 > \"$0.stdin\"\n\
         n=0; [ -f \"$0.n\" ] && n=$(cat \"$0.n\"); n=$((n + 1)); echo \"$n\" > \"$0.n\"\n\
         in_tok=10000; [ \"$n\" -ge 2 ] && in_tok=170000\n\
         echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-big\",\"apiKeySource\":\"none\"}'\n\
         echo \"{\\\"type\\\":\\\"assistant\\\",\\\"parent_tool_use_id\\\":null,\\\"message\\\":{\\\"id\\\":\\\"m$n\\\",\\\"content\\\":[{\\\"type\\\":\\\"text\\\",\\\"text\\\":\\\"ok\\\"}],\\\"usage\\\":{\\\"input_tokens\\\":$in_tok,\\\"cache_creation_input_tokens\\\":0,\\\"cache_read_input_tokens\\\":0,\\\"output_tokens\\\":10}}}\"\n\
         echo \"{\\\"type\\\":\\\"result\\\",\\\"subtype\\\":\\\"success\\\",\\\"is_error\\\":false,\\\"result\\\":\\\"ok\\\",\\\"usage\\\":{\\\"input_tokens\\\":$in_tok,\\\"cache_creation_input_tokens\\\":0,\\\"cache_read_input_tokens\\\":0,\\\"output_tokens\\\":10}}\"\n",
    );
    let mut s = session(&r, agent("claude"), &claude);
    // Turn 1 establishes base context (~10k); turn 2 grows past the 160k handoff threshold (~170k).
    said(&mut s, "claude", "first");
    said(&mut s, "claude", "second");
    assert!(s.has_conversation(agent("claude")));
    assert_eq!(s.compactions, 0);
    assert_eq!(s.context_saved, 0);

    // At 170k fill (> 160k default threshold, well above 10k base), the next turn prepares a fresh handoff
    // with non-zero context_saved, then refuses before dispatch because prompt_ceiling is too small.
    s.prompt_ceiling = Some(10);
    let err = s
        .launch_agent(agent("claude"), false, "third turn over ceiling")
        .unwrap_err();
    assert!(err.contains("over RINGO_PROMPT_MAX_BYTES=10"), "{err}");
    assert_eq!(s.compactions, 0, "refused handoff must not increment compactions");
    assert_eq!(s.context_saved, 0, "refused handoff must not inflate context_saved");
    assert!(
        s.has_conversation(agent("claude")),
        "refused handoff must restore the prior thread"
    );

    // Once the ceiling is lifted, the real handoff dispatches and increments once with non-zero savings.
    s.prompt_ceiling = None;
    said(&mut s, "claude", "third turn fits");
    assert_eq!(s.compactions, 1);
    assert!(
        s.context_saved > 100_000,
        "expected >100k saved, got {}",
        s.context_saved
    );
}

#[test]
fn peer_handoff_waits_for_busy_recipient_checks_login_and_never_recurses() {
    let r = repo("peer-transfer");
    let (from, to) = (agent("claude"), agent("codex"));
    let script = codex_script(
        r#"while [ -f "$0.busy" ]; do sleep 0.02; done
case "$thread" in *workspace-write*) echo continued > continuation.txt ;; esac"#,
        &codex_done("finished", (1, 0, 1)),
    )
    .replacen(
        "#!/bin/sh",
        r#"#!/bin/sh
if [ "$1" = login ]; then
  [ -f "$0.off" ] && exit 1
  echo 'Logged in using ChatGPT'
  exit 0
fi"#,
        1,
    );
    let codex = fake(&root(), "codex-transfer", &script);
    let claude = fake(
        &root(),
        "claude-transfer",
        &CLAUDE_ASKS_AGENTS
            .replace("ask_agent", "handoff_agent")
            .replace("\"question\"", "\"brief\""),
    );
    let mut s = session(&r, to, &codex);
    s.programs.insert(from, claude.clone());
    s.asker = env!("CARGO_BIN_EXE_ringo").into();
    s.peers = vec![from, to];
    let busy = format!("{}.busy", codex.display());
    fs::write(&busy, "").unwrap();
    fs::write(
        format!("{}.asks", claude.display()),
        "codex|verify the parser\ncodex|duplicate\n",
    )
    .unwrap();
    let running = s.launch_agent(to, false, "initial work").unwrap();
    let send = |s: &mut Session| {
        let source = s.launch_agent(from, false, "handoff to codex").unwrap();
        assert_eq!(wait(s, source), Status::Done);
        assert!(
            s.job(source).unwrap().reply().contains("already queued"),
            "{}",
            s.job(source).unwrap().reply()
        );
        assert!(s.has_transfers());
        source
    };
    let source = send(&mut s);
    assert!(s.dispatch_transfer(&[from, to]).is_none());
    assert_eq!(s.jobs.len(), 2);
    fs::remove_file(busy).unwrap();
    assert_eq!(wait(&mut s, running), Status::Done);
    let dispatch = |s: &mut Session| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(note) = s.dispatch_transfer(&[from, to]) {
                break note;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    fs::remove_file(r.join("continuation.txt")).unwrap();
    let note = dispatch(&mut s);
    assert!(note.contains("started #3"), "{note}");
    assert_eq!(wait(&mut s, 3), Status::Done);
    assert_eq!(s.jobs.len(), 3);
    assert_eq!(s.jobs[2].handoff_from, Some(source));
    assert!(!s.jobs[2].can_ask && !s.has_transfers());
    let sent = turn_text(&codex);
    assert!(sent.contains("verify the parser"));
    assert!(!sent.contains("The owner's new message:\nHandoff from job"), "{sent}");
    assert_eq!(threads(&codex).last().unwrap()["params"]["sandbox"], "workspace-write");
    assert_eq!(fs::read_to_string(r.join("continuation.txt")).unwrap(), "continued\n");
    assert!(s.jobs[2].changed.contains(&"continuation.txt".to_owned()));
    assert_eq!(s.mode, Mode::Ask);
    fs::write(format!("{}.off", codex.display()), "").unwrap();
    send(&mut s);
    assert!(dispatch(&mut s).contains("cancelled"));
    assert_eq!(s.jobs.len(), 4);
    send(&mut s);
    s.forget();
    assert!(!s.has_transfers());
    assert_eq!(s.jobs.len(), 5);
    fs::remove_file(format!("{}.off", codex.display())).unwrap();
    fs::remove_file(r.join("continuation.txt")).unwrap();
    for (initial, current) in [(Mode::Read, Mode::Auto), (Mode::Ask, Mode::Read)] {
        s.mode = initial;
        let parent = send(&mut s);
        s.mode = current;
        assert!(dispatch(&mut s).contains("read mode"));
        assert_eq!(wait(&mut s, parent + 1), Status::Done);
        assert_eq!(threads(&codex).last().unwrap()["params"]["sandbox"], "read-only");
        assert!(!r.join("continuation.txt").exists());
        assert_eq!(s.mode, current);
    }
    assert_eq!(s.jobs.len(), 9);
    let pending = send(&mut s);
    assert!(!s.cancel_shared_transfer(pending - 1));
    assert!(s.cancel_shared_transfer(pending));
    assert!(!s.has_transfers());
}

#[test]
fn a_handoff_queued_before_billing_was_turned_on_does_not_start() {
    let r = repo("billed-transfer");
    let (from, to) = (agent("claude"), agent("codex"));
    let codex = fake(
        &root(),
        "codex-billed-transfer",
        "#!/bin/sh\nif [ \"$1\" = login ]; then echo 'Logged in using ChatGPT'; exit 0; fi\n",
    );
    let claude = fake(
        &root(),
        "claude-billed-transfer",
        &CLAUDE_ASKS_AGENTS
            .replace("ask_agent", "handoff_agent")
            .replace("\"question\"", "\"brief\""),
    );
    // a state of its own: the choice in it must reach no other test
    let mut s = Session::with_state(&r, &root().join("billed-transfer-state")).unwrap();
    s.programs.insert(from, claude.clone());
    s.programs.insert(to, codex);
    s.asker = env!("CARGO_BIN_EXE_ringo").into();
    s.peers = vec![from, to];
    fs::write(format!("{}.asks", claude.display()), "codex|verify the parser\n").unwrap();
    let source = s.launch_agent(from, false, "handoff to codex").unwrap();
    assert_eq!(wait(&mut s, source), Status::Done);
    assert!(s.has_transfers());
    fs::write(
        s.state().join("billing.json"),
        r#"{"agents":{"codex":{"daily_limit":5000}}}"#,
    )
    .unwrap();
    let note = s.dispatch_transfer(&[from, to]).unwrap();
    assert!(note.contains("cancelled: handoff requires"), "{note}");
    assert!(!s.has_transfers());
    assert_eq!(s.jobs.len(), 1);
}

#[test]
fn peer_batch_publishes_before_waiting_and_preserves_partial_results() {
    let dir = repo("peer-batch");
    let peers = vec!["codex".to_string(), "claude".to_string()];
    let call = |a: &str, b: &str| {
        serde_json::json!({"id":1,"method":"tools/call","params":{"name":"ask_agents","arguments":{"requests":[{"agent":a,"question":"one"},{"agent":b,"question":"two"}]}}}).to_string()+"\n"
    };
    let input = call("codex", "codex") + &call("codex", "claude") + &call("codex", "claude");
    let root = dir.clone();
    let server = std::thread::spawn(move || {
        let mut out = Vec::new();
        ringo_cli::serve_asks(&root, &peers, input.as_bytes(), &mut out).unwrap();
        String::from_utf8(out).unwrap()
    });
    let deadline = Instant::now() + Duration::from_secs(4);
    while !dir.join("asks/2.json").exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    fs::write(dir.join("asks/2.answer"), r#"{"ok":false,"text":"busy"}"#).unwrap();
    fs::write(dir.join("asks/1.answer"), r#"{"ok":true,"text":"ready"}"#).unwrap();
    let output = server.join().unwrap();
    let rows: Vec<serde_json::Value> = output.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(rows[0]["result"]["isError"], true);
    let answers: serde_json::Value =
        serde_json::from_str(rows[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        answers,
        serde_json::json!([{"agent":"codex","ok":true,"text":"ready"},{"agent":"claude","ok":false,"text":"busy"}])
    );
    assert_eq!(rows[2]["result"]["isError"], true);
    assert!(
        rows[2]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("remaining peer turns: 1")
    );
    assert!(!dir.join("asks/3.json").exists());
}

#[test]
fn peer_parallel_handoff_edits_an_isolated_copy_while_sender_continues() {
    let r = repo("peer-parallel");
    let (from, to) = (agent("claude"), agent("codex"));
    let codex = fake(
        &root(),
        "codex-parallel",
        &codex_script("echo peer > peer.txt", &codex_done("finished", (1, 0, 1))).replacen(
            "#!/bin/sh",
            "#!/bin/sh\nif [ \"$1\" = login ]; then echo ChatGPT; exit 0; fi",
            1,
        ),
    );
    let claude = fake(
        &root(),
        "claude-parallel",
        &CLAUDE_ASKS_AGENTS
            .replace("ask_agent", "handoff_agent")
            .replace("\"question\"", "\"parallel\":true,\"brief\"")
            .replace(
                "  said=$(sed",
                "  while [ -f \"$0.wait\" ]; do sleep 0.02; done\n  echo sender > sender.txt\n  said=$(sed",
            ),
    );
    let mut s = session(&r, to, &codex);
    s.programs.insert(from, claude.clone());
    s.asker = env!("CARGO_BIN_EXE_ringo").into();
    s.peers = vec![from, to];
    fs::write(format!("{}.asks", claude.display()), "codex|implement peer.txt\n").unwrap();
    let hold = format!("{}.wait", claude.display());
    fs::write(&hold, "").unwrap();
    let source = s.launch_agent(from, false, "give codex an independent task").unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        s.pump();
        if let Some(note) = s.dispatch_transfer(&[from, to]) {
            assert!(note.contains("private worktree"), "{note}");
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(wait(&mut s, 2), Status::Done);
    assert!(s.jobs[0].running());
    assert_eq!(s.jobs[1].handoff_from, Some(source));
    assert!(!s.jobs[1].can_ask);
    assert!(s.diff(2).unwrap().contains("peer.txt"));
    assert!(!r.join("peer.txt").exists());
    fs::remove_file(hold).unwrap();
    assert_eq!(wait(&mut s, source), Status::Done);
    assert_eq!(s.jobs.len(), 2);
    s.apply(2).unwrap();
    assert_eq!(fs::read_to_string(r.join("peer.txt")).unwrap(), "peer\n");
    assert_eq!(fs::read_to_string(r.join("sender.txt")).unwrap(), "sender\n");
    s.drop_worktree(2).unwrap();

    // Removing edit authority after enqueue must never fall back to shared-folder work.
    let queued = s.launch_agent(from, false, "give codex a second task").unwrap();
    assert_eq!(wait(&mut s, queued), Status::Done);
    assert!(s.has_transfers());
    assert!(s.has_active_transfers());
    s.hold = Some("paused".into());
    assert!(
        !s.has_active_transfers(),
        "parked transfer behind hold should not force fast TUI polling"
    );
    assert!(
        s.next_idle_deadline().is_some(),
        "parked transfer should still expose its queue deadline"
    );
    s.hold = None;
    assert!(s.has_active_transfers());
    s.mode = Mode::Read;
    assert!(s.dispatch_transfer(&[from, to]).unwrap().contains("editing disabled"));
    assert!(!s.has_transfers());
    assert_eq!(s.jobs.len(), 3);
    let denied = s.launch_agent(from, false, "give codex another task").unwrap();
    assert_eq!(wait(&mut s, denied), Status::Done);
    assert!(s.jobs[denied - 1].reply().contains("edit permission"));
    assert!(!s.has_transfers());
    assert_eq!(s.jobs.len(), 4);
}

#[test]
fn in_folder_and_copy_turns_keep_a_saved_patch_for_the_gui() {
    let r = repo("saved-patch");
    let codex = fake(&root(), "codex-saved-patch", &codex_ok());
    let mut s = session(&r, agent("codex"), &codex);
    let folder = s.launch_agent(agent("codex"), false, "edit here").unwrap();
    assert_eq!(wait(&mut s, folder), Status::Done);
    let folder_dir = s.job(folder).unwrap().dir.clone();
    let folder_patch = fs::read_to_string(folder_dir.join("change.patch")).unwrap();
    assert!(folder_patch.contains("made.txt"), "{folder_patch}");
    let record: serde_json::Value = serde_json::from_slice(&fs::read(folder_dir.join("turn.json")).unwrap()).unwrap();
    assert_eq!(record["kind"], "folder");
    assert_eq!(record["capture"], "git");
    assert!(record["patch_sha256"].as_str().unwrap().len() == 64);
    let shown = s.diff(folder).unwrap();
    assert!(shown.contains("made.txt"), "{shown}");
    assert!(s.diff_summary(folder).unwrap().contains("made.txt"));
    // The fixture reports made.txt but also writes b.txt and c.bin.
    assert!(s.undo().unwrap().contains("/undo all"));
    let partial: serde_json::Value = serde_json::from_slice(&fs::read(folder_dir.join("turn.json")).unwrap()).unwrap();
    assert_eq!(partial["undone"], false);
    assert!(!r.join("made.txt").exists());
    assert!(r.join("b.txt").exists() && r.join("c.bin").exists());
    s.undo_all().unwrap();
    assert!(!r.join("b.txt").exists() && !r.join("c.bin").exists());
    let after_undo: serde_json::Value =
        serde_json::from_slice(&fs::read(folder_dir.join("turn.json")).unwrap()).unwrap();
    assert_eq!(after_undo["undone"], true);
    assert!(
        s.diff(folder).unwrap().contains("made.txt"),
        "undo keeps the saved patch visible"
    );

    let copy = s.launch_agent(agent("codex"), true, "edit a copy").unwrap();
    assert_eq!(wait(&mut s, copy), Status::Done);
    let copy_dir = s.job(copy).unwrap().dir.clone();
    assert!(copy_dir.join("change.patch").is_file());
    s.drop_worktree_with_force(copy, true).unwrap();
    assert!(s.job(copy).unwrap().worktree.is_none());
    let dropped = s.diff(copy).unwrap();
    assert!(dropped.contains("made.txt"), "{dropped}");
    let dropped_record: serde_json::Value =
        serde_json::from_slice(&fs::read(copy_dir.join("turn.json")).unwrap()).unwrap();
    assert_eq!(dropped_record["dropped"], true);
    let dropped_summary = s.diff_summary(copy).unwrap();
    assert!(dropped_summary.contains("made.txt"), "{dropped_summary}");
    assert!(
        !dropped_summary.contains("not undoable"),
        "copy summary must not claim copy files are not undoable: {dropped_summary}"
    );
    assert!(s.diff_file(copy, "made.txt").unwrap().contains("made.txt"));
    assert!(
        s.diff_file(copy, "made").is_err(),
        "diff_file must not match a filename prefix"
    );
}

#[test]
fn unavailable_turn_patch_reports_error_instead_of_empty_diff() {
    let r = repo("saved-patch-unavailable");
    let codex = fake(&root(), "codex-saved-patch-unavailable", &codex_ok());
    let mut s = session(&r, agent("codex"), &codex);
    let folder = s.launch_agent(agent("codex"), false, "edit here").unwrap();
    assert_eq!(wait(&mut s, folder), Status::Done);
    let folder_dir = s.job(folder).unwrap().dir.clone();

    // Simulate an unavailable capture record (as written when snapshot/diff fails).
    let mut rec = ringo_cli::turn_patch::load_record(&folder_dir).unwrap();
    rec.capture = "unavailable".into();
    rec.reason = Some("snapshot store unavailable".into());
    rec.observed.clear();
    rec.undoable.clear();
    ringo_cli::turn_patch::save_unavailable(&folder_dir, &rec).unwrap();

    assert!(!folder_dir.join("change.patch").exists());
    let loaded: serde_json::Value = serde_json::from_slice(&fs::read(folder_dir.join("turn.json")).unwrap()).unwrap();
    assert!(loaded.get("patch_sha256").is_none());

    let diff_err = s.diff(folder).unwrap_err();
    assert!(diff_err.contains("snapshot store unavailable"), "{diff_err}");
    let file_err = s.diff_file(folder, "made.txt").unwrap_err();
    assert!(file_err.contains("snapshot store unavailable"), "{file_err}");
    let summary = s.diff_summary(folder).unwrap();
    assert!(
        summary.contains("capture unavailable: snapshot store unavailable"),
        "{summary}"
    );
    assert!(!summary.contains("changed nothing"), "{summary}");
}

#[test]
fn turn_patch_covers_unchanged_failed_partial_apply_outside_git_and_trace() {
    let r = repo("turn-patch-edges");
    let noop = fake(
        &root(),
        "codex-turn-patch-noop",
        &codex_script("", &codex_done("no edits", (10, 4, 2))),
    );
    let mut s = session(&r, agent("codex"), &noop);
    let unchanged = s.launch_agent(agent("codex"), false, "just look").unwrap();
    assert_eq!(wait(&mut s, unchanged), Status::Done);
    let unchanged_dir = s.job(unchanged).unwrap().dir.clone();
    let rec = ringo_cli::turn_patch::load_record(&unchanged_dir).unwrap();
    assert_eq!(rec.capture, "git");
    assert_eq!(rec.status, "done");
    let empty_sha = ringo_cli::turn_patch::sha256_hex(b"");
    assert_eq!(rec.patch_sha256.as_deref(), Some(empty_sha.as_str()));
    assert_eq!(s.diff(unchanged).unwrap(), "");
    assert!(s.diff_summary(unchanged).unwrap().contains("changed nothing"));
    assert_eq!(
        s.trace.turns.last().and_then(|t| t.patch_sha256.as_deref()),
        Some(empty_sha.as_str())
    );

    // Failed in-folder turn that ran a command and wrote a partial edit before exiting non-zero.
    let failing = fake(
        &root(),
        "codex-turn-patch-fail",
        &codex_script(
            r#"echo partial > partial.txt
echo '{"method":"item/completed","params":{"threadId":"t-1","item":{"type":"commandExecution","command":"echo partial","exitCode":0,"aggregatedOutput":""}}}'
exit 1"#,
            "",
        ),
    );
    s.programs.insert(agent("codex"), failing);
    let failed = s.launch_agent(agent("codex"), false, "crash mid edit").unwrap();
    assert!(matches!(wait(&mut s, failed), Status::Failed(_)));
    let failed_dir = s.job(failed).unwrap().dir.clone();
    let failed_rec = ringo_cli::turn_patch::load_record(&failed_dir).unwrap();
    assert_eq!(failed_rec.status, "failed");
    assert_eq!(failed_rec.capture, "git");
    assert!(s.diff(failed).unwrap().contains("partial.txt"));
    assert_eq!(
        s.trace.turns.last().and_then(|t| t.patch_sha256.as_deref()),
        failed_rec.patch_sha256.as_deref()
    );
    s.undo().unwrap();

    // Copy partial apply keeps applied=false; full apply flips applied=true; drop keeps summary clean.
    let codex = fake(&root(), "codex-turn-patch-copy", &codex_ok());
    s.programs.insert(agent("codex"), codex.clone());
    let copy = s.launch_agent(agent("codex"), true, "multi-file copy").unwrap();
    assert_eq!(wait(&mut s, copy), Status::Done);
    let copy_dir = s.job(copy).unwrap().dir.clone();
    s.apply_selection(copy, &["made.txt".into()], false).unwrap();
    assert!(!ringo_cli::turn_patch::load_record(&copy_dir).unwrap().applied);
    s.apply_selection(copy, &[], false).unwrap();
    assert!(ringo_cli::turn_patch::load_record(&copy_dir).unwrap().applied);
    s.drop_worktree_with_force(copy, false).unwrap();
    let dropped_rec = ringo_cli::turn_patch::load_record(&copy_dir).unwrap();
    assert!(dropped_rec.applied && dropped_rec.dropped);
    let dropped_summary = s.diff_summary(copy).unwrap();
    assert!(dropped_summary.contains("applied"), "{dropped_summary}");
    assert!(dropped_summary.contains("copy dropped"), "{dropped_summary}");
    assert!(!dropped_summary.contains("not undoable"), "{dropped_summary}");

    // Outside-git folder still captures change.patch and turn.json via Ringo's bare undo store.
    let plain = root().join("turn-patch-outside-git");
    let _ = fs::remove_dir_all(&plain);
    fs::create_dir_all(&plain).unwrap();
    fs::write(plain.join("seed.txt"), "seed\n").unwrap();
    let mut outside = session(&plain, agent("codex"), &codex);
    assert!(!outside.git);
    let out_job = outside.launch_agent(agent("codex"), false, "edit outside git").unwrap();
    assert_eq!(wait(&mut outside, out_job), Status::Done);
    let out_dir = outside.job(out_job).unwrap().dir.clone();
    let out_rec = ringo_cli::turn_patch::load_record(&out_dir).unwrap();
    assert_eq!(out_rec.capture, "git");
    assert!(out_rec.patch_sha256.is_some());
    assert!(outside.diff(out_job).unwrap().contains("made.txt"));
    assert!(outside.diff_file(out_job, "made.txt").unwrap().contains("made.txt"));
    assert!(outside.diff_summary(out_job).unwrap().contains("made.txt"));
}
