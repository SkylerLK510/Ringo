//! Helpers as Ringo's shell runs them (`agent TASK` in Ringo's tool): turns of their own beside the one that asked.
//! The agent here is a script: the turn that asks leaves the tasks a test planned where the tool would, and ends when
//! all are answered; a helper does what its task says.
#![cfg(unix)]

use ringo_cli::{Agent, Kind, Mode, Session, Spec, Status};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const AGENT: &str = r#"#!/bin/sh
here=$(dirname "$0")
[ "$1" = --version ] && echo "2.1.340 (Claude Code)" && exit
read -r line
say() {
    printf '{"type":"system","subtype":"init","session_id":"s-%s","model":"m"}\n' "$$"
    printf '{"type":"result","subtype":"success","is_error":false,"session_id":"s-%s","result":"%s","usage":{"input_tokens":10,"output_tokens":1}}\n' "$$" "$1"
}
case "$line" in
*"You are helping"*|*"has more for you"*)
    printf '%s\n' "$@" >"$here/helper-$$"
    echo in >>"$here/at-work"
    case "$line" in
    *SLOW*) echo $$ >"$here/slow"; exec sleep 60 ;;
    *WRITE*) echo made >made.txt; say "wrote it" ;;
    *) sleep 0.3; say "found by $$" ;;
    esac
    echo out >>"$here/at-work"
    ;;
*)
    tasks=$(printf '%s\n' "$@" | tr ',' '\n' | sed -n 's/^"\(.*\/native.*\)"$/\1/p' | head -1)/agents
    mkdir -p "$tasks"
    for f in "$here"/plan/*.json; do cp "$f" "$tasks/x" && mv "$tasks/x" "$tasks/$(basename "$f")"; done
    all=
    for f in "$here"/plan/*.json; do
        n=$(basename "$f" .json)
        while [ ! -e "$tasks/$n.answer" ]; do
            [ -e "$here/enough" ] && break
            sleep 0.02
        done
        [ -e "$tasks/$n.answer" ] && all="$all[$n $(tr -d '"{}\\' <"$tasks/$n.answer")]"
    done
    say "$all"
    ;;
esac
"#;

struct Place(PathBuf);

impl Place {
    fn new(tag: &str) -> (Self, Session, Agent) {
        let dir = std::env::temp_dir().join(format!("ringo-helpers-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for sub in ["repo", "state", "home", "bin/plan"] {
            fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let dir = fs::canonicalize(dir).unwrap();
        let program = dir.join("bin/claude");
        fs::write(&program, AGENT).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let git = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.join("repo"))
            .status();
        assert!(git.unwrap().success());
        let mut s = Session::with_state_home(&dir.join("repo"), &dir.join("state"), &dir.join("home")).unwrap();
        (s.native_tools, s.native_strict, s.mode) = (true, true, Mode::Auto);
        (s.gateway_orchestrator, s.tools_mcp) = (false, false);
        let agent = Agent::from_name("claude").unwrap();
        s.programs.insert(agent, program);
        (Self(dir), s, agent)
    }

    fn plan(&self, tasks: &[(u32, Value)]) {
        let plan = self.0.join("bin/plan");
        fs::remove_dir_all(&plan).unwrap();
        fs::create_dir_all(&plan).unwrap();
        for (n, task) in tasks {
            let mut all = json!({"task": "", "edit": false, "name": null, "after": null});
            all.as_object_mut().unwrap().extend(task.as_object().unwrap().clone());
            fs::write(plan.join(format!("{n}.json")), all.to_string()).unwrap();
        }
    }

    /// The arguments helpers were started with, by the process that had them.
    fn helpers(&self) -> Vec<String> {
        let all = fs::read_dir(self.0.join("bin")).unwrap().flatten();
        let all = all.filter(|e| e.file_name().to_string_lossy().starts_with("helper-"));
        all.map(|e| fs::read_to_string(e.path()).unwrap()).collect()
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn pump(s: &mut Session, what: &str, done: impl Fn(&Session) -> bool) {
    let until = Instant::now() + Duration::from_secs(30);
    while !done(s) {
        assert!(Instant::now() < until, "{what}");
        s.pump();
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn turn(s: &mut Session, agent: Agent) -> usize {
    let id = s.launch_agent(agent, false, "Do the work.").unwrap();
    pump(s, "the turn did not end", |s| !s.job(id).unwrap().running());
    assert_eq!(s.job(id).unwrap().status, Status::Done);
    id
}

#[test]
fn a_turn_has_helpers_of_its_own_and_goes_on_with_its_own_conversation() {
    let (p, mut s, agent) = Place::new("own");
    // they take none of the owner's slots
    s.max_jobs = 1;
    p.plan(&[
        (1, json!({"task": "look"})),
        (2, json!({"task": "WRITE it", "edit": true})),
        (3, json!({"task": "look", "name": "nobody"})),
    ]);
    let id = turn(&mut s, agent);
    let said = s.job(id).unwrap().reply();
    assert!(said.contains("[1 ok:true,text:found by"), "{said}");
    assert!(
        said.contains("[2 ok:true,text:wrote it]") && said.contains("there is no agent nobody here"),
        "{said}"
    );
    assert_eq!(s.jobs.len(), 3);
    for (job, title) in s.jobs[1..].iter().zip(["look", "WRITE it"]) {
        assert!(job.helper.is_some() && job.asked_by.as_ref().unwrap().0 == id);
        assert!(job.kind == Kind::Agent { agent, write: true } && job.worktree.is_none());
        assert_eq!((job.title.as_str(), &job.status), (title, &Status::Done));
        // what it says is its report, not among the owner's lines
        assert!(job.fresh.is_empty() && !job.reply().is_empty() && job.tokens_so_far() > 0);
    }
    assert!(s.jobs[0].log.iter().any(|l| l.contains("helper #2 is done")));
    // its edits are the turn's, for the last line and /undo
    assert_eq!(s.job(id).unwrap().changed, ["made.txt"]);
    s.undo_all().unwrap();
    assert!(!p.0.join("repo/made.txt").exists());

    let started = p.helpers();
    assert!(
        started
            .iter()
            .all(|a| !a.contains("--resume") && !a.contains("--helpers"))
    );
    let look = started
        .iter()
        .find(|a| a.contains("--permission-prompts\nnone"))
        .unwrap();
    assert!(!look.contains("--asked") && !look.contains("--edit"), "{look}");
    assert!(started.iter().any(|a| a.contains("--asked") && a.contains("--edit")));
}

#[test]
fn more_than_four_wait_their_turn_and_one_can_be_asked_more() {
    let (p, mut s, agent) = Place::new("more");
    let many: Vec<_> = (1..=6).map(|n| (n, json!({"task": format!("look {n}")}))).collect();
    p.plan(&many);
    let id = turn(&mut s, agent);
    let said = s.job(id).unwrap().reply();
    assert_eq!(said.matches("ok:true").count(), 6, "{said}");
    let log = fs::read_to_string(p.0.join("bin/at-work")).unwrap();
    let (mut now, mut most) = (0i32, 0);
    for line in log.lines() {
        now += if line == "in" { 1 } else { -1 };
        most = most.max(now);
    }
    assert!((2..=4).contains(&most), "{most} at once");

    // the next turn asks the first one more, and it knows what it did
    let first = p.helpers().len();
    p.plan(&[
        (9, json!({"task": "and then?", "after": 1})),
        (10, json!({"task": "x", "after": 77})),
    ]);
    let id = turn(&mut s, agent);
    let said = s.job(id).unwrap().reply();
    assert!(
        said.contains("[9 ok:true") && said.contains("@77 is no helper of yours"),
        "{said}"
    );
    let started = p.helpers();
    assert_eq!(started.len(), first + 1);
    let went_on = started.iter().filter(|a| a.contains("--resume\ns-")).count();
    assert_eq!(went_on, 1);
}

#[test]
fn a_helper_ends_with_the_turn_that_asked_and_an_owner_can_stop_it() {
    let (p, mut s, agent) = Place::new("ends");
    p.plan(&[(1, json!({"task": "SLOW"})), (2, json!({"task": "look"}))]);
    let id = s.launch_agent(agent, false, "Do the work.").unwrap();
    let slow = p.0.join("bin/slow");
    pump(&mut s, "no helper started", |_| slow.exists());
    let helper = s.jobs.iter().find(|j| j.title == "SLOW").unwrap().id;
    s.kill(helper).unwrap();
    pump(&mut s, "the turn did not go on", |s| !s.job(id).unwrap().running());
    let said = s.job(id).unwrap().reply();
    assert!(said.contains("[1 ok:false,text:the owner stopped it]"), "{said}");

    fs::remove_file(&slow).unwrap();
    p.plan(&[(3, json!({"task": "SLOW"}))]);
    let id = s.launch_agent(agent, false, "Do more.").unwrap();
    pump(&mut s, "no helper started", |_| slow.exists());
    fs::write(p.0.join("bin/enough"), "").unwrap();
    pump(&mut s, "the turn did not end", |s| !s.job(id).unwrap().running());
    pump(&mut s, "its helper goes on", |s| s.running() == 0);
    assert_eq!(s.jobs.last().unwrap().status, Status::Cancelled);
}

#[test]
fn helpers_only_look_in_a_turn_that_only_reads() {
    let (p, mut s, agent) = Place::new("reads");
    s.mode = Mode::Read;
    p.plan(&[
        (1, json!({"task": "WRITE", "edit": true})),
        (2, json!({"task": "look"})),
    ]);
    let id = turn(&mut s, agent);
    let said = s.job(id).unwrap().reply();
    assert!(
        said.contains("this turn only reads") && said.contains("[2 ok:true"),
        "{said}"
    );
    assert!(!p.0.join("repo/made.txt").exists());
}

/// Runs steps with the state an agent's tool has in this session, as its server would.
fn steps(s: &Session, agent: &str, steps: &str) -> String {
    let done = std::process::Command::new(env!("CARGO_BIN_EXE_ringo"))
        .args(["do", "--run", "--state"])
        .arg(s.dir.join("native").join(agent))
        .args(["--owner", &std::process::id().to_string()])
        .arg(steps)
        .current_dir(&s.repo)
        .output()
        .unwrap();
    String::from_utf8(done.stdout).unwrap()
}

#[test]
fn the_owner_sees_and_stops_what_runs_in_the_background() {
    let (_p, mut s, _) = Place::new("behind");
    steps(&s, "claude", "start echo up; sleep 60");
    steps(&s, "codex", "start sleep 61");
    pump(&mut s, "they are not seen", |s| s.background().len() == 2);
    let names: Vec<String> = s.background().iter().map(|b| b.name()).collect();
    assert_eq!(names, ["claude@1", "codex@1"]);
    let claude = Agent::from_name("claude");
    assert!(s.stop_behind(None, 1).unwrap_err().contains("claude@1 or codex@1"));
    assert!(s.show_behind(claude, 1).unwrap().ends_with("up"));
    s.stop_behind(claude, 1).unwrap();
    pump(&mut s, "it goes on", |s| s.background().len() == 1);
    let news = s.background_news();
    assert!(
        news.len() == 1 && news[0].contains("claude@1 is over: echo up; sleep 60 · stopped"),
        "{news:?}"
    );
    // one whose agent was told is not told of again
    assert!(steps(&s, "codex", "stop @1").contains("stopped @1"));
    pump(&mut s, "it goes on", |s| s.background().is_empty());
    assert!(s.background_news().is_empty() && s.stop_behind(None, 1).is_err());
    assert!(s.show_behind(claude, 9).is_err());
}

/// A specialist whose file lists its own tools keeps those, so what it changes would not go through Ringo.
#[test]
fn a_helper_that_edits_has_to_work_through_ringos_tool() {
    let (p, mut s, agent) = Place::new("own-tools");
    let file = p.0.join("own.md");
    fs::write(&file, "---\nname: own\ntools: Read, Bash\n---\nYou look closely.\n").unwrap();
    let entry = json!({"name": "helper-own-tools", "adapter": "claude", "read": true, "instructions": file});
    let own = Agent::register(Spec::from_json(&entry, true).unwrap()).unwrap();
    s.programs.insert(own, p.0.join("bin/claude"));
    s.peers = vec![agent, own];
    p.plan(&[
        (1, json!({"task": "WRITE it", "edit": true, "name": "helper-own-tools"})),
        (2, json!({"task": "look", "name": "helper-own-tools"})),
    ]);
    let id = turn(&mut s, agent);
    let said = s.job(id).unwrap().reply();
    assert!(
        said.contains("does not work through Ringo's tool") && said.contains("[2 ok:true"),
        "{said}"
    );
    assert!(!p.0.join("repo/made.txt").exists());
}
