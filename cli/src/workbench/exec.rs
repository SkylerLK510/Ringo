//! Running a command and saying what came of it. The whole output is kept by the caller; what is shown here leads
//! with what failed, folds lines that only say things are going well, and names the lines it leaves out.

use regex::Regex;
use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

// Only the standalone CLI owns the process signal handlers. An embedded workbench
// must leave its host's handlers alone. The CLI runs one command at a time.
#[cfg(unix)]
mod cancellation {
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering::SeqCst};

    static ACTIVE: AtomicBool = AtomicBool::new(false);
    static SIGNAL: AtomicI32 = AtomicI32::new(0);
    static SERVER: AtomicBool = AtomicBool::new(false);

    extern "C" fn stop(signal: i32) {
        if !ACTIVE.load(SeqCst) {
            // SAFETY: _exit is async-signal-safe, including while blocked on stdin.
            unsafe { libc::_exit(128 + signal) }
        }
        SIGNAL.store(signal, SeqCst);
    }

    pub fn install(server: bool) {
        SERVER.store(server, SeqCst);
        // SAFETY: the handler only uses lock-free atomics and _exit.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = stop as *const () as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                libc::sigaction(signal, &action, std::ptr::null_mut());
            }
        }
    }

    pub struct Running;
    impl Running {
        pub fn begin() -> Self {
            ACTIVE.store(true, SeqCst);
            Self
        }

        pub fn cancelled(&self) -> bool {
            if SERVER.load(SeqCst) {
                // A client can finish writing requests and still be waiting for the reply.
                // Only a closed response pipe means the client has disappeared.
                let mut fd = libc::pollfd {
                    fd: libc::STDOUT_FILENO,
                    events: 0,
                    revents: 0,
                };
                // SAFETY: fd names one initialized pollfd, never retained by poll.
                if unsafe { libc::poll(&mut fd, 1, 0) } > 0 && fd.revents & (libc::POLLERR | libc::POLLHUP) != 0 {
                    SIGNAL.store(libc::SIGHUP, SeqCst);
                }
            }
            SIGNAL.load(SeqCst) != 0
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            ACTIVE.store(false, SeqCst);
            let signal = SIGNAL.load(SeqCst);
            if signal != 0 {
                std::process::exit(128 + signal);
            }
        }
    }
}

#[cfg(unix)]
pub(super) use cancellation::{Running, install};

/// Elsewhere no signal says so; a command ends with the pipe its keeper holds.
#[cfg(not(unix))]
pub(super) struct Running;

#[cfg(not(unix))]
impl Running {
    pub fn begin() -> Self {
        Self
    }

    pub fn cancelled(&self) -> bool {
        false
    }
}

pub(super) const MAX_OUTPUT: usize = 32 << 20;
/// Of an output past that, its end is kept too: there a run says how it went.
const MAX_END: usize = 1 << 20;

pub struct Ran {
    /// `None` when a signal ended it.
    pub code: Option<i32>,
    /// It ended well, but only because the last part of its pipe did: the part that failed, and its exit code.
    pub hidden: Option<(String, i32)>,
    pub timed_out: bool,
    /// Both streams, in the order they were written; past `MAX_OUTPUT` the middle is left out, and a line says so.
    pub output: String,
    pub took: Duration,
}

/// The mark a command's shell ends its output with.
pub(super) fn new_mark() -> String {
    format!("{MARK}{}", crate::task::request_id())
}

/// The shell for commands, and whether it is bash. On Windows that is the one git comes with, which need not be on the
/// path; the `bash` that is there may be another system's.
fn shell_program() -> &'static (PathBuf, bool) {
    static SHELL: LazyLock<(PathBuf, bool)> = LazyLock::new(|| {
        let known = [("/bin/bash", true), ("/bin/sh", false)];
        if !cfg!(windows) {
            let (path, bash) = known[usize::from(!Path::new(known[0].0).exists())];
            return (path.into(), bash);
        }
        let named = std::env::var_os("CLAUDE_CODE_GIT_BASH_PATH").map(PathBuf::from);
        let path = std::env::var_os("PATH").unwrap_or_default();
        let gits = std::env::split_paths(&path).filter(|dir| dir.join("git.exe").exists());
        let beside = gits.flat_map(|dir| {
            let up = dir
                .ancestors()
                .skip(1)
                .take(2)
                .map(Path::to_path_buf)
                .collect::<Vec<_>>();
            up.into_iter().map(|up| up.join("bin").join("bash.exe"))
        });
        match named.into_iter().chain(beside).find(|p| p.exists()) {
            Some(bash) => (bash, true),
            None => ("sh".into(), false),
        }
    });
    &SHELL
}

/// The shell that runs a command, through `wrap` (a sandbox and its arguments) when there is one. Its input and
/// output are the caller's to set. With a `mark` it ends its output with how the parts of its last pipe ended.
pub(crate) fn shell(command: &str, cwd: &Path, wrap: &[String], mark: Option<&str>) -> Command {
    let (shell, bash) = shell_program();
    let mut cmd = match wrap {
        [] => Command::new(shell),
        [program, args @ ..] => {
            let mut cmd = Command::new(program);
            cmd.args(args).arg(shell);
            cmd
        }
    };
    cmd.arg("-c")
        .arg(match mark {
            // `cargo test | tail` ends well however the tests went: bash says how each part of the pipe ended
            Some(mark) if *bash => format!("trap 'echo \"{mark} ${{PIPESTATUS[*]}}\" >&2' EXIT; {command}"),
            _ => command.to_string(),
        })
        .current_dir(cwd)
        // nobody is there to page, answer a prompt or watch a progress bar
        .envs([
            ("NO_COLOR", "1"),
            ("CARGO_TERM_COLOR", "never"),
            ("CARGO_TERM_PROGRESS_WHEN", "never"),
            ("PAGER", "cat"),
            ("GIT_PAGER", "cat"),
            ("GIT_TERMINAL_PROMPT", "0"),
        ]);
    super::os::command(&mut cmd);
    cmd
}

/// Takes the shell's mark out of an output, and returns how the parts of its last pipe ended.
pub(super) fn unmark(text: &mut String, mark: &str) -> Vec<i32> {
    let Some(at) = text.rfind(mark) else { return Vec::new() };
    let end = text[at..].find('\n').map_or(text.len(), |n| at + n + 1);
    let codes = text[at + mark.len()..end].split_whitespace();
    let parts = codes.filter_map(|code| code.parse::<i32>().ok()).collect();
    text.replace_range(at..end, "");
    parts
}

/// An output's start, its end once the start is full, and how much between them was dropped.
#[derive(Default)]
pub(super) struct Ends {
    pub start: Vec<u8>,
    pub end: Vec<u8>,
    pub dropped: usize,
}

impl Ends {
    /// Takes the next bytes in, and returns how many of them still belong to the start.
    pub fn add(&mut self, chunk: &[u8], in_start: usize) -> usize {
        let room = MAX_OUTPUT.saturating_sub(in_start).min(chunk.len());
        self.end.extend_from_slice(&chunk[room..]);
        if self.end.len() > 2 * MAX_END {
            self.dropped += self.end.len() - MAX_END;
            self.end.drain(..self.end.len() - MAX_END);
        }
        room
    }
}

/// The two ends of an output as one text, with a line for what was dropped between them.
pub(super) fn joined(start: &[u8], end: &[u8], dropped: usize) -> String {
    let mut text = String::from_utf8_lossy(start).into_owned();
    if dropped > 0 {
        text.push_str(&format!("\n[{dropped} bytes were left out here]\n"));
    }
    text.push_str(&String::from_utf8_lossy(end));
    text
}

/// Runs a shell command in `cwd`. Past `limit` it is killed with everything it started.
pub fn run(command: &str, cwd: &Path, limit: Duration, wrap: &[String]) -> std::io::Result<Ran> {
    let (mut reader, writer) = std::io::pipe()?;
    let mark = new_mark();
    let mut cmd = shell(command, cwd, wrap, Some(&mark));
    cmd.stdin(Stdio::null()).stdout(writer.try_clone()?).stderr(writer);
    let started = Instant::now();
    let running = Running::begin();
    let (mut child, group) = super::os::spawn(&mut cmd)?;
    drop(cmd); // its copies of the pipe's writing end, or the reader would never see the end
    let seen = Arc::new(Mutex::new(Ends::default()));
    let sink = seen.clone();
    let pump = std::thread::spawn(move || {
        let mut chunk = [0u8; 16 << 10];
        while let Ok(n) = reader.read(&mut chunk) {
            if n == 0 {
                break;
            }
            let mut all = sink.lock().unwrap_or_else(|e| e.into_inner());
            let had = all.start.len();
            let room = all.add(&chunk[..n], had);
            all.start.extend_from_slice(&chunk[..room]);
        }
    });
    let (mut timed_out, mut nap) = (false, Duration::from_millis(2));
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if running.cancelled() || started.elapsed() >= limit {
            timed_out = true;
            group.kill();
            let _ = child.kill();
            break child.wait()?;
        }
        std::thread::sleep(nap);
        nap = (nap * 2).min(Duration::from_millis(40));
    };
    let took = started.elapsed();
    // a server left in the background may hold the pipe open: its command is over, so it is not waited for
    let grace = Instant::now();
    while !pump.is_finished() && grace.elapsed() < Duration::from_millis(400) {
        std::thread::sleep(Duration::from_millis(5));
    }
    let all = std::mem::take(&mut *seen.lock().unwrap_or_else(|e| e.into_inner()));
    let mut text = joined(&all.start, &all.end, all.dropped);
    let parts = unmark(&mut text, &mark);
    Ok(Ran {
        code: status.code(),
        hidden: if status.success() {
            masked(command, &parts)
        } else {
            None
        },
        timed_out,
        output: clean(&text),
        took,
    })
}

/// Starts the line in which the shell says how each part of its last pipe ended.
const MARK: &str = "\u{1e}ringo-parts-";

/// The failure of a pipe's earlier part that the last one's success hides, as (its first words, its exit code).
pub(super) fn masked(command: &str, parts: &[i32]) -> Option<(String, i32)> {
    let said = last_pipe(command);
    let (_, earlier) = parts.split_last()?;
    earlier.iter().enumerate().find_map(|(i, &code)| {
        let said = if said.len() == parts.len() { said[i].trim() } else { "" };
        let word = said.split_whitespace().next().unwrap_or("");
        let finds = matches!(
            word,
            "grep" | "egrep" | "fgrep" | "rg" | "ugrep" | "diff" | "cmp" | "test" | "["
        );
        // 141: the reader (`head`) had enough; a search that finds nothing has not failed
        let fine = matches!(code, 0 | 141) || code == 1 && (finds || said.is_empty());
        let said = if said.is_empty() { "a part of the pipe" } else { said };
        (!fine).then(|| (super::clip(said, 60), code))
    })
}

/// The parts of the last pipe in a command: what stands between `|` after the last `;`, `&&`, `||` or line end, all
/// of them outside quotes and brackets.
fn last_pipe(command: &str) -> Vec<&str> {
    let (mut cuts, mut from, mut quote, mut depth) = (Vec::new(), 0, None, 0i32);
    let command = command.trim_end_matches(|c: char| c.is_whitespace() || c == ';');
    let bytes = command.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        match (quote, c) {
            (Some(q), _) if q == c => quote = None,
            (Some(b'\''), _) => {}
            (_, b'\\') => i += 1,
            (Some(_), _) => {}
            (None, b'"' | b'\'') => quote = Some(c),
            (None, b'(' | b'{') => depth += 1,
            (None, b')' | b'}') => depth -= 1,
            (None, b'\n' | b';') if depth == 0 => (cuts, from) = (Vec::new(), i + 1),
            (None, b'&' | b'|') if depth == 0 && bytes.get(i + 1) == Some(&c) => {
                (cuts, from) = (Vec::new(), i + 2);
                i += 1;
            }
            (None, b'|') if depth == 0 => cuts.push(i),
            _ => {}
        }
        i += 1;
    }
    let mut out = Vec::new();
    for cut in cuts.into_iter().chain([bytes.len()]) {
        out.push(command.get(from..cut).unwrap_or(""));
        from = cut + 1;
    }
    out
}

/// The text a person would be left looking at: no colour codes, and only the last state of a redrawn line.
pub fn clean(raw: &str) -> String {
    static ESCAPES: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\x1b(?:\[[0-9;?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)|[@-Z\\-_])").expect("escape codes")
    });
    let text = ESCAPES.replace_all(raw, "").replace("\r\n", "\n");
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let (body, end) = line.strip_suffix('\n').map_or((line, ""), |b| (b, "\n"));
        let last = body.trim_end_matches('\r').rsplit('\r').next().unwrap_or(body);
        out.extend(last.chars().filter(|c| !c.is_control() || *c == '\t'));
        out.push_str(end);
    }
    out
}

static ROUTINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^test .+ \.\.\. (?:ok|ignored.*)$|\bPASSED\b|^\s*[✓✔√] |^ok \d+|^\s*[.sx]+(?:\s+\[\s*\d+%\])?$|^--- PASS|^=== RUN",
        r"|^\s*(?:Compiling|Checking|Downloading|Downloaded|Fresh|Updating|Locking|Adding|Unpacking|Installing|Collecting|Requirement already|Using cached|Fetching|Building|Dirty|Removing) ",
    ))
    .expect("routine lines")
});
static TROUBLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i-u:\b(?:error|errors|failed|failure|failures|failing|panicked|exception|traceback|fatal|undefined reference|cannot find|not found|no such file|denied|unresolved)\b)|\w*(?:Error|Exception)\b|^E\s|^\s*[✕✗×] |^\s*● |^not ok|^FAIL|^--- FAIL|^---- |\bassert",
    )
    .expect("lines that tell of a failure")
});
static NO_TROUBLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i-u:\b(?:0|no) (?:error|fail))|^warning|\.\.\. ok$|^failures:$")
        .expect("lines that only sound like one")
});

/// One piece of an output: lines `from..=to` (1-based), shown whole or left out.
struct Piece {
    from: usize,
    to: usize,
    text: String,
}

/// At most about `budget` bytes of an output saved as `name`. Every line left out is named by the address that
/// shows it.
pub fn digest(output: &str, ok: bool, budget: usize, name: &str) -> String {
    digest_after(output, 0, ok, budget, name)
}

/// `digest` of what comes after the first `told` lines.
pub fn digest_after(output: &str, told: usize, ok: bool, budget: usize, name: &str) -> String {
    let lines: Vec<&str> = output.lines().skip(told).collect();
    let mut pieces: Vec<Piece> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let run = lines[i..].iter().take_while(|l| ROUTINE.is_match(l)).count();
        let text = super::clip(lines[i], 300);
        if run >= 4 {
            pieces.push(Piece {
                from: i + 1,
                to: i + run,
                text: format!("{text}\n… {} more like it", run - 1),
            });
            i += run;
            continue;
        }
        pieces.push(Piece {
            from: i + 1,
            to: i + 1,
            text,
        });
        i += 1;
    }
    while pieces.last().is_some_and(|p| p.text.trim().is_empty()) {
        pieces.pop();
    }
    let size = |p: &Piece| p.text.len() + 1;
    let mut keep = vec![pieces.iter().map(size).sum::<usize>() <= budget; pieces.len()];
    if keep.first() == Some(&false) {
        let mut left = budget;
        let mut take = |keep: &mut Vec<bool>, i: usize| -> bool {
            if keep[i] {
                return true;
            }
            let cost = size(&pieces[i]);
            if cost > left {
                return false;
            }
            left -= cost;
            keep[i] = true;
            true
        };
        let ends = |keep: &mut Vec<bool>, take: &mut dyn FnMut(&mut Vec<bool>, usize) -> bool, tail: usize| {
            let from = pieces.len().saturating_sub(tail);
            for i in (from..pieces.len()).rev() {
                take(keep, i);
            }
        };
        if ok {
            ends(&mut keep, &mut take, 12);
            for i in 0..pieces.len() {
                if !take(&mut keep, i) {
                    break;
                }
            }
        } else {
            ends(&mut keep, &mut take, 6);
            let mut said: HashSet<&str> = HashSet::new();
            let mut i = 0;
            while i < pieces.len() {
                let text = pieces[i].text.as_str();
                if !TROUBLE.is_match(text) || NO_TROUBLE.is_match(text) || !said.insert(text) {
                    i += 1;
                    continue;
                }
                // the line, one before it, and what follows until a blank line
                if i > 0 {
                    take(&mut keep, i - 1);
                }
                let mut n = 0;
                while i < pieces.len() && n < 16 && !pieces[i].text.trim().is_empty() {
                    take(&mut keep, i);
                    (i, n) = (i + 1, n + 1);
                }
            }
            // nothing that reads like a failure: the end is the best guess at what went wrong
            let mut tail = if said.is_empty() { 0 } else { usize::MAX / 2 };
            for i in (0..pieces.len()).rev() {
                tail += size(&pieces[i]);
                if tail > 1500 || !take(&mut keep, i) {
                    break;
                }
            }
        }
    }
    let mut out = String::new();
    let mut i = 0;
    while i < pieces.len() {
        if keep[i] {
            out.push_str(&pieces[i].text);
            out.push('\n');
            i += 1;
            continue;
        }
        let from = pieces[i].from;
        while i < pieces.len() && !keep[i] {
            i += 1;
        }
        let to = pieces[i - 1].to;
        out.push_str(&format!("… {name}:{}-{}\n", told + from, told + to));
    }
    out
}

/// `path:line` places a text names, first seen first.
pub fn places(text: &str) -> Vec<(String, usize)> {
    static PLACE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"File "([^"\n]+)", line (\d+)|([\w./@+-]*[\w@+-]\.[A-Za-z]{1,6})(?::(\d+)|\((\d+),\d+\))"#)
            .expect("a source location")
    });
    let mut out: Vec<(String, usize)> = Vec::new();
    for caps in PLACE.captures_iter(text) {
        let path = caps.get(1).or(caps.get(3)).map_or("", |m| m.as_str());
        let line = caps
            .get(2)
            .or(caps.get(4))
            .or(caps.get(5))
            .and_then(|m| m.as_str().parse().ok());
        if let Some(line) = line
            && line > 0
            && !out.iter().any(|(p, l)| p == path && *l == line)
        {
            out.push((path.to_string(), line));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_and_redrawn_lines_are_gone() {
        assert_eq!(
            clean("\x1b[31mred\x1b[0m\r\n10%\r50%\r100%\ndone\r\n"),
            "red\n100%\ndone\n"
        );
        assert_eq!(clean("\x1b]0;title\x07ok\ta"), "ok\ta");
    }

    #[test]
    fn a_failure_deep_in_a_long_log_is_shown_and_the_rest_is_addressed() {
        let mut log = String::new();
        for i in 0..900 {
            log.push_str(&format!("test case_{i} ... ok\n"));
        }
        log.push_str("noise one\n\n---- parses_a_range stdout ----\nthread 'x' panicked at src/a.rs:12:5:\n  left: 1\n right: 2\n\n");
        for i in 0..400 {
            log.push_str(&format!("log line {i} with some words on it\n"));
        }
        log.push_str("test result: FAILED. 900 passed; 1 failed\n");
        let shown = digest(&log, false, 1200, "@4");
        assert!(shown.len() < 1500, "{}", shown.len());
        for must in ["panicked at src/a.rs:12:5", " right: 2", "1 failed", "… @4:"] {
            assert!(shown.contains(must), "{must} in {shown}");
        }
        assert_eq!(places(&shown), [("src/a.rs".to_string(), 12)]);
        assert_eq!(digest("a\nb\n", true, 100, "@1"), "a\nb\n");
        let passed = "test a ... ok\n".repeat(900) + "test result: ok. 900 passed; 0 failed\n";
        assert_eq!(
            digest(&passed, true, 1200, "@4"),
            "test a ... ok\n… 899 more like it\ntest result: ok. 900 passed; 0 failed\n"
        );
    }

    #[test]
    fn two_failures_that_differ_by_one_token_are_both_told() {
        let log = format!(
            "error: expected 1\n\n{}error: expected 2\n\n",
            "filler line of text\n".repeat(200)
        );
        let shown = digest(&log, false, 600, "@1");
        assert!(shown.contains("expected 1") && shown.contains("expected 2"), "{shown}");
    }

    #[test]
    fn places_in_the_shapes_tools_print() {
        let text =
            "  --> cli/src/a.rs:3:9\nFile \"x/b.py\", line 7, in go\nsrc/c.ts(4,2): error TS1\nversion 1.2:30 at 10:45";
        assert_eq!(
            places(text),
            [("cli/src/a.rs".into(), 3), ("x/b.py".into(), 7), ("src/c.ts".into(), 4)]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_command_keeps_its_order_stops_at_its_limit_and_does_not_wait_for_a_server() {
        let dir = std::env::temp_dir();
        let r = run("echo a; echo b >&2; echo c; exit 3", &dir, Duration::from_secs(20), &[]).unwrap();
        assert_eq!((r.code, r.output.as_str(), r.timed_out), (Some(3), "a\nb\nc\n", false));
        let r = run("echo up; sleep 30", &dir, Duration::from_millis(200), &[]).unwrap();
        assert!(r.timed_out && r.output == "up\n" && r.took < Duration::from_secs(10));
        let started = Instant::now();
        let r = run("sleep 5 & echo on", &dir, Duration::from_secs(20), &[]).unwrap();
        assert!(r.output == "on\n" && started.elapsed() < Duration::from_secs(4));
        // through another program, the exit code, the parts of a pipe and the time limit are still the command's own
        let wrap = ["/usr/bin/env".to_string(), "WRAPPED=yes".to_string()];
        let r = run("echo $WRAPPED; exit 4", &dir, Duration::from_secs(20), &wrap).unwrap();
        assert_eq!((r.code, r.output.as_str()), (Some(4), "yes\n"));
        let r = run("sleep 30", &dir, Duration::from_millis(200), &wrap).unwrap();
        assert!(r.timed_out && r.took < Duration::from_secs(10));
        if Path::new("/bin/bash").exists() {
            let run = |command: &str| {
                let r = run(command, &dir, Duration::from_secs(20), &[]).unwrap();
                assert_eq!(r.code, Some(0), "{command}");
                (r.hidden, r.output)
            };
            // a test run cut short by `tail` does not pass for a good one
            assert_eq!(
                run("cd . && (echo bad; exit 101) | tail -1"),
                (Some(("(echo bad; exit 101)".into(), 101)), "bad\n".into())
            );
            let both = "echo x | cat; (exit 7) 2>&1 | grep -E 'a|b' | cat";
            assert_eq!(run(both).0, Some(("(exit 7) 2>&1".into(), 7)));
            assert_eq!(run("false | cat;").0, Some(("false".into(), 1)));
            // also when there is more output than is kept, whose end is the part that tells
            let (hidden, output) = run("(yes | head -c 40000000; echo last; exit 3) | cat");
            assert_eq!(hidden.map(|h| h.1), Some(3));
            assert!(output.contains("bytes were left out here]") && output.ends_with("last\n"));
            for fine in [
                "yes | head -1",
                "echo a | grep b | cat",
                "false; true",
                "false || true",
                "cd .; false | cat; grep zz /dev/null | cat",
            ] {
                assert_eq!(run(fine).0, None, "{fine}");
            }
        }
    }
}
