//! Commands that outlive a call (`start`, `wait`, `stop`, and a `run` that takes long), with the real program: its
//! server is spoken to as an agent's CLI would, and ended as one ends between turns.
#![cfg(unix)]

use ringo_cli::workbench::helper;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

struct Place(PathBuf);

impl Place {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("ringo-kept-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for sub in ["repo", "home"] {
            fs::create_dir_all(dir.join(sub)).unwrap();
        }
        Self(fs::canonicalize(dir).unwrap())
    }

    fn server(&self, more: &[&str]) -> Server {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ringo"))
            .args(["do", "--mcp", "--edit", "--run", "--asked", "--owner"])
            .arg(std::process::id().to_string())
            .arg("--repo")
            .arg(self.0.join("repo"))
            .arg("--state")
            .arg(self.0.join("state"))
            .args(more)
            .env("RINGO_HOME", self.0.join("home"))
            .env("RINGO_RELEASE_HOME", self.0.join("home"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (input, output) = (child.stdin.take(), child.stdout.take().map(BufReader::new));
        Server { child, input, output }
    }

    fn there(&self, name: &str) -> bool {
        self.0.join("repo").join(name).exists()
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Server {
    child: Child,
    input: Option<ChildStdin>,
    output: Option<BufReader<ChildStdout>>,
}

impl Server {
    fn send(&mut self, steps: &str) {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": "do", "arguments": {"steps": steps}}});
        writeln!(self.input.as_mut().unwrap(), "{call}").unwrap();
    }

    fn call(&mut self, steps: &str) -> String {
        self.send(steps);
        let mut line = String::new();
        self.output.as_mut().unwrap().read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        reply["result"]["content"][0]["text"].as_str().unwrap().to_string()
    }

    /// Ends as it does when the agent's CLI goes away.
    fn close(mut self) {
        drop(self.input.take());
        self.child.wait().unwrap();
    }
}

fn has(text: &str, all: &[&str]) {
    for part in all {
        assert!(text.contains(part), "{part:?} is not in:\n{text}");
    }
}

fn soon(what: &str, f: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(15);
    while !f() {
        assert!(Instant::now() < until, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether the process whose number a command wrote to this file is there.
fn lives(path: &Path) -> bool {
    let pid: i32 = fs::read_to_string(path).unwrap().trim().parse().unwrap();
    // SAFETY: signal 0 only asks.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[test]
fn a_started_command_goes_on_past_the_server_and_is_waited_for_and_told_of_once() {
    let p = Place::new("start");
    let mut s = p.server(&[]);
    let text = s.call("start echo up; while [ ! -e go ]; do sleep 0.05; done; echo went; exit 3\nshow .");
    has(&text, &["== start echo up", "runs as @1", "\nup\n"]);
    // it goes on with the next server, as the agent's CLI may be another one next turn
    s.close();
    let mut s = p.server(&[]);
    let text = s.call("show @1\nwait @1 0");
    has(&text, &["up", "still runs after"]);
    assert!(!text.contains("is over"), "{text}");
    let text = s.call("write go <<END\nEND\nwait @1 for went\nwait");
    has(&text, &["exit 3", "went"]);
    // told once; its output stays under its number
    let text = s.call("show @1");
    has(&text, &["up", "went"]);
    assert!(!text.contains("is over"), "{text}");
    has(&s.call("wait @1"), &["@1 is over and was told of"]);
    has(&s.call("wait @9"), &["no saved output @9"]);
    has(&s.call("stop"), &["nothing runs in the background"]);
    s.close();
}

#[test]
fn a_run_that_takes_long_goes_on_in_the_background_and_holds_back_what_follows() {
    let p = Place::new("long");
    let mut s = p.server(&["--timeout", "1"]);
    let text = s.call("run echo one; sleep 2.5; echo two; touch done\nrun touch after\nwrite b <<END\nx\nEND");
    has(
        &text,
        &[
            "still runs after 1s",
            "@1",
            "\none\n",
            "not run, because @1 above still runs",
            "== wrote b",
        ],
    );
    assert!(!p.there("done") && !p.there("after"));
    let text = s.call("wait @1 60");
    has(&text, &["exit 0", "two", "it changed done"]);
    // a command that is over in time is told as it always was
    let text = s.call("run echo a; false | cat");
    has(&text, &["== run echo a", "`false` failed with exit 1", "\na\n"]);
    assert!(!text.contains('@'), "{text}");
    s.close();
}

#[test]
fn what_ended_in_the_background_is_told_with_the_next_call_whatever_it_is() {
    let p = Place::new("news");
    let mut s = p.server(&[]);
    s.call("start sleep 1.4; echo bye; exit 7");
    soon("it did not end", || p.0.join("state/kept/1/end.json").exists());
    std::thread::sleep(Duration::from_millis(100));
    has(&s.call("show ."), &["== @1 is over: sleep 1.4", "exit 7", "(show @1)"]);
    let text = s.call("show .");
    assert!(!text.contains("@1"), "{text}");
    has(&s.call("show @1"), &["bye"]);
    // one that fails at once is told so by the step that started it
    has(
        &s.call("start echo no such port >&2; exit 1"),
        &["== start echo no such", "exit 1", "no such port"],
    );
    s.close();
}

/// What ended meanwhile is news beside a failed call, not another outcome of it.
#[test]
fn news_from_the_background_does_not_hide_a_repeated_failure() {
    let p = Place::new("retry");
    let mut s = p.server(&["--uses", "test"]);
    s.call("start while [ ! -e go ]; do sleep 0.05; done; echo bye");
    let first = s.call("show gone.rs");
    assert!(!first.contains("is over"), "{first}");
    fs::write(p.0.join("repo/go"), "").unwrap();
    soon("it did not end", || p.0.join("state/kept/1/end.json").exists());
    std::thread::sleep(Duration::from_millis(100));
    let again = s.call("show gone.rs");
    has(&again, &[&first, "== @1 is over"]);
    s.close();
    let log = fs::read_to_string(p.0.join("home/native-uses.jsonl")).unwrap();
    let repeated: Vec<bool> = log
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap()["repeated_failure"] == true)
        .collect();
    assert_eq!(repeated, [false, false, true], "{log}");
}

#[test]
fn stop_ends_a_command_with_what_it_started_and_says_what_it_had_printed() {
    let p = Place::new("stop");
    let mut s = p.server(&[]);
    s.call("start echo $$ > pid; sleep 300 & echo $! > child; echo ready; wait");
    assert!(lives(&p.0.join("repo/pid")) && lives(&p.0.join("repo/child")));
    has(&s.call("stop @1"), &["== stopped @1 echo $$ > pid"]);
    assert!(!lives(&p.0.join("repo/pid")) && !lives(&p.0.join("repo/child")));
    // a program that will not end when asked is ended all the same
    s.call("start trap '' TERM; echo $$ > pid; while true; do sleep 0.1; done");
    has(&s.call("stop"), &["== stopped @2"]);
    assert!(!lives(&p.0.join("repo/pid")));
    s.close();
}

#[test]
fn a_server_a_command_leaves_behind_is_kept_too_and_can_be_stopped() {
    let p = Place::new("left");
    let mut s = p.server(&[]);
    let text = s.call("run (while true; do echo tick; sleep 0.1; done) & echo $! > pid; echo on");
    has(&text, &["exit 0", "what it started still runs, as @1"]);
    s.close();
    assert!(lives(&p.0.join("repo/pid")));
    let mut s = p.server(&[]);
    let text = s.call("show @1");
    has(&text, &["on", "tick"]);
    assert!(!text.contains("is over"), "{text}");
    has(&s.call("stop @1"), &["== stopped @1"]);
    assert!(!lives(&p.0.join("repo/pid")));
    // one that writes elsewhere is no less there
    let text = s.call("run (while true; do date; sleep 0.1; done) > log 2>&1 & echo $! > pid; echo on");
    has(&text, &["exit 0", "\non\n", "what it started still runs, as @2"]);
    assert!(lives(&p.0.join("repo/pid")));
    has(&s.call("stop @2"), &["== stopped @2"]);
    assert!(!lives(&p.0.join("repo/pid")));
    // and one that ends by itself is nothing to tell of
    let text = s.call("run (sleep 0.1) > log 2>&1 & echo on");
    assert!(!text.contains("still runs"), "{text}");
    s.close();
}

#[test]
fn no_more_than_twelve_go_on_and_none_without_somebody_to_end_with() {
    let p = Place::new("most");
    // twelve that run already, as far as anybody can tell: each has its lock held
    let kept = p.0.join("state/kept");
    let held: Vec<fs::File> = (101..=112)
        .map(|n| {
            let dir = kept.join(n.to_string());
            fs::create_dir_all(&dir).unwrap();
            let lock = fs::File::create(dir.join("lock")).unwrap();
            lock.lock().unwrap();
            let job = json!({"command": "x", "cwd": "/", "wrap": [], "owner": null, "open_input": true, "mark": "",
                             "started": 0});
            fs::write(dir.join("job.json"), job.to_string()).unwrap();
            lock
        })
        .collect();
    let mut s = p.server(&["--timeout", "1"]);
    let full = "12 commands run in the background already";
    has(&s.call("start sleep 60"), &[full]);
    let text = s.call("run echo $$ > pid; sleep 60");
    has(&text, &["stopped after 1s", full]);
    assert!(!lives(&p.0.join("repo/pid")));
    drop(held);
    fs::remove_dir_all(&kept).unwrap();
    // no number of seconds is too large to wait
    has(&s.call("start echo up; sleep 1.5"), &["runs as @2", "up"]);
    has(&s.call(&format!("wait @2 {}", u64::MAX)), &["exit 0"]);
    s.close();

    // on its own there is nobody to stop it later, so it ends with the call
    let out = Command::new(env!("CARGO_BIN_EXE_ringo"))
        .args(["do", "--run", "--timeout", "1", "--repo"])
        .arg(p.0.join("repo"))
        .arg("--state")
        .arg(p.0.join("alone"))
        .arg("run echo $$ > pid; sleep 60")
        .env("RINGO_HOME", p.0.join("home"))
        .output()
        .unwrap();
    has(&String::from_utf8_lossy(&out.stdout), &["killed after 1s"]);
    assert!(!lives(&p.0.join("repo/pid")));
}

#[test]
fn a_command_that_is_waited_for_ends_with_the_call_and_a_started_one_with_its_owner() {
    let p = Place::new("ends");
    let mut s = p.server(&[]);
    s.send("run echo $$ > pid; sleep 300");
    soon("the command did not start", || {
        fs::read_to_string(p.0.join("repo/pid")).is_ok_and(|t| t.ends_with('\n'))
    });
    // the agent's CLI is stopped while its call runs
    s.child.kill().unwrap();
    s.child.wait().unwrap();
    soon("it outlived the call", || !lives(&p.0.join("repo/pid")));

    let mut owner = Command::new("sleep").arg("300").spawn().unwrap();
    let mut s = p.server(&["--owner", &owner.id().to_string()]);
    let text = s.call("start echo $$ > owned; sleep 300");
    has(
        &text,
        &["runs as @2", "@1 is over", "stopped with the call that started it"],
    );
    owner.kill().unwrap();
    owner.wait().unwrap();
    soon("it outlived its owner", || !lives(&p.0.join("repo/owned")));
    soon("its end is not noted", || p.0.join("state/kept/2/end.json").exists());
    std::thread::sleep(Duration::from_millis(100));
    has(&s.call("show ."), &["@2 is over", "stopped when Ringo closed"]);
    s.close();
}

#[test]
fn a_started_program_has_an_open_input_and_a_long_output_keeps_its_two_ends() {
    let p = Place::new("io");
    let mut s = p.server(&[]);
    // `cat` ends where its input does
    has(&s.call("start cat"), &["runs as @1", "nothing printed yet"]);
    has(&s.call("stop @1"), &["== stopped @1 cat"]);
    let text = s.call("run echo first; head -c 40000000 /dev/zero | tr '\\0' x | fold -w 4000; echo last; exit 3");
    has(&text, &["exit 3", "first", "last", "lines saved as @2"]);
    has(&s.call("find bytes were left out in @2"), &["bytes were left out here"]);
    s.close();
}

#[test]
fn commands_run_through_the_sandbox_they_were_given() {
    let p = Place::new("wrap");
    let mut s = p.server(&["--wrap", r#"["/usr/bin/env", "WRAPPED=yes"]"#]);
    has(&s.call("run echo it is $WRAPPED"), &["it is yes"]);
    has(&s.call("start echo it is $WRAPPED; sleep 60"), &["it is yes"]);
    s.call("stop");
    s.close();
}

/// Answers the next tasks as Ringo's shell would, and returns them.
fn serve(dir: PathBuf, tasks: usize, answer: impl Fn(&helper::Task) -> (bool, String)) -> Vec<(u32, helper::Task)> {
    let (mut done, until) = (Vec::new(), Instant::now() + Duration::from_secs(20));
    while done.len() < tasks && Instant::now() < until {
        // all of them first: those side by side have to be there at once
        if helper::waiting(&dir).len() + done.len() < tasks {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        for n in helper::waiting(&dir) {
            let task = helper::take(&dir, n).unwrap();
            let (ok, text) = answer(&task);
            // whole at once, as Ringo does: a report half written would be taken for one
            let part = dir.join("part");
            fs::write(&part, json!({"ok": ok, "text": text}).to_string()).unwrap();
            fs::rename(&part, helper::answer_file(&dir, n)).unwrap();
            done.push((n, task));
        }
    }
    done
}

#[test]
fn helpers_side_by_side_work_at_once_and_their_reports_come_back_whole() {
    let p = Place::new("helpers");
    let tasks = helper::folder(&p.0.join("state"));
    let mut s = p.server(&["--helpers", "claude,codex"]);
    let long = format!("src/a.rs:4 {}", "word ".repeat(100));
    let said = long.clone();
    let shell = std::thread::spawn({
        let tasks = tasks.clone();
        move || {
            serve(tasks, 3, |t| match t.task.as_str() {
                "fail" => (false, "codex could not answer: no".into()),
                _ => (true, format!("{said}\nsecond line on {}", t.task)),
            })
        }
    });
    let text = s.call("agent don't look for \"it\nagent! @codex fail\nagent <<END\nfirst\nlast\nEND\nfind nothing");
    let took = shell.join().unwrap();
    // a report is what was asked for: no line of it is clipped
    has(
        &text,
        &[
            "== @1 agent don't look for \"it · done",
            &long,
            "second line on don't look for \"it",
            "== @2 agent! @codex fail · failed",
            "codex could not answer: no",
            "second line on first\nlast",
        ],
    );
    let codex = &took.iter().find(|(n, _)| *n == 2).unwrap().1;
    assert_eq!((codex.edit, codex.name.as_deref()), (true, Some("codex")));
    has(
        &s.call("agent @grok look"),
        &["!! agent @grok look: there is no @grok here: claude, codex"],
    );
    s.close();

    let mut s = p.server(&[]);
    has(&s.call("agent look"), &["there are no helpers here"]);
    s.close();
}

#[test]
fn a_helper_in_the_background_is_waited_for_asked_more_told_of_and_stopped() {
    let p = Place::new("helper-back");
    let tasks = helper::folder(&p.0.join("state"));
    let mut s = p.server(&["--helpers", "claude"]);
    let text = s.call("start agent look into it\nshow .");
    has(
        &text,
        &["== @1 agent look into it · at work", "wait @1 before you finish"],
    );
    has(&s.call("wait @1 0"), &["still runs after", "no report yet"]);
    serve(tasks.clone(), 1, |_| (true, "found".into()));
    has(&s.call("wait @1"), &["== @1 agent look into it · done", "\nfound\n"]);

    let shell = std::thread::spawn({
        let tasks = tasks.clone();
        move || serve(tasks, 1, |t| (true, format!("more from {:?}", t.after)))
    });
    has(
        &s.call("agent @1 and then"),
        &["== @2 agent @1 and then · done", "more from Some(1)"],
    );
    shell.join().unwrap();

    // one that ends unasked is told with its report: it would be asked for next
    s.call("start agent again");
    serve(tasks.clone(), 1, |_| (true, "again found".into()));
    soon("it did not end", || p.0.join("state/kept/3/end.json").exists());
    std::thread::sleep(Duration::from_millis(100));
    has(&s.call("show ."), &["== @3 agent again · done", "again found"]);

    // stopped before anyone took it, it is withdrawn; stopped after, the shell is told
    s.call("start agent never mind");
    has(&s.call("stop @4"), &["== stopped @4 agent never mind"]);
    assert!(helper::waiting(&tasks).is_empty());
    s.call("start agent never mind");
    helper::take(&tasks, 5).unwrap();
    s.call("stop @5");
    assert!(helper::stopped(&tasks).contains(&5));
    s.close();
}
