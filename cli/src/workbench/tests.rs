//! The engine as a caller meets it: a script in, one bounded text out, and the files as they should be.

use super::*;
use std::fs;

struct Place {
    dir: PathBuf,
    bench: Workbench,
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

const LIB: &str = "\
/// Loads it.
pub fn load(path: &str) -> usize {
    let size = path.len();
    size + 1
}

pub struct Store {
    items: Vec<usize>,
}

impl Store {
    pub fn add(&mut self, n: usize) {
        self.items.push(load(\"x\") + n);
    }
}
";

fn place(name: &str, change: impl FnOnce(&mut Config)) -> Place {
    let dir = std::env::temp_dir().join(format!("ringo-bench-{name}-{}", crate::task::request_id()));
    let root = dir.join("work");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("tests")).unwrap();
    fs::write(root.join("src/lib.rs"), LIB).unwrap();
    fs::write(
        root.join("src/use.rs"),
        "fn go() {\n    let n = crate::load(\"a\"); // load it\n    drop(n);\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("tests/all.rs"),
        "#[test]\nfn loads() {\n    assert_eq!(demo::load(\"\"), 1);\n}\n",
    )
    .unwrap();
    fs::write(root.join("README.md"), "# Demo\n\nCall `load`.\n").unwrap();
    let git = |args: &[&str]| {
        let done = std::process::Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(args)
            .output()
            .unwrap();
        assert!(done.status.success(), "{args:?}: {done:?}");
    };
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "one"]);
    let mut cfg = Config::read_only(root, dir.join("state"));
    cfg.write = true;
    cfg.run = true;
    cfg.timeout = Duration::from_secs(20);
    change(&mut cfg);
    let bench = Workbench::open(cfg).unwrap();
    Place { dir, bench }
}

impl Place {
    fn new(name: &str) -> Self {
        place(name, |_| {})
    }

    fn call(&mut self, script: &str) -> String {
        self.bench.call(script).text
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.dir.join("work").join(path)).unwrap()
    }

    fn put(&self, path: &str, text: &str) {
        let path = self.dir.join("work").join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

fn has(text: &str, all: &[&str]) {
    for part in all {
        assert!(text.contains(part), "no {part:?} in:\n{text}");
    }
}

#[test]
fn one_call_looks_changes_and_proves() {
    let mut p = Place::new("whole");
    let r = p.bench.call(
        "show load\nedit src/lib.rs#load size + 1 ==> size + 2\nafter load <<END\n\npub fn twice(n: usize) -> usize {\n    n * 2\n}\nEND\nrun grep -c twice src/lib.rs\ndiff",
    );
    assert!(!r.failed, "{}", r.text);
    has(
        &r.text,
        &[
            "== src/lib.rs:1-5 load",
            "2 pub fn load(path: &str) -> usize {",
            "used by 13 Store::add, src/use.rs:2 go; 1 in tests",
            "== edited src/lib.rs +5 -1",
            "exit 0",
            "== changed src/lib.rs +5 -1",
        ],
    );
    assert!(
        p.read("src/lib.rs")
            .contains("    size + 2\n}\n\npub fn twice(n: usize) -> usize {\n    n * 2\n}\n\npub struct")
    );
    let root = p.bench.cfg.root.clone();
    assert!(r.events.contains(&Event::Touched(root.join("src/lib.rs"))) && r.events.contains(&Event::Ran));
    assert!(r.events.contains(&Event::Read(root.join("src/lib.rs"))));
}

#[test]
fn a_name_a_folder_a_range_and_a_typo() {
    let mut p = Place::new("show");
    has(
        &p.call("show Store"),
        &["7 pub struct Store {", "11-15 impl Store: 12 add"],
    );
    has(&p.call("show Store.add"), &["== src/lib.rs:12-14 Store::add"]);
    has(
        &p.call("show ."),
        &["4 files", "src/ 2 files", "README.md 3 — Demo", "nothing changed"],
    );
    has(
        &p.call("show lib.rs:3-4"),
        &["== src/lib.rs:3-4 of 15 in load 2-5\n3     let size"],
    );
    has(&p.call("show laod"), &["!! show laod", "close: load"]);
    has(&p.call("show src/lbi.rs"), &["close: src/lib.rs"]);
    has(&p.call("show src/lib.rs:90"), &["it has 15 lines"]);
    assert!(p.bench.call("show nothing_like_it").failed);
    // an absolute path of a file yet to be made, through whatever links lead to the folder
    let made = p.dir.join("work/src/made.rs");
    has(
        &p.call(&format!("write {} <<E\nx\nE", made.display())),
        &["wrote src/made.rs"],
    );
}

#[test]
fn a_search_says_where_a_hit_is_and_tries_other_spellings() {
    let mut p = Place::new("find");
    let all = p.call("find load");
    let (code, test, doc) = (all.find("src/use.rs"), all.find("tests/all.rs"), all.find("README.md"));
    assert!(
        code < test && test < doc && code.is_some(),
        "code, then tests, then docs:\n{all}"
    );
    has(
        &all,
        &[
            "== find load: 6 lines in 4 files",
            "  in go 1-4",
            "  in Store::add 12-14",
        ],
    );
    has(&p.call("find LOAD(PATH"), &["in any case: 1 line in 1 file"]);
    has(&p.call("find path len"), &["with its words joined any way: 1 line"]);
    has(&p.call(r"find /fn \w+\(path/ in src"), &["1 line in 1 file"]);
    has(&p.call("find let|drop in src/use.rs"), &["as a pattern: 2 lines"]);
    has(&p.call(r"find let\|drop in src/use.rs"), &["as a pattern: 2 lines"]);
    has(&p.call("find drop | show"), &["== src/use.rs:1-4 go", "4 }"]);
    has(&p.call("find /(/ in src"), &["as plain text"]);
    has(&p.call("find absent_word"), &["nothing in 4 files"]);
    has(&p.call("find x in nowhere/"), &["no path 'nowhere/'"]);
    has(
        &p.call("refs load"),
        &[
            "declared src/lib.rs:2-5",
            "13 self.items.push(load(\"x\") + n); · Store::add",
            "tests: tests/all.rs (loads)",
            "docs: README.md (3)",
        ],
    );
}

#[test]
fn line_numbers_mean_the_newest_output_that_showed_them() {
    let mut p = Place::new("rebase");
    let body: String = (1..=60).map(|n| format!("line {n}\n")).collect();
    p.put("notes.txt", &body);
    p.call("show notes.txt:1-60");
    // both edits go by the numbers just shown, though the first moves the second's lines
    let r = p.call("edit notes.txt:3 <<END\nthree\nthree and a half\nEND\nedit notes.txt:50-51 <<END\nfifty\nEND");
    assert!(!r.contains("!!"), "{r}");
    let now = p.read("notes.txt");
    assert!(
        now.contains("line 2\nthree\nthree and a half\nline 4\n") && now.contains("line 49\nfifty\nline 52\n"),
        "{now}"
    );
    // a later call may still use the first numbering for lines it alone showed
    p.call("delete notes.txt:20");
    let now = p.read("notes.txt");
    assert!(!now.contains("line 20\n") && now.contains("line 19\n") && now.contains("line 21\n"));
    // someone else changes the very line: refused, with what is there now
    p.put("notes.txt", &now.replace("line 30\n", "line thirty\n"));
    let r = p.call("delete notes.txt:30");
    has(&r, &["those lines changed since they were shown", "line thirty"]);
    assert!(p.read("notes.txt").contains("line thirty"));
}

#[test]
fn good_edits_land_a_bad_one_is_named_and_the_run_waits() {
    let mut p = Place::new("partial");
    let r = p.bench.call(
        "edit src/use.rs drop(n) ==> println!(\"{n}\")\nedit src/lib.rs self.itms.push ==> self.items.insert\nrun echo ran > ran.txt",
    );
    assert!(r.failed);
    has(
        &r.text,
        &[
            "== edited src/use.rs +1 -1",
            "!! edit src/lib.rs:",
            "self.items.push",
            "send only what failed",
            "not run",
        ],
    );
    assert!(p.read("src/use.rs").contains("println!") && !p.dir.join("work/ran.txt").exists());
}

#[test]
fn undo_takes_back_a_call_but_never_someone_elses_change() {
    let mut p = Place::new("undo");
    p.call(
        "write src/new.rs <<END\nfn new() {}\nEND\nshow src/new.rs\nedit src/use.rs drop(n) ==> ()\ndelete README.md",
    );
    assert!(!p.dir.join("work/README.md").exists());
    let r = p.call("undo");
    has(&r, &["undid src/new.rs", "undid src/use.rs", "undid README.md"]);
    assert!(!p.dir.join("work/src/new.rs").exists() && p.read("README.md").starts_with("# Demo"));
    assert!(p.read("src/use.rs").contains("drop(n)"));
    p.call("edit src/use.rs drop(n) ==> ()");
    p.put("src/use.rs", "mine\n");
    has(&p.call("undo"), &["changed since that edit, so it was left alone"]);
    assert_eq!(p.read("src/use.rs"), "mine\n");
    let retry = p.bench.call("undo\nrun echo bad");
    assert!(retry.failed && retry.text.contains("not run"), "{}", retry.text);
}

#[cfg(unix)]
#[test]
fn undo_restores_private_and_executable_modes() {
    use std::os::unix::fs::PermissionsExt;
    let mut p = Place::new("undo-mode");
    let path = p.dir.join("work/README.md");
    for mode in [0o600, 0o755] {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        p.call("delete README.md");
        p.call("undo");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, mode);
    }
}

#[test]
fn what_the_turn_may_not_do_is_refused() {
    let mut p = place("limits", |c| {
        c.write = false;
        c.run = false;
        c.hidden = Some(Arc::new(|p: &str| p == "secret.txt"));
    });
    p.put("secret.txt", "load the key\n");
    for (script, why) in [
        ("edit src/lib.rs size ==> n", "may read, not edit"),
        ("write a.txt <<END\nx\nEND", "may read, not edit"),
        ("move README.md b.md", "may read, not edit"),
        ("undo", "may read, not edit"),
        ("run ls", "not offered here"),
        ("show secret.txt", "prohibited"),
        ("find key in secret.txt", "!!"),
        ("show ../../etc/hosts", "outside the folder"),
        ("show /etc/hosts", "outside the folder"),
        #[cfg(windows)]
        (r"show C:/outside.txt", "outside the folder"),
    ] {
        let r = p.bench.call(script);
        assert!(r.failed && r.text.contains(why), "{script}: {}", r.text);
    }
    assert_eq!(p.read("src/lib.rs"), LIB);
    for script in ["find load the key", "show .", "diff", "refs key"] {
        let r = p.call(script);
        assert!(!r.contains("load the key") || r.contains("nothing in"), "{script}: {r}");
        assert!(!r.contains("secret.txt"), "{script}: {r}");
    }
}

#[test]
fn the_owners_rules_hold_for_edits_and_commands() {
    let mut p = place("rules", |c| {
        let root = fs::canonicalize(&c.root).unwrap();
        c.ask_rules = vec!["Bash(rm:*)".into(), format!("Edit({}/src/lib.rs)", root.display())];
        c.allow_rules = Some(vec!["Bash(echo:*)".into(), "Bash(rm:*)".into()]);
    });
    has(&p.call("edit src/lib.rs size ==> n"), &["always-ask rule"]);
    has(&p.call("write .git/config <<END\nx\nEND"), &["git's own files"]);
    has(&p.call("run rm README.md"), &["always-ask rule"]);
    has(&p.call("run echo hello"), &["hello", "exit 0"]);
    for command in [
        "ls",
        "echo a; ls",
        "echo $(ls)",
        "echo a > b.txt",
        "echoes",
        "echo a\nls",
    ] {
        assert!(
            !allowed(p.bench.cfg.allow_rules.as_deref().unwrap(), command),
            "{command}"
        );
    }
    assert!(p.dir.join("work/README.md").exists() && !p.dir.join("work/b.txt").exists());
}

#[cfg(unix)]
#[test]
fn a_link_out_of_the_workspace_is_neither_read_nor_written() {
    let mut p = Place::new("links");
    fs::write(p.dir.join("outside.txt"), "outside words\n").unwrap();
    std::os::unix::fs::symlink(p.dir.join("outside.txt"), p.dir.join("work/link.txt")).unwrap();
    std::os::unix::fs::symlink(&p.dir, p.dir.join("work/up")).unwrap();
    for script in [
        "show link.txt",
        "edit link.txt outside ==> in",
        "write link.txt <<END\nx\nEND",
        "write up/a.txt <<END\nx\nEND",
    ] {
        let r = p.bench.call(script);
        assert!(r.failed && !r.text.contains("outside words"), "{script}: {}", r.text);
    }
    has(&p.call("find outside words"), &["nothing in"]);
    assert_eq!(
        fs::read_to_string(p.dir.join("outside.txt")).unwrap(),
        "outside words\n"
    );
    assert!(!p.dir.join("a.txt").exists());
    // a link inside it leads to nothing a plain path may not name
    std::os::unix::fs::symlink(".git/hooks", p.dir.join("work/hooks")).unwrap();
    std::os::unix::fs::symlink("src/lib.rs", p.dir.join("work/same.rs")).unwrap();
    p.bench.cfg.ask_rules = vec![format!("Edit({}/src/lib.rs)", p.bench.root().display())];
    has(&p.call("write hooks/pre-commit <<END\nx\nEND"), &["git's own files"]);
    has(&p.call("edit same.rs size ==> n"), &["always-ask rule"]);
}

#[cfg(unix)]
#[test]
fn a_file_keeps_its_mode_and_its_line_ends() {
    use std::os::unix::fs::PermissionsExt;
    let mut p = Place::new("mode");
    p.put("go.sh", "#!/bin/sh\r\necho one\r\n");
    let path = p.dir.join("work/go.sh");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    let r = p.call("edit go.sh echo one ==> echo two");
    assert!(!r.contains("!!"), "{r}");
    assert_eq!(p.read("go.sh"), "#!/bin/sh\r\necho two\r\n");
    p.call("move go.sh bin/run.sh");
    assert_eq!(p.read("bin/run.sh"), "#!/bin/sh\r\necho two\r\n");
    assert_eq!(
        fs::metadata(p.dir.join("work/bin/run.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    // also to a name that sorts after its own
    p.call("move bin/run.sh z.sh");
    let mode = fs::metadata(p.dir.join("work/z.sh")).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755);
    p.call("undo");
    assert!(!path.exists());
    p.call("undo");
    assert_eq!(p.read("go.sh"), "#!/bin/sh\r\necho two\r\n");
}

#[cfg(unix)]
#[test]
fn a_file_that_is_moved_is_never_nowhere() {
    use std::os::unix::fs::PermissionsExt;
    let mut p = Place::new("moves");
    let locked = p.dir.join("work/z");
    fs::create_dir(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
    for script in ["move README.md z/a.md", "move README.md m.md\nmove m.md z/a.md"] {
        let r = p.bench.call(script);
        assert!(r.failed && r.text.contains("left as it was"), "{}", r.text);
        assert!(p.read("README.md").starts_with("# Demo"), "{script}");
    }
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    // nor when the move is taken back and its old place is taken
    has(&p.call("move README.md z/a.md"), &["wrote z/a.md", "deleted README.md"]);
    fs::write(p.dir.join("work/README.md"), [0xff, 0xfe, 0]).unwrap();
    has(
        &p.call("undo"),
        &["README.md is no longer a text file", "z/a.md was kept"],
    );
    assert_eq!(fs::read(p.dir.join("work/README.md")).unwrap(), [0xff, 0xfe, 0]);
    assert!(p.read("z/a.md").starts_with("# Demo"));
}

#[test]
fn undo_keeps_to_the_rules_and_to_whole_calls() {
    let mut p = Place::new("undo-rules");
    p.call("edit src/use.rs drop(n) ==> ()\nshow README.md\ndelete README.md");
    let open = |p: &Place, rule: Option<String>| {
        let mut cfg = Config::read_only(p.dir.join("work"), p.dir.join("state"));
        cfg.write = true;
        cfg.ask_rules = rule.into_iter().collect();
        Workbench::open(cfg).unwrap()
    };
    let rule = format!("Edit({}/src/use.rs)", p.bench.root().display());
    has(&open(&p, Some(rule)).call("undo").text, &["always-ask rule"]);
    assert!(!p.dir.join("work/README.md").exists());
    // another process takes back all of that call, though its two edits stood apart
    has(
        &open(&p, None).call("undo").text,
        &["undid src/use.rs", "undid README.md"],
    );
    assert!(p.read("src/use.rs").contains("drop(n)") && p.read("README.md").starts_with("# Demo"));
}

#[cfg(unix)]
#[test]
fn two_that_share_a_folder_lose_nothing_of_each_other() {
    let mut p = Place::new("shared");
    let mut cfg = Config::read_only(p.dir.join("work"), p.dir.join("state"));
    (cfg.write, cfg.run) = (true, true);
    let mut other = Workbench::open(cfg).unwrap();
    let long = |word: &str| format!("run for i in $(seq 3000); do echo {word} $i; done");
    let (one, two) = (p.call(&long("one")), other.call(&long("two")).text);
    has(&one, &["@1:"]);
    has(&two, &["@2:"]);
    has(&p.call("show @1:2-3"), &["one 3"]);
    p.call("edit src/use.rs drop(n) ==> ()");
    other.call("delete README.md");
    has(&p.call("undo"), &["undid README.md"]);
    has(&p.call("undo"), &["undid src/use.rs"]);
}

#[test]
fn a_failure_brings_its_source_and_the_whole_log_stays_at_hand() {
    let mut p = Place::new("run");
    let script = "for i in $(seq 1 900); do echo \"row $i of the log\"; done; echo \"error: bad size\"; echo \" --> src/lib.rs:4:5\"; exit 2";
    let r = p.bench.call(&format!("run {script}"));
    assert!(r.failed);
    has(
        &r.text,
        &[
            "exit 2",
            "error: bad size",
            "saved as @1",
            "… @1:",
            "== src/lib.rs:1-5 in load",
            "4     size + 1",
        ],
    );
    assert!(r.text.len() < 4000, "{}", r.text.len());
    has(
        &p.call("show @1:500-501"),
        &["500 row 500 of the log\n501 row 501 of the log"],
    );
    has(
        &p.call("find row 77 in @1"),
        &["@1", "row 77 of the log", "row 777 of the log"],
    );
    has(&p.call("run echo hi > made.txt"), &["it changed made.txt"]);
    has(&p.call("show @9"), &["no saved output @9; the newest is @"]);
}

#[test]
fn a_reply_keeps_to_its_budget_and_names_what_it_left_out() {
    let mut p = place("budget", |c| c.budget = 6000);
    let long: String = (0..400)
        .map(|n| format!("fn f{n}() {{\n    call_{n}();\n    needle();\n}}\n\n"))
        .collect();
    p.put("src/long.rs", &long);
    for script in [
        "show src/long.rs",
        "show src/long.rs:1-1500",
        "find needle",
        "find needle | show",
        "refs needle",
        "show src/long.rs\nfind needle\nrefs needle",
    ] {
        let r = p.call(script);
        // lines asked for by number may go past the budget, to spare the round that would ask for the rest
        let most = if script.contains(":1-") { 10_500 } else { 7500 };
        assert!(r.len() < most, "{script}: {}", r.len());
        assert!(r.contains('…'), "{script}: {r}");
    }
    has(&p.call("show src/long.rs:1-1500"), &["… src/long.rs:"]);
    // however many steps ask, and each is answered or named
    let many: Vec<String> = (0..200).map(|n| format!("show src/long.rs#f{n}")).collect();
    let r = p.call(&many.join("\n"));
    assert!(r.len() < 6000 * 8 / 5 + 3000, "{}", r.len());
    has(&r, &["the reply is full", "more steps"]);
    let many: Vec<String> = (0..80)
        .map(|n| format!("write new/{n}.txt <<E\n{}E", "words\n".repeat(200)))
        .collect();
    let r = p.call(&many.join("\n"));
    assert!(r.contains("wrote new/79.txt") && r.len() < 12_000, "{}", r.len());
}

#[test]
fn room_nobody_needs_goes_to_the_code_that_was_asked_for() {
    let mut p = place("room", |c| c.budget = 6000);
    let body = |n: usize| format!("fn f{n}() {{\n{}}}\n\n", format!("    call_{n}();\n").repeat(60));
    p.put("src/long.rs", &(0..9).map(body).collect::<String>());
    // six searches that find a line each leave the functions whole
    let r = p.call("show src/long.rs#f1,f2,f3\nfind call_a\nfind call_b\nfind go()\nfind 1\nfind Demo\nfind load it");
    assert!(!r.contains("… src/long.rs"), "{r}");
    assert_eq!(r.matches("call_2();").count(), 60);
}

#[test]
fn a_name_that_is_something_else_elsewhere_is_no_use() {
    let mut p = place("names", |_| {});
    p.put(
        "src/other.rs",
        "fn other() {\n    let load = |n: usize| n;\n    load(3);\n    vec![1].iter().find(|_| true);\n}\n",
    );
    p.put("src/find.rs", "pub struct Finder;\nimpl Finder {\n    pub fn find(&self) {}\n}\nfn f(s: &str, _: Finder) {\n    s.find('a');\n}\n");
    let r = p.call("show load");
    has(&r, &["src/use.rs:2 go"]);
    assert!(!r.contains("other.rs"), "{r}");
    let r = p.call("show src/find.rs#Finder.find");
    has(&r, &["a name many types use"]);
    p.put("NOTES.md", "# Notes\n\n## The first part (`one`)\n\ntext\n\n## Other\n");
    has(
        &p.call("show NOTES.md#\"the first part\""),
        &["## The first part", "5 text"],
    );
}

#[test]
fn numbers_go_on_meaning_the_lines_they_were_shown_on_over_many_calls() {
    let mut p = place("numbers", |_| {});
    let lines: String = (1..=60).map(|n| format!("line {n}\n")).collect();
    p.put("a.txt", &lines);
    p.call("show a.txt");
    // planned from one look, made one call at a time, from the top
    p.call("after a.txt:10 <<END\nnew\nnew\nnew\nEND");
    p.call("edit a.txt:12 <<END\nLINE 12\nEND");
    p.call("delete a.txt:20-21");
    let r = p.call("edit a.txt:50 line ==> LINE");
    has(&r, &["== edited a.txt +1 -1", "+LINE 50"]);
    let expected: String = (1..=60)
        .filter(|n| !(20..=21).contains(n))
        .map(|n| match n {
            10 => "line 10\nnew\nnew\nnew\n".to_string(),
            12 | 50 => format!("LINE {n}\n"),
            _ => format!("line {n}\n"),
        })
        .collect();
    assert_eq!(p.read("a.txt"), expected);
    // a new look gives new numbers, for the lines it shows
    has(&p.call("show a.txt:50-52"), &["50 line 49", "51 LINE 50"]);
    has(&p.call("edit a.txt:50 line ==> now"), &["+now 49"]);
    // the line after the last one shown is counted on from there, whatever was put in above
    p.put("b.txt", &lines);
    p.call("show b.txt:1-20");
    p.call("after b.txt:2 <<END\nnew\nEND");
    has(&p.call("edit b.txt:21 line ==> LINE"), &["+LINE 21"]);
    // a block copied elsewhere: its old numbers still mean the old one
    p.put("c.txt", "a\nfn x\n1\n2\nend\nb\nc\n");
    p.call("show c.txt");
    p.call("before c.txt:1 <<END\nfn x\n1\n2\nend\nEND");
    p.call("delete c.txt:2-5");
    assert_eq!(p.read("c.txt"), "fn x\n1\n2\nend\na\nb\nc\n");
    // a line that went is not guessed at
    has(
        &p.call("edit a.txt:20 <<END\nx\nEND"),
        &["!! edit a.txt:20", "changed since they were shown"],
    );
}

#[test]
fn a_long_stretch_is_not_sent_twice_unless_asked_again() {
    let mut p = Place::new("again");
    p.put(
        "long.txt",
        &(1..=200).map(|n| format!("words on line {n}\n")).collect::<String>(),
    );
    has(&p.call("show long.txt"), &["words on line 200"]);
    let again = p.call("show long.txt:1-100");
    assert!(
        again.contains("unchanged since you were shown it 1 call ago") && again.len() < 200,
        "{again}"
    );
    has(&p.call("show long.txt:1-100"), &["words on line 100"]);
    p.call("edit long.txt line 5\\n ==> line five");
    p.put("long.txt", &p.read("long.txt").replace("line 7\n", "line seven\n"));
    has(&p.call("show long.txt:1-100"), &["words on line seven"]);
}

#[test]
fn a_conversation_resumes_with_the_numbers_it_was_shown() {
    let mut p = place("resume", |c| c.resume = true);
    p.put("n.txt", "a\nb\nc\nd\n");
    p.call("show n.txt");
    p.put("n.txt", "new\na\nb\nc\nd\n");
    let mut cfg = Config::read_only(p.dir.join("work"), p.dir.join("state"));
    (cfg.write, cfg.resume) = (true, true);
    let r = Workbench::open(cfg).unwrap().call("edit n.txt:2 <<END\nB\nEND");
    assert!(!r.failed, "{}", r.text);
    assert_eq!(p.read("n.txt"), "new\na\nB\nc\nd\n");
}

#[test]
fn a_number_whose_line_cannot_be_found_again_is_refused() {
    let mut p = Place::new("lost");
    p.put("n.txt", "a\nb\nc\n");
    p.call("show n.txt");
    // the text those numbers were for is gone, and the file has changed
    fs::remove_dir_all(p.dir.join("state/blobs")).unwrap();
    fs::create_dir(p.dir.join("state/blobs")).unwrap();
    p.put("n.txt", "new\na\nb\nc\n");
    has(&p.call("edit n.txt:2 <<E\nB\nE"), &["changed since they were shown"]);
    assert_eq!(p.read("n.txt"), "new\na\nb\nc\n");
    // the file reads as it did, but its first line is not the one that was shown first
    p.put("x.txt", "x\nx\n");
    p.call("show x.txt");
    p.call("delete x.txt:1");
    p.call("after x.txt:2 <<E\nx\nE");
    has(&p.call("edit x.txt:1 <<E\ny\nE"), &["changed since they were shown"]);
    p.call("edit x.txt:2 <<E\ny\nE");
    assert_eq!(p.read("x.txt"), "y\nx\n");
}

#[test]
fn the_numbers_in_a_refusal_are_the_newest_ones() {
    let mut p = Place::new("refusal");
    p.put("n.txt", "a = 1\nb = 1\nc = 1\nd = 1\ne = 1\n");
    p.call("show n.txt");
    p.call("before n.txt:1 <<E\n0\n0\nE");
    let r = p.call("edit n.txt:1 c = 1 ==> c = 2");
    has(&r, &["at n.txt:5", "\n5 c = 1"]);
    p.call("edit n.txt:5 <<E\nc = 2\nE");
    assert_eq!(p.read("n.txt"), "0\n0\na = 1\nb = 1\nc = 2\nd = 1\ne = 1\n");
}

#[cfg(unix)]
#[test]
fn a_folder_turned_into_a_link_is_not_searched() {
    let mut p = Place::new("swapped");
    let away = p.dir.join("away");
    fs::create_dir(&away).unwrap();
    fs::write(away.join("use.rs"), "outside words\n").unwrap();
    fs::remove_dir_all(p.dir.join("work/src")).unwrap();
    std::os::unix::fs::symlink(&away, p.dir.join("work/src")).unwrap();
    has(&p.call("find outside words"), &["nothing in"]);
    assert!(!p.call("show .\nrefs outside").contains("words"));
}

#[test]
fn a_file_changed_at_the_last_moment_is_left_alone() {
    let p = Place::new("moment");
    let file = p.dir.join("work/README.md");
    assert!(state::put_beside(&file, b"mine", None, None, &|_| false).is_err());
    assert!(p.read("README.md").starts_with("# Demo"));
    assert_eq!(
        fs::read_dir(p.dir.join("work")).unwrap().count(),
        4,
        "no half-written file is left"
    );
}

#[test]
fn a_file_that_changes_under_an_edit_is_left_alone() {
    let mut p = Place::new("race");
    p.call("show src/use.rs");
    let root = p.bench.cfg.root.clone();
    let tree = Tree::new(&root, None);
    let mut drafts = BTreeMap::new();
    p.bench.draft(&tree, "src/use.rs", &mut drafts).unwrap();
    drafts.get_mut("src/use.rs").unwrap().after = Some("ours\n".into());
    p.put("src/use.rs", "theirs\n");
    let why = p.bench.write(&tree, "src/use.rs", &drafts["src/use.rs"]).unwrap_err();
    assert!(why.contains("changed on disk"), "{why}");
    assert_eq!(p.read("src/use.rs"), "theirs\n");
}

#[test]
fn it_speaks_mcp() {
    let mut p = Place::new("mcp");
    let input = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"do","arguments":{"steps":"show load"}}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"other","arguments":{}}}"#,
        r#"{"jsonrpc":"2.0","id":5,"method":"nope"}"#,
        "not json",
    ]
    .join("\n");
    let mut out = Vec::new();
    mcp::serve(&mut p.bench, input.as_bytes(), &mut out).unwrap();
    let replies: Vec<serde_json::Value> = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(replies.len(), 5);
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(replies[1]["result"]["tools"].as_array().unwrap().len(), 1);
    has(
        replies[2]["result"]["content"][0]["text"].as_str().unwrap(),
        &["pub fn load"],
    );
    assert!(replies[3]["error"].is_object() && replies[4]["error"].is_object());
}

#[test]
fn the_tool_says_only_what_a_turn_can_do_and_stays_short() {
    let (all, look) = (mcp::describe(true, true), mcp::describe(false, false));
    assert!(all.len() < 1900 && look.len() < 900, "{} {}", all.len(), look.len());
    assert!(!look.contains("\nedit ") && !look.contains("\nrun "), "{look}");
    // every example it gives is a script
    for text in [mcp::describe(true, true), mcp::describe(true, false), look] {
        let example = text.split_once("Example:\n").unwrap().1;
        assert!(
            !script::parse(example).iter().any(|s| matches!(s, Step::Bad(_))),
            "{example}"
        );
    }
}

#[test]
fn partial_undo_retries_only_unrestored_files() {
    let mut p = Place::new("retry-undo");
    p.call("edit src/use.rs drop(n) ==> ()\ndelete README.md");
    let edited = p.read("src/use.rs");
    p.put("src/use.rs", "external\n");
    assert!(p.bench.call("undo").failed);
    assert!(p.read("README.md").starts_with("# Demo"));
    p.put("README.md", "external\n");
    p.put("src/use.rs", &edited);
    assert!(!p.bench.call("undo").failed);
    assert!(p.read("src/use.rs").contains("drop(n)"));
    assert_eq!(p.read("README.md"), "external\n");
}

#[cfg(unix)]
#[test]
fn hidden_files_cannot_be_read_or_searched_via_aliases_or_symlinks() {
    let mut p = place("hidden-aliases", |c| {
        c.write = false;
        c.run = false;
        c.hidden = Some(Arc::new(|path: &str| {
            path == "secret.txt" || path == "secrets/token.txt" || path.starts_with("secrets/")
        }));
    });
    p.put("secret.txt", "TOP_SECRET_ALPHA\n");
    p.put("secrets/token.txt", "TOP_SECRET_BETA\n");
    std::os::unix::fs::symlink("secret.txt", p.dir.join("work/alias.txt")).unwrap();
    std::os::unix::fs::symlink("secrets", p.dir.join("work/dir_alias")).unwrap();

    for script in [
        "show ./secret.txt",
        "show alias.txt",
        "show secrets/./token.txt",
        "show secrets//token.txt",
        "show dir_alias/token.txt",
        "find TOP_SECRET in alias.txt",
    ] {
        let r = p.bench.call(script);
        assert!(
            r.failed
                && r.text.contains("prohibited")
                && !r.text.contains("TOP_SECRET_ALPHA")
                && !r.text.contains("TOP_SECRET_BETA"),
            "{script}: expected prohibition without leaking secret:\n{}",
            r.text
        );
    }

    let r = p.bench.call("find TOP_SECRET in dir_alias");
    assert!(
        !r.text.contains("TOP_SECRET_ALPHA") && !r.text.contains("TOP_SECRET_BETA"),
        "find TOP_SECRET in dir_alias leaked secret:\n{}",
        r.text
    );

    // On case-insensitive filesystems (e.g. macOS APFS default), uppercase aliases must also be refused.
    if p.dir.join("work/SECRET.TXT").exists() {
        for script in ["show SECRET.TXT", "find TOP_SECRET in SECRET.TXT"] {
            let r = p.bench.call(script);
            assert!(
                r.failed && r.text.contains("prohibited") && !r.text.contains("TOP_SECRET_ALPHA"),
                "{script}: expected prohibition without leaking secret:\n{}",
                r.text
            );
        }
    }

    for script in ["find TOP_SECRET", "show .", "diff"] {
        let r = p.call(script);
        assert!(
            !r.contains("TOP_SECRET_ALPHA") && !r.contains("TOP_SECRET_BETA"),
            "{script}: leaked secret:\n{r}"
        );
    }
}
