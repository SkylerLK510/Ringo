//! The process that keeps one command: it starts it, writes down what it says and how it ended, hands it what is
//! typed, and stops it when it should be.

use super::{End, Input, Kept, Spec, TYPED, Taken, folder, json, now};
use crate::workbench::cage::{Mended, Watched};
use crate::workbench::exec::{self, Ends};
use crate::workbench::keys::Typed;
use crate::workbench::os::{self, Group, Owner};
use crate::workbench::screen::Screen;
use crate::workbench::state::{private_dir, put};
use crate::workbench::{helper, keys};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// A command this process started and still answers for: when it is dropped, or this process ends, the command is
/// stopped, unless it was let go.
pub struct Held {
    pub kept: Kept,
    child: Child,
    leash: ChildStdin,
}

impl Held {
    /// From here on the command runs until it ends or is stopped by its number. The caller reaps the process.
    pub fn let_go(mut self) -> Child {
        let _ = self.leash.write_all(b"g");
        self.child
    }

    /// Reaps the process of a command that is over.
    pub fn done(mut self) {
        drop(self.leash);
        let _ = self.child.wait();
    }
}

/// Starts a command as number `n` under `state`. `keeper` is Ringo's own program.
pub fn begin(state: &Path, n: u32, keeper: &Path, spec: Spec) -> std::io::Result<Held> {
    let dir = folder(state).join(n.to_string());
    private_dir(&dir)?;
    let started = start(&dir, keeper, &spec);
    if started.is_err() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    let (child, leash) = started?;
    let kept = Kept { n, dir, spec };
    Ok(Held { kept, child, leash })
}

fn start(dir: &Path, keeper: &Path, spec: &Spec) -> std::io::Result<(Child, ChildStdin)> {
    put(&dir.join("spec.json"), &serde_json::to_vec(spec)?)?;
    let mut cmd = Command::new(keeper);
    cmd.args(["do", "--keep"]).arg(dir);
    cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = os::spawn_apart(&mut cmd)?;
    let leash = child.stdin.take().ok_or(std::io::ErrorKind::BrokenPipe)?;
    // it can be seen once its process holds the lock, or somebody else who looks would take it for one that is gone
    let (since, there) = (Instant::now(), dir.join("job.json"));
    while !there.exists() {
        if child.try_wait()?.is_some() || since.elapsed() > Duration::from_secs(20) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::other("the process that keeps it did not come up"));
        }
        std::thread::sleep(Duration::from_micros(500));
    }
    Ok((child, leash))
}

static LOOSE: AtomicBool = AtomicBool::new(false);
static CUT: AtomicBool = AtomicBool::new(false);

/// The process of one command, from its start to the end of everything it started.
pub fn keep(dir: &Path) -> i32 {
    os::catch_signals();
    std::thread::spawn(|| {
        let mut byte = [0u8];
        match std::io::stdin().lock().read(&mut byte) {
            Ok(1) => LOOSE.store(true, SeqCst),
            _ => CUT.store(true, SeqCst),
        }
    });
    // held as long as this process lives
    let lock = File::create(dir.join("lock"));
    if !lock.as_ref().is_ok_and(|l| l.try_lock().is_ok()) {
        return 2;
    }
    let Some(spec) = json::<Spec>(&dir.join("spec.json")) else {
        return 2;
    };
    if std::fs::rename(dir.join("spec.json"), dir.join("job.json")).is_err() {
        return 2;
    }
    let done = watch(dir, &spec);
    let Err(e) = done else { return 0 };
    if !dir.join("end.json").exists() {
        let end = End {
            code: None,
            why: Some(format!("it could not start: {e}")),
            ms: 0,
            left: false,
            mended: Mended::default(),
        };
        let _ = put(&dir.join("end.json"), &serde_json::to_vec(&end).unwrap_or_default());
    }
    1
}

/// Why the command has to end now.
fn reason(dir: &Path, owner: Option<&Owner>) -> Option<&'static str> {
    if os::was_told_to_stop() || dir.join("stop").exists() {
        return Some("stopped");
    }
    if CUT.load(SeqCst) && !LOOSE.load(SeqCst) {
        return Some("stopped with the call that started it");
    }
    owner.is_some_and(Owner::is_gone).then_some("stopped when Ringo closed")
}

fn locked<T>(all: &Mutex<T>) -> MutexGuard<'_, T> {
    all.lock().unwrap_or_else(|e| e.into_inner())
}

/// What an agent types is not for the owner's own histories, which are closed to it as well.
#[cfg(unix)]
const NO_HISTORY: [(&str, &str); 7] = [
    ("HISTFILE", ""),
    ("LESSHISTFILE", "-"),
    ("MYSQL_HISTFILE", "/dev/null"),
    ("NODE_REPL_HISTORY", ""),
    ("PSQL_HISTORY", "/dev/null"),
    ("PYTHON_HISTORY", "/dev/null"),
    ("SQLITE_HISTORY", "/dev/null"),
];

/// Where a command's output goes: a file up to its largest size, and past that the end of it.
struct Log {
    out: File,
    written: usize,
    ends: Ends,
    news: bool,
}

impl Log {
    fn add(&mut self, bytes: &[u8]) {
        let room = if self.written + bytes.len() <= exec::MAX_OUTPUT {
            bytes.len()
        } else {
            self.news = true;
            self.ends.add(bytes, self.written)
        };
        let _ = self.out.write_all(&bytes[..room]);
        self.written += room;
    }

    fn save_tail(&mut self, dir: &Path) {
        if std::mem::take(&mut self.news) {
            let mut bytes = format!("{}\n", self.ends.dropped).into_bytes();
            bytes.extend_from_slice(&self.ends.end);
            let _ = put(&dir.join("tail"), &bytes);
        }
    }
}

/// What is to be done with a command's input, in order.
enum Act {
    Write(Vec<u8>),
    /// A program that draws takes keys one at a time, and text that comes with its Enter for something pasted.
    Pause,
    Close,
    /// That was all of a message; this is its file, and whether the terminal shows what is typed.
    Done {
        file: PathBuf,
        unseen: bool,
    },
}

/// Writes on a thread of its own, since a program that does not read makes a writer wait.
fn writer(to: File, closed: PathBuf, acts: Receiver<Act>) {
    let (mut to, mut lost) = (Some(to), false);
    for act in acts {
        match act {
            Act::Write(bytes) => {
                let written = to
                    .as_mut()
                    .is_some_and(|to| to.write_all(&bytes).and_then(|()| to.flush()).is_ok());
                if !written {
                    (to, lost) = (None, true);
                    let _ = std::fs::write(&closed, b"");
                }
            }
            Act::Pause => std::thread::sleep(Duration::from_millis(25)),
            Act::Close => {
                to = None;
                let _ = std::fs::write(&closed, b"");
            }
            Act::Done { file, unseen } => {
                let taken = Taken { lost, unseen };
                if (lost || unseen)
                    && let Ok(text) = serde_json::to_vec(&taken)
                {
                    let _ = put(&Taken::file(&file), &text);
                }
                let _ = std::fs::remove_file(file);
                lost = false;
            }
        }
    }
}

/// A terminal that hands on whole lines drops what a line has past its longest length. Ctrl-d in the middle of one
/// hands on what there is so far.
fn in_parts(lines: &str) -> String {
    const LONGEST: usize = 900;
    let mut out = String::with_capacity(lines.len());
    for line in lines.split_inclusive('\r') {
        let mut rest = line;
        while rest.len() > LONGEST {
            let (part, after) = rest.split_at(rest.floor_char_boundary(LONGEST));
            out.push_str(part);
            out.push('\x04');
            rest = after;
        }
        out.push_str(rest);
    }
    out
}

/// How something typed gets to a program: through a terminal with this screen, or a pipe. `lines`: the terminal hands
/// on whole lines.
fn acts(typed: &Typed, screen: Option<&Screen>, lines: bool) -> Vec<Act> {
    let mut out = Vec::new();
    match (typed, screen) {
        (Typed::Text(text), None) => out.push(Act::Write(format!("{text}\n").into_bytes())),
        (Typed::Text(text), Some(screen)) => {
            let typed = text.replace('\n', "\r");
            out.push(Act::Write(match screen.paste_marks && text.contains('\n') {
                true => format!("\x1b[200~{typed}\x1b[201~").into_bytes(),
                false if lines => in_parts(&typed).into_bytes(),
                false => typed.into_bytes(),
            }));
            out.push(Act::Pause);
            out.push(Act::Write(b"\r".to_vec()));
        }
        (Typed::Keys(all), None) => out.extend(all.iter().filter(|k| *k != "ctrl-c").map(|key| match key.as_str() {
            "ctrl-d" => Act::Close,
            "enter" => Act::Write(b"\n".to_vec()),
            key => Act::Write(keys::bytes(key, false)),
        })),
        (Typed::Keys(all), Some(screen)) => {
            for (i, key) in all.iter().enumerate() {
                // what follows an Esc at once would be taken for a key held with Alt
                let pauses = if i > 0 && all[i - 1] == "esc" {
                    4
                } else {
                    usize::from(i > 0)
                };
                out.extend(std::iter::repeat_with(|| Act::Pause).take(pauses));
                out.push(Act::Write(keys::bytes(key, screen.app_keys)));
            }
        }
    }
    out
}

/// What was typed and is not in `taken` yet, oldest first. It is in there from then on, for as long as its file is.
/// The names are times, and a clock may be set back.
fn new_typed(dir: &Path, taken: &mut BTreeSet<PathBuf>) -> Vec<PathBuf> {
    let files = std::fs::read_dir(dir.join(TYPED)).into_iter().flatten().flatten();
    let is_message = |p: &PathBuf| {
        p.file_name()
            .is_some_and(|n| n.as_encoded_bytes().iter().all(u8::is_ascii_digit))
    };
    let there: BTreeSet<PathBuf> = files.map(|e| e.path()).filter(is_message).collect();
    let new = there.difference(taken).cloned().collect();
    *taken = there;
    new
}

fn watch(dir: &Path, spec: &Spec) -> std::io::Result<()> {
    let mut cmd = match &spec.helper {
        Some(tasks) => {
            let mut cmd = Command::new(std::env::current_exe()?);
            cmd.args(["do", "--helper"]).arg(tasks);
            cmd.arg(dir.file_name().unwrap_or_default());
            os::command(&mut cmd);
            cmd
        }
        None => {
            let mark = (spec.input != Input::Terminal).then_some(spec.mark.as_str());
            exec::shell(&spec.command, &spec.cwd, &spec.wrap, mark)
        }
    };
    #[cfg(unix)]
    let mut terminal = None;
    let screen = (spec.input == Input::Terminal).then(|| Arc::new(Mutex::new(Screen::default())));
    // the writing end is held here to the last, so that an input nothing is typed into neither ends nor says anything
    let (mut reader, input): (Box<dyn Read + Send>, Option<File>) = match spec.input {
        #[cfg(unix)]
        Input::Terminal => {
            use crate::workbench::screen::{COLS, ROWS};
            let pair = os::Terminal::open(ROWS, COLS)?;
            pair.give(&mut cmd)?;
            cmd.env("TERM", "xterm-256color").env("GIT_TERMINAL_PROMPT", "1");
            cmd.envs(NO_HISTORY);
            let (reader, input) = (pair.outer.try_clone()?, pair.outer.try_clone()?);
            terminal = Some(pair);
            (Box::new(reader), Some(input))
        }
        #[cfg(not(unix))]
        Input::Terminal => return Err(std::io::ErrorKind::Unsupported.into()),
        _ => {
            let (reader, output) = std::io::pipe()?;
            cmd.stdout(output.try_clone()?).stderr(output);
            let input = match spec.input {
                Input::Pipe => {
                    let (read, write) = std::io::pipe()?;
                    cmd.stdin(read);
                    #[cfg(unix)]
                    let write = File::from(std::os::fd::OwnedFd::from(write));
                    #[cfg(windows)]
                    let write = File::from(std::os::windows::io::OwnedHandle::from(write));
                    Some(write)
                }
                _ => {
                    cmd.stdin(Stdio::null());
                    None
                }
            };
            (Box::new(reader), input)
        }
    };
    let owner = spec.owner.map(Owner::of);
    let log = Arc::new(Mutex::new(Log {
        out: File::create(dir.join("out"))?,
        written: 0,
        ends: Ends::default(),
        news: false,
    }));
    let mut watched = spec.held.as_ref().and_then(|held| Watched::new(&spec.cwd, held));
    let (mut mended, mut looked) = (Mended::default(), Instant::now());
    let started = Instant::now();
    let (mut child, group) = os::spawn(&mut cmd)?;
    drop(cmd); // its copies of the pipe's writing end, or the reader would never see the end
    let mut group: Option<Group> = Some(group);
    let hand: Option<Sender<Act>> = input.map(|input| {
        let (hand, acts) = channel();
        let closed = dir.join("closed");
        std::thread::spawn(move || writer(input, closed, acts));
        hand
    });
    let pump = std::thread::spawn({
        let (log, screen, hand) = (log.clone(), screen.clone(), hand.clone());
        move || {
            let mut chunk = [0u8; 16 << 10];
            // a terminal whose last program is gone answers with an error, not an end
            while let Ok(n @ 1..) = reader.read(&mut chunk) {
                let Some(screen) = &screen else {
                    locked(&log).add(&chunk[..n]);
                    continue;
                };
                let mut screen = locked(screen);
                screen.feed(&chunk[..n]);
                let replies = screen.take_replies();
                if let Some(hand) = hand.as_ref().filter(|_| !replies.is_empty()) {
                    let _ = hand.send(Act::Write(replies));
                }
            }
        }
    });
    let save = || {
        let mut log = locked(&log);
        if let Some(mut screen) = screen.as_deref().map(locked)
            && std::mem::take(&mut screen.changed)
        {
            log.add(screen.take_scrolled().as_bytes());
            // whoever reads both files has to know where the one leaves off
            let shown = serde_json::json!({"after": log.written, "shown": screen.shown()});
            let _ = put(&dir.join("screen"), shown.to_string().as_bytes());
        }
        log.save_tail(dir);
    };
    let (mut why, mut asked): (Option<&str>, Option<Instant>) = (None, None);
    let (mut nap, mut saved, mut over, mut closing) = (Duration::from_millis(2), Instant::now(), None, None::<Instant>);
    let mut handed = BTreeSet::new();
    loop {
        if over.is_none()
            && let Some(status) = child.try_wait()?
        {
            over = Some((status, started.elapsed()));
            closing = Some(Instant::now());
            nap = Duration::from_millis(2);
        }
        // the number is the group's for as long as there is anybody in it, and may be another's after that
        if over.is_some() && group.as_ref().is_some_and(|g| !g.is_there()) {
            group = None;
        }
        // held until then: some systems drop what was not read when the last one leaves a terminal
        #[cfg(unix)]
        if closing.is_some_and(|c| c.elapsed() > Duration::from_millis(20))
            && let Some(terminal) = &mut terminal
        {
            terminal.inner = None;
        }
        // what it wrote last is read before its end is told; one it left behind may go on for good
        let left = !pump.is_finished() || group.is_some();
        if let Some((status, took)) = over
            && closing.is_some_and(|c| !left || c.elapsed() > Duration::from_millis(400))
        {
            save();
            watched.iter_mut().for_each(|w| w.mend(&mut mended));
            let end = End {
                code: status.code(),
                why: why.map(Into::into),
                ms: took.as_millis() as u64,
                left,
                mended: std::mem::take(&mut mended),
            };
            put(&dir.join("end.json"), &serde_json::to_vec(&end)?)?;
            closing = None;
        }
        if over.is_some() && closing.is_none() && !left {
            break;
        }
        why = why.or_else(|| reason(dir, owner.as_ref()));
        if why.is_some() || asked.is_some() {
            let asked = *asked.get_or_insert_with(|| {
                group.iter().for_each(Group::ask_to_end);
                nap = Duration::from_millis(2);
                Instant::now()
            });
            if asked.elapsed() > Duration::from_secs(2) {
                group.iter().for_each(Group::kill);
                if over.is_some() && closing.is_none() {
                    break; // what is left has put itself in a session of its own
                }
            }
        }
        if let Some(hand) = &hand {
            for file in new_typed(dir, &mut handed) {
                #[cfg(unix)]
                let (lines, hides) = terminal
                    .as_ref()
                    .map_or((false, false), |t| (t.takes_lines(), t.hides()));
                #[cfg(not(unix))]
                let (lines, hides) = (false, false);
                if let Some(typed) = json::<Typed>(&file) {
                    let on = screen.as_deref().map(locked);
                    if on.is_none() && matches!(&typed, Typed::Keys(all) if all.iter().any(|k| k == "ctrl-c")) {
                        group.iter().for_each(Group::interrupt);
                        // A Windows child can lose the hidden console or ignore Ctrl+C.
                        // Give it the same grace period as stop, then end only this job.
                        #[cfg(windows)]
                        asked.get_or_insert_with(Instant::now);
                    }
                    acts(&typed, on.as_deref(), lines)
                        .into_iter()
                        .for_each(|act| drop(hand.send(act)));
                }
                let unseen = lines && hides;
                let _ = hand.send(Act::Done { file, unseen });
                // an answer is waited for now
                nap = Duration::from_millis(2);
            }
        }
        if saved.elapsed() > Duration::from_millis(if screen.is_some() { 30 } else { 500 }) {
            save();
            saved = Instant::now();
        }
        if let Some(watched) = watched.as_mut().filter(|_| looked.elapsed() > Duration::from_secs(2)) {
            watched.mend(&mut mended);
            looked = Instant::now();
        }
        std::thread::sleep(nap);
        let slow = started.elapsed() > Duration::from_secs(5) && asked.is_none() && closing.is_none();
        nap = (nap * 2).min(Duration::from_millis(if slow { 150 } else { 25 }));
    }
    save();
    watched.iter_mut().for_each(|w| w.mend(&mut mended));
    if let (Some(tasks), true) = (&spec.helper, why.is_some()) {
        let n = dir.file_name().and_then(|n| n.to_str()?.parse().ok());
        n.into_iter().for_each(|n| helper::withdraw(tasks, n));
    }
    Ok(())
}

impl Spec {
    pub fn new(command: &str, cwd: &Path, wrap: &[String], owner: Option<u32>, input: Input) -> Self {
        Self {
            command: command.into(),
            helper: None,
            cwd: cwd.into(),
            wrap: wrap.to_vec(),
            held: None,
            owner,
            input,
            mark: exec::new_mark(),
            started: now(),
        }
    }
}
