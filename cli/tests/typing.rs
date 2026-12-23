//! Typing into programs that run (`start`, `term`, `type`, `press`), with the real program and real terminals.
#![cfg(unix)]

use ringo_cli::workbench::cage::Access;
use ringo_cli::workbench::gate;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

struct Bench {
    dir: PathBuf,
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl Bench {
    fn new(tag: &str, access: Option<&Access>) -> Self {
        // a sandbox leaves temporary folders open
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("ringo-typing-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("repo")).unwrap();
        let dir = fs::canonicalize(dir).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ringo"));
        cmd.args(["do", "--mcp", "--edit", "--run", "--asked", "--owner"])
            .arg(std::process::id().to_string())
            .arg("--repo")
            .arg(dir.join("repo"))
            .arg("--state")
            .arg(dir.join("state"))
            .env("RINGO_HOME", dir.join("home"))
            .env("PS1", "$ ")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        if let Some(access) = access {
            fs::write(dir.join("access.json"), serde_json::to_vec(access).unwrap()).unwrap();
            cmd.arg("--sandbox").arg(dir.join("access.json"));
        }
        let mut child = cmd.spawn().unwrap();
        let input = child.stdin.take();
        let output = BufReader::new(child.stdout.take().unwrap());
        Self {
            dir,
            child,
            input,
            output,
        }
    }

    fn call(&mut self, steps: &str) -> String {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": "do", "arguments": {"steps": steps}}});
        writeln!(self.input.as_mut().unwrap(), "{call}").unwrap();
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        reply["result"]["content"][0]["text"].as_str().unwrap().to_string()
    }

    fn there(&self, name: &str) -> String {
        fs::read_to_string(self.dir.join("repo").join(name)).unwrap_or_default()
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        drop(self.input.take());
        let _ = self.child.wait();
        // what still runs is stopped before its folder goes
        for kept in ringo_cli::workbench::kept::Kept::all(&self.dir.join("state")) {
            kept.stop();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn has(text: &str, all: &[&str]) {
    for part in all {
        assert!(text.contains(part), "{part:?} is not in:\n{text}");
    }
}

fn python() -> bool {
    Command::new("python3")
        .arg("-c")
        .arg("1")
        .output()
        .is_ok_and(|o| o.status.success())
}

#[test]
fn lines_go_into_a_started_program_and_its_answers_come_back() {
    let mut b = Bench::new("pipe", None);
    let ask = "start echo name?; read n; echo hello $n; read x; echo got $x; cat > rest; echo bye";
    has(&b.call(ask), &["runs as @1", "name?"]);
    // only what is new is told
    let text = b.call("type Ann O'Neil");
    has(&text, &["== typed Ann O'Neil into @1\n", "hello Ann O'Neil"]);
    assert!(!text.contains("\nname?"), "{text}");
    has(&b.call("type @1   two  spaces"), &["got two spaces"]);
    let text = b.call("type @1 <<END\na $b `c`\n  indented\nEND\npress ctrl-d");
    has(&text, &["bye", "exit 0"]);
    assert_eq!(b.there("rest"), "a $b `c`\n  indented\n");
    // and what cannot be typed into says why
    has(&b.call("type x"), &["nothing runs that takes input"]);
    has(&b.call("start cat\nstart cat"), &["@2", "@3"]);
    has(&b.call("type x"), &["which one? @2 cat, @3 cat"]);
    has(&b.call("press @2 up"), &["has no terminal, so up means nothing"]);
    has(&b.call("type @2 x"), &["== typed x into @2", "\nx\n"]);
    has(
        &b.call("press @2 ctrl-c"),
        &["== pressed ctrl-c into @2\n== @2 cat", "ended by a signal"],
    );
    has(&b.call("type @9 x"), &["no saved output @9"]);
    has(&b.call("press @3 hello"), &["`hello` is no key"]);
}

#[test]
fn what_is_typed_gets_where_it_was_meant_to_or_that_is_said() {
    let mut b = Bench::new("where", None);
    has(&b.call("start cat"), &["runs as @1"]);
    // the one started last is over, so nothing goes into the older one
    let text = b.call("start true\ntype rm -rf x");
    has(&text, &["@2"]);
    assert!(!text.contains("typed"), "{text}");
    let text = b.call("wait @1 1");
    assert!(!text.contains("rm -rf x"), "{text}");
    // a program that closed its input takes nothing
    has(&b.call("start exec 0<&-; sleep 30"), &["runs as @3"]);
    has(
        &b.call("type @3 hello"),
        &["== typed hello into @3 · not all of it got there"],
    );
    has(&b.call("type @3 again"), &["takes no more"]);
    // the names of what is typed are times, and the clock may be set back
    has(&b.call("type @1 one"), &["\none\n"]);
    let typed = b.dir.join("state/kept/1/typed");
    fs::write(typed.join("part"), json!({"Text": "earlier"}).to_string()).unwrap();
    fs::rename(typed.join("part"), typed.join("00000000000000000001")).unwrap();
    has(&b.call("wait @1 for earlier"), &["\nearlier\n"]);
    // a pipe shows nothing of what goes into it, so what it asks for says whether it is a secret
    has(
        &b.call("start printf 'Password: '; read p; echo ${#p}; sleep 30"),
        &["Password:"],
    );
    let text = b.call("type @4 hunter2");
    has(&text, &["== typed into @4\n", "Password: 7"]);
    assert!(!text.contains("hunter2"), "{text}");
}

#[test]
fn a_program_in_a_terminal_is_talked_to_as_a_person_would() {
    if !python() {
        return;
    }
    let mut b = Bench::new("python", None);
    has(&b.call("term python3 -q"), &["== term python3 -q · runs as @1", ">>>"]);
    let text = b.call("type 6 * 7\ntype import sys; print(sys.stdin.isatty(), sys.stdout.isatty())");
    has(&text, &["6 * 7", "\n42\n", "True True"]);
    assert_eq!(text.matches("42").count(), 1, "{text}");
    let text = b.call("type <<END\nfor i in range(3):\n    print('row', i)\n\nEND");
    has(&text, &["row 0", "row 2"]);
    // a line longer than a terminal takes at once
    let long = "x".repeat(5000);
    has(&b.call(&format!("type print(len('{long}'))")), &["5000"]);
    has(
        &b.call("type import time; time.sleep(60)\npress ctrl-c"),
        &["KeyboardInterrupt"],
    );
    has(&b.call("type exit()"), &["exit 0"]);
}

#[test]
fn long_lines_and_hidden_ones_get_through_a_plain_terminal() {
    let mut b = Bench::new("lines", None);
    let long = "é".repeat(3000);
    b.call("term cat > f; stty -echo; read secret; echo ${#secret}");
    let text = b.call(&format!("type {long}\npress enter ctrl-d"));
    has(&text, &["é"]);
    assert_eq!(b.there("f"), format!("{long}\n\n"));
    let text = b.call("type hunter2");
    has(&text, &["\n7", "exit 0"]);
    assert!(!text.contains("hunter2"), "{text}");
    // also when it stands on the screen by chance, or comes after what was shown
    b.call("term printf 'secret word: '; stty -echo; read s; echo; echo ${#s}; sleep 30");
    has(&b.call("type secret"), &["== typed into @2", "\n6"]);
    b.call("term printf 'name: '; read n; stty -echo; printf 'code: '; read s; echo; echo ${#s}; sleep 30");
    has(&b.call("press @3 m e enter 7 4 1 1 enter"), &["== pressed into @3"]);
}

/// A menu as many programs draw one: it hides the cursor, takes the other screen and marks the choice.
const MENU: &str = r#"
import os, sys, termios, tty
items = ["apple", "pear", "plum", "fig", "date"]
old = termios.tcgetattr(0)
tty.setraw(0)
sys.stdout.write("\x1b[?1049h\x1b[?25l")
at = 0
while True:
    sys.stdout.write("\x1b[HPick a fruit\r\n")
    for i, item in enumerate(items):
        sys.stdout.write(("\x1b[7m%s\x1b[27m" if i == at else "%s") % item + "\x1b[K\r\n")
    sys.stdout.flush()
    key = os.read(0, 16)
    if key == b"\x1b[B": at += 1
    elif key == b"\x1b[A": at -= 1
    elif key == b"\r": break
sys.stdout.write("\x1b[?1049l")
termios.tcsetattr(0, termios.TCSADRAIN, old)
print("picked", items[at])
"#;

#[test]
fn a_menu_that_fills_the_screen_is_seen_and_steered() {
    if !python() {
        return;
    }
    let mut b = Bench::new("menu", None);
    fs::write(b.dir.join("repo/menu.py"), MENU).unwrap();
    let text = b.call("term python3 menu.py");
    has(
        &text,
        &["(its screen, cursor", "Pick a fruit\n⟦apple⟧\npear\nplum\nfig\ndate"],
    );
    let text = b.call("press down");
    has(&text, &["rows of its screen that changed", "2: apple\n3: ⟦pear⟧"]);
    assert!(!text.contains("plum"), "{text}");
    // keys come one at a time, as this program reads them
    has(&b.call("press down*2 up enter"), &["picked plum", "exit 0"]);
}

#[test]
fn a_shell_in_a_terminal_keeps_its_state_and_ends_with_all_it_started() {
    let mut b = Bench::new("shell", None);
    b.call("term bash --norc --noprofile -i");
    has(
        &b.call("type mkdir sub; cd sub; X=5\ntype echo $X $PWD > ../f; cat ../f"),
        &["5 ", "repo/sub"],
    );
    // a job in the background has a group of its own, and is still this command's
    b.call("type sleep 300 & echo $! > ../pid");
    let pid: i32 = b.there("pid").trim().parse().unwrap();
    has(&b.call("stop"), &["== stopped @1 bash"]);
    // SAFETY: signal 0 only asks.
    assert_ne!(unsafe { libc::kill(pid, 0) }, 0);
    has(&b.call("type echo"), &["nothing runs that takes input"]);
}

#[test]
fn a_question_to_the_terminal_is_answered() {
    if !python() {
        return;
    }
    let mut b = Bench::new("query", None);
    let ask = "import sys,tty,os\ntty.setraw(0)\nsys.stdout.write('ab\\x1b[6n')\nsys.stdout.flush()\nprint(repr(os.read(0,20)))";
    fs::write(b.dir.join("repo/ask.py"), ask).unwrap();
    has(&b.call("term python3 ask.py"), &["b'\\x1b[1;3R'"]);
}

fn edits() -> Access {
    Access {
        edit: true,
        unasked: true,
        ..Default::default()
    }
}

#[test]
fn typing_goes_no_further_than_the_program_was_let_and_the_turn_is() {
    if !ringo_cli::workbench::cage::available() {
        return;
    }
    let mut b = Bench::new("held", Some(&edits()));
    let mode = |b: &Bench, access: &Access| {
        fs::write(b.dir.join("access.json"), serde_json::to_vec(access).unwrap()).unwrap();
    };
    // in the sandbox it needs nobody's yes, and what is typed is held as the program is
    has(&b.call("term bash --norc --noprofile -i"), &["runs as @1"]);
    let text = b.call("type echo here > f && cat f; echo x > ../out || echo re''fused");
    has(&text, &["here", "refused"]);
    assert!(!b.dir.join("out").exists());
    // a program that asks on the terminal itself gets its answer there
    has(
        &b.call("type read -p 'sure? ' y < /dev/tty; echo \"<$y>\"\ntype yes"),
        &["sure?", "<yes>"],
    );
    // one that runs free is typed into only with the owner's yes
    let free = "term! bash --norc --noprofile -i";
    gate::allow(&b.dir.join("state"), free).unwrap();
    has(&b.call(free), &["runs as @2"]);
    has(&b.call("type @2 echo no"), &["it needs the owner's yes"]);
    gate::allow(&b.dir.join("state"), "type @2 echo yes").unwrap();
    has(&b.call("type @2 echo yes"), &["\nyes\n"]);
    // so is one started when more was allowed than now
    mode(&b, &Access { net: true, ..edits() });
    b.call("start cat");
    has(&b.call("type @3 a"), &["\na\n"]);
    mode(&b, &edits());
    has(&b.call("type @3 b"), &["it needs the owner's yes"]);
    // a turn that only looks types into nothing that writes, and may still end it
    mode(&b, &Access::default());
    has(&b.call("type @1 echo"), &["only looks"]);
    has(&b.call("press @3 ctrl-c"), &["== @3 cat", "ended by a signal"]);
    b.call("term bash --norc --noprofile -i");
    has(&b.call("type echo z > g || echo closed"), &["which one?"]);
    has(&b.call("type @4 echo z > g || echo clo''sed"), &["closed"]);
    assert_eq!(b.there("g"), "");
}
