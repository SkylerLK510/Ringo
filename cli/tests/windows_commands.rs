//! Commands that outlive a call and typing into them on Windows, with the real program. Whether a program still runs is
//! seen by what it goes on writing: the number a Unix shell there gives for itself is not the system's.
#![cfg(windows)]

use ringo_cli::workbench::helper;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

struct Place(PathBuf);

impl Place {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("ringo-windows-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("repo")).unwrap();
        Self(dir)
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
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (input, output) = (child.stdin.take(), child.stdout.take().map(BufReader::new));
        Server { child, input, output }
    }

    fn size(&self, name: &str) -> u64 {
        fs::metadata(self.0.join("repo").join(name)).map_or(0, |m| m.len())
    }

    /// Whether something still writes to this file.
    fn beats(&self, name: &str) -> bool {
        let before = self.size(name);
        std::thread::sleep(Duration::from_millis(1500));
        self.size(name) > before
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
    let until = Instant::now() + Duration::from_secs(30);
    while !f() {
        assert!(Instant::now() < until, "{what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

const BEAT: &str = "while true; do echo tick >> beat; sleep 0.2; done";

#[test]
fn a_started_command_goes_on_past_the_server_and_stop_ends_it_with_what_it_started() {
    let p = Place::new("start");
    let mut s = p.server(&[]);
    has(&s.call("run echo it is; exit 3"), &["exit 3", "it is"]);
    let text = s.call(&format!("start echo up; ({BEAT}) & wait"));
    has(&text, &["runs as @", "up"]);
    s.close();
    soon("it did not go on", || p.beats("beat"));
    let mut s = p.server(&[]);
    has(&s.call("show ."), &["beat"]);
    has(&s.call("stop"), &["== stopped @"]);
    assert!(!p.beats("beat"), "what it started outlived it");
    has(&s.call("stop"), &["nothing runs in the background"]);
    s.close();
}

#[test]
fn what_is_typed_reaches_a_program_and_ctrl_c_ends_it() {
    let p = Place::new("type");
    let mut s = p.server(&[]);
    let text = s.call("start echo name?; while read -r a; do echo \"hello $a\"; done; echo no more; sleep 60");
    has(&text, &["runs as @1", "name?"]);
    has(&s.call("type @1 Ada"), &["hello Ada"]);
    has(&s.call("type Bo"), &["hello Bo"]);
    has(&s.call("press ctrl-d"), &["no more"]);
    s.call("stop");

    // a program that does as most do with ctrl-c, and the shell that waits for it
    let program = std::path::absolute(env!("CARGO_BIN_EXE_ringo"))
        .unwrap()
        .display()
        .to_string()
        .replace('\\', "/");
    let text = s.call(&format!("start '{program}' do --mcp --repo .; echo it ended"));
    has(&text, &["runs as @2", "nothing printed yet"]);
    let text = s.call("press @2 ctrl-c") + &s.call("wait @2 20");
    has(&text, &["== @2 ", "· exit "]);
    has(&s.call("term echo x"), &["term"]);
    s.close();
}

#[test]
fn a_run_ends_with_its_call_and_a_started_command_with_its_owner() {
    let p = Place::new("ends");
    let mut s = p.server(&[]);
    s.send(&format!("run {BEAT}"));
    soon("the command did not start", || p.size("beat") > 0);
    s.child.kill().unwrap(); // the agent's CLI is stopped while its call runs
    s.child.wait().unwrap();
    soon("it outlived the call", || !p.beats("beat"));

    // a program that waits for its input to end
    let mut owner = Command::new(env!("CARGO_BIN_EXE_ringo"))
        .args(["do", "--mcp", "--repo"])
        .arg(p.0.join("repo"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut s = p.server(&["--owner", &owner.id().to_string()]);
    has(
        &s.call(&format!("start {}", BEAT.replace("beat", "owned"))),
        &["runs as @"],
    );
    soon("it did not start", || p.beats("owned"));
    owner.kill().unwrap();
    owner.wait().unwrap();
    soon("it outlived its owner", || !p.beats("owned"));
    s.close();
}

#[test]
fn a_helper_is_asked_waited_for_and_withdrawn() {
    let p = Place::new("helper");
    let tasks = helper::folder(&p.0.join("state"));
    let mut s = p.server(&["--helpers", "claude,codex"]);
    let shell = std::thread::spawn({
        let tasks = tasks.clone();
        move || {
            soon("no task came", || !helper::waiting(&tasks).is_empty());
            let n = helper::waiting(&tasks)[0];
            let task = helper::take(&tasks, n).unwrap();
            let part = tasks.join("part");
            fs::write(&part, json!({"ok": true, "text": "found it"}).to_string()).unwrap();
            fs::rename(&part, helper::answer_file(&tasks, n)).unwrap();
            task
        }
    });
    has(&s.call("agent @codex look into it"), &["· done", "found it"]);
    let task = shell.join().unwrap();
    assert_eq!(
        (task.task.as_str(), task.name.as_deref()),
        ("look into it", Some("codex"))
    );
    s.call("start agent never mind");
    has(&s.call("stop"), &["== stopped @2 agent never mind"]);
    assert!(helper::waiting(&tasks).is_empty());
    s.close();
}
