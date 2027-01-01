//! Headless fuzz and regression harness for the shipped interactive UI.
//!
//! The native `ringo-gui` crate is not in this checkout. The user-facing app that *is* here is the
//! full-screen `ratatui` shell (`cli/src/tui.rs`). These tests drive the real `ringo` binary on a
//! pty with a stand-in `claude`, the same way `shell_end.rs` does.
//!
//! Passing tests pin crash-freedom and a few working paths. Known defects are `#[ignore]`d so CI
//! stays green; each ignore reason names the finding in
//! `docs/architecture/GUI-FUZZ-FIX-HANDOFF.md`. Do not un-ignore a test until that finding is fixed.
//!
//! ```sh
//! cargo test --manifest-path cli/Cargo.toml --locked --test fuzz_tui -- --nocapture
//! RINGO_FUZZ_ITERS=40 cargo test --manifest-path cli/Cargo.toml --locked --test fuzz_tui seeded_command_fuzz -- --nocapture
//! ```
#![cfg(unix)]

use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Answers a turn at once, without editing files.
const CLAUDE_OK: &str = r#"#!/bin/sh
case "$*" in *no-session-persistence*) exit 0 ;; *--input-format*) ;; *) echo '2.1.318 (Claude Code)'; exit 0 ;; esac
head -n 1 > /dev/null
echo '{"type":"system","subtype":"init","session_id":"s-fuzz","apiKeySource":"none"}'
echo '{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"ok from stand-in"}],"usage":{"input_tokens":10,"output_tokens":4}},"parent_tool_use_id":null}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"ok from stand-in"}'
"#;

/// Writes `made.txt` so `/diff` and `/undo` have a real change.
const CLAUDE_EDIT: &str = r#"#!/bin/sh
case "$*" in *no-session-persistence*) exit 0 ;; *--input-format*) ;; *) echo '2.1.318 (Claude Code)'; exit 0 ;; esac
head -n 1 > /dev/null
echo '{"type":"system","subtype":"init","session_id":"s-edit","apiKeySource":"none"}'
printf 'hello\n' > made.txt
echo '{"type":"assistant","message":{"id":"w1","content":[{"type":"tool_use","id":"tu1","name":"Write","input":{"file_path":"'"$PWD"'/made.txt","content":"hello\\n"}}]},"parent_tool_use_id":null}'
echo '{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"wrote made.txt"}],"usage":{"input_tokens":10,"output_tokens":4}},"parent_tool_use_id":null}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"wrote made.txt"}'
"#;

/// One shell at a time: a shell started while another test opens its pty would inherit that pty.
static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());

const DEFAULT_SEED: u64 = 0x5249_4e47_4f5f_465a;
const DEFAULT_ITERS: usize = 12;

fn fuzz_seed() -> u64 {
    std::env::var("RINGO_FUZZ_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_SEED)
}

fn fuzz_iters() -> usize {
    std::env::var("RINGO_FUZZ_ITERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_ITERS)
        .clamp(1, 200)
}

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        if n == 0 { 0 } else { (self.next_u64() as usize) % n }
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

fn seen(terminal: &mut fs::File, all: &mut Vec<u8>) {
    let mut buf = [0u8; 65536];
    while let Ok(n) = terminal.read(&mut buf) {
        if n == 0 {
            break;
        }
        all.extend_from_slice(&buf[..n]);
    }
}

fn pass(terminal: &mut fs::File, all: &mut Vec<u8>, ms: u64) {
    let until = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < until {
        seen(terminal, all);
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn strip_ansi(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            if !c.is_control() || c == '\n' {
                out.push(c);
            }
            continue;
        }
        match chars.peek() {
            Some('[') => {
                chars.next();
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() || c == '@' || c == '`' {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                for c in chars.by_ref() {
                    if c == '\u{7}' {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn setup_shell(name: &str, claude: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ringo-fuzz-tui-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let (bin, state, project) = (dir.join("bin"), dir.join("state"), dir.join("project"));
    for d in [&bin, &state, &project, &dir.join("home")] {
        fs::create_dir_all(d).unwrap();
    }
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(&project)
            .args(["init", "-q"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(state.join("agents.json"), r#"{"agents":["claude"]}"#).unwrap();
    fs::write(bin.join("claude"), claude).unwrap();
    fs::set_permissions(bin.join("claude"), fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

fn open_shell(dir: &Path) -> (Child, fs::File) {
    open_shell_sized(dir, 40, 140)
}

fn open_shell_sized(dir: &Path, rows: u16, cols: u16) -> (Child, fs::File) {
    let mut size = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let size: *mut libc::winsize = &mut size;
    let (mut terminal, shell_side) = unsafe {
        let (mut terminal, mut shell_side) = (0, 0);
        assert_eq!(
            libc::openpty(
                &mut terminal,
                &mut shell_side,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                size
            ),
            0
        );
        libc::fcntl(terminal, libc::F_SETFL, libc::O_NONBLOCK);
        libc::fcntl(terminal, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(shell_side, libc::F_SETFD, libc::FD_CLOEXEC);
        (fs::File::from_raw_fd(terminal), OwnedFd::from_raw_fd(shell_side))
    };
    let path = format!(
        "{}:{}",
        dir.join("bin").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ringo"));
    cmd.current_dir(dir.join("project"))
        .env("PATH", path)
        .env("HOME", dir.join("home"))
        .env("RINGO_RELEASE_HOME", dir.join("state"))
        .env("TERM", "xterm-256color")
        .env("RINGO_NO_UPDATE_CHECK", "1")
        .env_remove("RINGO_CHILD")
        .env_remove("RINGO_HOME")
        .env_remove("CODEX_HOME")
        .env_remove("RINGO_CONTEXT")
        .env_remove("NO_COLOR")
        .env_remove("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
        .env_remove("DISABLE_AUTO_COMPACT")
        .stdin(Stdio::from(shell_side.try_clone().unwrap()))
        .stdout(Stdio::from(shell_side.try_clone().unwrap()))
        .stderr(Stdio::from(shell_side));
    unsafe {
        cmd.pre_exec(
            || match libc::setsid() != -1 && libc::ioctl(0, libc::TIOCSCTTY as _, 0) != -1 {
                true => Ok(()),
                false => Err(std::io::Error::last_os_error()),
            },
        );
    }
    let shell = cmd.spawn().unwrap();
    drop(cmd);
    let (mut all, deadline) = (Vec::new(), Instant::now() + Duration::from_secs(30));
    while !all.windows(6).any(|w| w == b"\x1b[?25h") {
        assert!(
            Instant::now() < deadline,
            "the shell did not open: {}",
            strip_ansi(&all)
        );
        seen(&mut terminal, &mut all);
        std::thread::sleep(Duration::from_millis(20));
    }
    pass(&mut terminal, &mut all, 300);
    (shell, terminal)
}

fn send_line(terminal: &mut fs::File, all: &mut Vec<u8>, line: &str) {
    pass(terminal, all, 300);
    for key in line.as_bytes() {
        terminal.write_all(&[*key]).unwrap();
        pass(terminal, all, 8);
    }
    pass(terminal, all, 300);
    terminal.write_all(b"\r").unwrap();
    pass(terminal, all, 350);
}

fn send_enter(terminal: &mut fs::File, all: &mut Vec<u8>) {
    pass(terminal, all, 300);
    terminal.write_all(b"\r").unwrap();
    pass(terminal, all, 350);
}

fn alive(shell: &mut Child) -> bool {
    matches!(shell.try_wait(), Ok(None))
}

fn shutdown(shell: &mut Child, terminal: &mut fs::File, all: &mut Vec<u8>) {
    let _ = terminal.write_all(b"\x03");
    pass(terminal, all, 80);
    let _ = terminal.write_all(b"\x03");
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if shell.try_wait().ok().flatten().is_some() {
            return;
        }
        seen(terminal, all);
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = shell.kill();
    let _ = shell.wait();
}

fn screen(all: &[u8]) -> String {
    strip_ansi(all)
}

/// The pty stream places glyphs with cursor moves, so spaces often disappear. Match on the compacted text.
fn compact(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

fn has(text: &str, needle: &str) -> bool {
    compact(text).contains(&compact(needle))
}

fn with_shell(name: &str, claude: &str, body: impl FnOnce(&Path, &mut Child, &mut fs::File, &mut Vec<u8>)) {
    let _guard = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let dir = setup_shell(name, claude);
    let (mut shell, mut terminal) = open_shell(&dir);
    let mut all = Vec::new();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        body(&dir, &mut shell, &mut terminal, &mut all);
    }));
    shutdown(&mut shell, &mut terminal, &mut all);
    let _ = fs::remove_dir_all(&dir);
    if let Err(payload) = result {
        std::panic::resume_unwind(payload);
    }
}

#[test]
fn shell_opens_and_help_runs() {
    with_shell("help", CLAUDE_OK, |_dir, shell, terminal, all| {
        send_line(terminal, all, "/help");
        let text = screen(all);
        assert!(alive(shell), "shell died on /help: {text}");
        assert!(
            has(&text, "How to use Ringo") || has(&text, "/undo"),
            " /help did not show the guide: {text}"
        );
    });
}

#[test]
fn unknown_command_is_reported() {
    with_shell("unknown", CLAUDE_OK, |_dir, shell, terminal, all| {
        send_line(terminal, all, "/notacommand");
        let text = screen(all);
        assert!(alive(shell), "{text}");
        assert!(has(&text, "unknown or incomplete command /notacommand"), "{text}");
    });
}

#[test]
fn missing_job_commands_do_not_crash() {
    with_shell("missing-jobs", CLAUDE_OK, |_dir, shell, terminal, all| {
        for cmd in [
            "/show 0",
            "/show 999",
            "/diff 1",
            "/apply 1",
            "/drop 1",
            "/kill 1",
            "/review #1",
            "/fork 0",
            "/note 1",
            "/commit 1",
            "/undo",
            "/copy",
        ] {
            send_line(terminal, all, cmd);
            if cmd == "/undo" {
                send_enter(terminal, all);
            }
            assert!(alive(shell), "died on {cmd}: {}", screen(all));
        }
        let text = screen(all);
        assert!(has(&text, "no job #1") || has(&text, "no job"), "{text}");
        assert!(has(&text, "nothing to undo") || has(&text, "nothing"), "{text}");
    });
}

#[test]
fn unicode_name_and_find_do_not_crash() {
    with_shell("unicode", CLAUDE_OK, |_dir, shell, terminal, all| {
        send_line(terminal, all, "/name 名前 🐱");
        send_line(terminal, all, "/find 名前");
        send_line(terminal, all, "/theme 猫");
        let text = screen(all);
        assert!(alive(shell), "{text}");
        assert!(has(&text, "名前") || has(&text, "named"), "{text}");
    });
}

#[test]
fn resize_extremes_keep_the_shell_alive() {
    with_shell("resize", CLAUDE_OK, |_dir, shell, terminal, all| {
        send_line(terminal, all, "/help");
        for (rows, cols) in [(8u16, 20u16), (3, 10), (50, 200), (1, 1), (24, 80)] {
            let size = libc::winsize {
                ws_row: rows,
                ws_col: cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            unsafe {
                libc::ioctl(terminal.as_raw_fd(), libc::TIOCSWINSZ, &size);
                libc::kill(shell.id() as i32, libc::SIGWINCH);
            }
            pass(terminal, all, 200);
            assert!(alive(shell), "died after resize {cols}x{rows}: {}", screen(all));
        }
    });
}

#[test]
fn paste_with_controls_does_not_crash() {
    with_shell("paste", CLAUDE_OK, |_dir, shell, terminal, all| {
        pass(terminal, all, 300);
        terminal
            .write_all(b"\x1b[200~hello\x00world\x1b[31mred\nsecond\x1b[201~")
            .unwrap();
        pass(terminal, all, 300);
        assert!(alive(shell), "{}", screen(all));
        send_enter(terminal, all);
        pass(terminal, all, 800);
        assert!(alive(shell), "{}", screen(all));
    });
}

#[test]
fn edit_turn_diff_and_undo_stay_consistent() {
    with_shell("diff-undo", CLAUDE_EDIT, |dir, shell, terminal, all| {
        send_line(terminal, all, "@claude write made");
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline && !dir.join("project/made.txt").is_file() {
            pass(terminal, all, 50);
        }
        assert!(dir.join("project/made.txt").is_file(), "{}", screen(all));
        send_line(terminal, all, "/diff 1");
        send_line(terminal, all, "/diff 1 --all");
        send_line(terminal, all, "/diff 1 made.txt");
        send_line(terminal, all, "/diff 1 made");
        let shown = screen(all);
        assert!(has(&shown, "made.txt"), "{shown}");
        assert!(
            has(&shown, "did not change made"),
            "prefix path must not match made.txt: {shown}"
        );
        send_line(terminal, all, "/undo");
        send_enter(terminal, all);
        assert!(!dir.join("project/made.txt").is_file(), "{}", screen(all));
        send_line(terminal, all, "/diff 1");
        let after = screen(all);
        assert!(alive(shell), "{after}");
        assert!(
            has(&after, "made.txt"),
            "undo should keep the saved patch visible: {after}"
        );
    });
}

#[test]
fn seeded_command_fuzz_does_not_crash() {
    let commands = [
        "/help",
        "/mode",
        "/theme",
        "/tier",
        "/usage",
        "/stats",
        "/context",
        "/trace",
        "/check",
        "/alerts",
        "/dev log",
        "/compact",
        "/compaction",
        "/undo",
        "/copy",
        "/clear",
        "/show 1",
        "/diff 1 --all",
        "/kill 1",
        "/find xyz",
        "/name fuzz",
        "?",
        "/notacommand",
        "/mode ask extra",
        "/theme 猫",
        "/export",
        "@claude ping",
        "",
        "/ask",
        "/plan",
        "/task",
    ];
    let adversarial = [
        "/name ",
        "/find \u{1b}[31mred",
        "/attach /no/such/file.png",
        "/attach ../../etc/passwd",
        "/show -1",
        "/show 999999999999999999999",
        "/fork -1",
        "/theme pink",
        "/mode banana",
        "/alerts maybe",
    ];
    with_shell("seeded", CLAUDE_OK, |_dir, shell, terminal, all| {
        let mut rng = Rng::new(fuzz_seed());
        for i in 0..fuzz_iters() {
            let line = if rng.below(5) == 0 {
                rng.pick(&adversarial).to_string()
            } else {
                rng.pick(&commands).to_string()
            };
            if line.is_empty() {
                send_enter(terminal, all);
            } else {
                send_line(terminal, all, &line);
            }
            // Incomplete commands currently stay in the input; clear the draft so later lines stay independent.
            terminal.write_all(b"\x15").unwrap();
            pass(terminal, all, 80);
            assert!(
                alive(shell),
                "shell died on fuzz iter {i} line {line:?}: {}",
                screen(all)
            );
        }
    });
}

#[test]
#[ignore = "GUI-FUZZ-1: first Enter on /mode, /theme, /export and similar commands only completes the menu"]
fn first_enter_runs_bare_mode_theme_export_plan_task_check_alerts_attach() {
    with_shell("bare-enter", CLAUDE_OK, |_dir, shell, terminal, all| {
        for (cmd, needle) in [
            ("/mode", "mode:"),
            ("/theme", "theme:"),
            ("/tier", "tier:"),
            ("/export", "exported conversation"),
            ("/plan", "plan"),
            ("/task", "task"),
            ("/check", "auto-check"),
            ("/alerts", "alerts:"),
            ("/attach", "clipboard"),
        ] {
            send_line(terminal, all, cmd);
            let text = screen(all);
            assert!(alive(shell), "{text}");
            assert!(
                has(&text.to_lowercase(), &needle.to_lowercase()),
                "first Enter on {cmd} should run it, screen was: {text}"
            );
        }
    });
}

#[test]
#[ignore = "GUI-FUZZ-2: /ask with no text is reported as an unknown command and suggests /task"]
fn empty_ask_reports_ask_usage_not_unknown_command() {
    with_shell("empty-ask", CLAUDE_OK, |_dir, shell, terminal, all| {
        send_line(terminal, all, "/ask");
        send_enter(terminal, all);
        let text = screen(all);
        assert!(alive(shell), "{text}");
        assert!(
            !has(&text, "unknown or incomplete command /ask"),
            "empty /ask should name the ask usage, not an unknown command: {text}"
        );
        assert!(
            !has(&text, "did you mean /task"),
            "empty /ask must not suggest /task: {text}"
        );
    });
}

#[test]
#[ignore = "GUI-FUZZ-3: /export keeps surrounding quotes, so a path with spaces is written under a quoted name"]
fn export_quoted_path_with_spaces_writes_the_unquoted_file() {
    with_shell("export-quotes", CLAUDE_OK, |dir, shell, terminal, all| {
        send_line(terminal, all, "/help");
        send_enter(terminal, all);
        send_line(terminal, all, "/export \"out dir/session.md\"");
        send_enter(terminal, all);
        let quoted = dir.join("project").join("\"out dir").join("session.md");
        let plain = dir.join("project").join("out dir").join("session.md");
        assert!(alive(shell), "{}", screen(all));
        assert!(
            plain.is_file(),
            "quoted export path should write {}; screen: {}",
            plain.display(),
            screen(all)
        );
        assert!(
            !quoted.is_file(),
            "quotes must not become part of the export path: {}",
            quoted.display()
        );
    });
}

#[test]
#[ignore = "GUI-FUZZ-4: /mode, /theme and /tier ignore extra words instead of rejecting them"]
fn extra_arguments_on_mode_theme_and_tier_are_rejected() {
    with_shell("extra-args", CLAUDE_OK, |_dir, shell, terminal, all| {
        send_line(terminal, all, "/mode ask extra");
        send_line(terminal, all, "/theme mono extra");
        send_line(terminal, all, "/tier quick extra");
        let text = screen(all);
        assert!(alive(shell), "{text}");
        assert!(
            !has(&text, "mode: ask") && !has(&text, "mode:ask"),
            "/mode ask extra should be rejected: {text}"
        );
        assert!(
            has(&text, "/mode") && (has(&text, "takes") || has(&text, "ask|auto") || has(&text, "extra")),
            "/mode ask extra should explain the usage: {text}"
        );
    });
}

#[test]
#[ignore = "GUI-FUZZ-1: leftover /ask in the input turns the next line into a paid /ask"]
fn incomplete_ask_does_not_consume_the_next_command() {
    with_shell("ask-then-help", CLAUDE_OK, |_dir, shell, terminal, all| {
        send_line(terminal, all, "/ask");
        send_line(terminal, all, "/help");
        let text = screen(all);
        assert!(alive(shell), "{text}");
        assert!(
            !has(&text, "/ask /help") && !has(&text, "ringoask"),
            "a following /help must not become an /ask question: {text}"
        );
        assert!(
            has(&text, "How to use Ringo") || has(&text, "/undo"),
            "/help should still open the guide: {text}"
        );
    });
}

#[test]
#[ignore = "GUI-FUZZ-5: /diff N --all prints a replaced or huge saved patch with no size bound"]
fn diff_all_bounds_or_rejects_a_huge_binary_saved_patch() {
    with_shell("diff-huge", CLAUDE_EDIT, |dir, shell, terminal, all| {
        send_line(terminal, all, "@claude write made");
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline && !dir.join("project/made.txt").is_file() {
            pass(terminal, all, 50);
        }
        let patches: Vec<_> = walk_patches(&dir.join("state"));
        assert!(!patches.is_empty(), "turn wrote no change.patch");
        let mut blob = b"\x00\x01\xff binary\n".to_vec();
        blob.extend(std::iter::repeat_n(b'A', 200_000));
        fs::write(&patches[0], &blob).unwrap();
        send_line(terminal, all, "/diff 1 --all");
        pass(terminal, all, 800);
        let text = screen(all);
        assert!(alive(shell), "shell died drawing a huge binary patch");
        assert!(
            text.len() < 80_000,
            "diff view dumped an unbounded patch ({} visible chars)",
            text.len()
        );
        assert!(
            !has(&text, &"A".repeat(500)),
            "huge patch bytes were drawn into the conversation"
        );
    });
}

fn walk_patches(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.file_name().is_some_and(|n| n == "change.patch") {
                out.push(path);
            }
        }
    }
    out
}
