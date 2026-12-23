//! Commands that may outlive a call. Each has a small process of its own (`ringo do --keep DIR`) that reads its output,
//! notes how it ended and stops it when it should be. The tool's server comes and goes with an agent's CLI, between
//! turns too; the command goes on, and the next server finds it by its number.
//!
//! In the command's folder: `lock` (held while its process lives), `job.json` (what runs; `spec.json` until that holds
//! the lock), `out` and `tail` (the output), `screen` (what stands on its terminal), `typed/` (what its input is still
//! to get), `closed` (that has ended), `stop` (it is to end), `end.json` (how it ended).

mod keeper;

use super::cage::{Access, Mended};
use super::exec::{self, Ran};
use super::keys::Typed;
pub use super::os::is_there;
use super::screen::Shown;
pub use keeper::{Held, begin, keep};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Commands of one conversation that may run in the background at once.
pub const MOST: usize = 12;
const TYPED: &str = "typed";

/// How something typed got to a program. Written beside its file when there is anything to say.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Taken {
    /// Not all of it: the program takes no more.
    pub lost: bool,
    /// Its terminal did not show it, as for a password.
    pub unseen: bool,
}

impl Taken {
    fn file(typed: &Path) -> PathBuf {
        typed.with_extension("taken")
    }

    /// What is known of the message that was in this file.
    pub fn of(typed: &Path) -> Self {
        let file = Self::file(typed);
        let taken = json(&file).unwrap_or_default();
        let _ = std::fs::remove_file(file);
        taken
    }
}

/// Where a command's input comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Input {
    /// It ends at once.
    #[default]
    None,
    /// What is typed. Until then it stays open with nothing in it: programs that serve or watch often exit where their
    /// input ends.
    Pipe,
    /// A terminal of its own, which its output goes to as well.
    Terminal,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Spec {
    pub command: String,
    /// A helper's task, whose report is waited for in this folder. `command` is then its line for the reader.
    #[serde(default)]
    pub helper: Option<PathBuf>,
    pub cwd: PathBuf,
    pub wrap: Vec<String>,
    /// What the sandbox it was started in lets it do, which goes for what is typed into it too. `None`: there is none.
    #[serde(default)]
    pub held: Option<Access>,
    /// The process this command is stopped with: Ringo's shell.
    pub owner: Option<u32>,
    #[serde(default)]
    pub input: Input,
    pub mark: String,
    /// Milliseconds since 1970.
    pub started: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct End {
    /// `None` when a signal ended it.
    pub code: Option<i32>,
    /// Why Ringo stopped it, when it did.
    pub why: Option<String>,
    pub ms: u64,
    /// Something it started still runs.
    #[serde(default)]
    pub left: bool,
    /// What it made that git would run later, and that was undone (`cage::Watched`).
    #[serde(default)]
    pub mended: Mended,
}

pub fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |d| d.as_millis() as u64)
}

/// One command's folder.
#[derive(Clone, Debug)]
pub struct Kept {
    pub n: u32,
    pub dir: PathBuf,
    pub spec: Spec,
}

fn folder(state: &Path) -> PathBuf {
    state.join("kept")
}

fn json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

impl Kept {
    pub fn at(state: &Path, n: u32) -> Option<Self> {
        let dir = folder(state).join(n.to_string());
        let spec = json(&dir.join("job.json"))?;
        Some(Self { n, dir, spec })
    }

    /// The commands kept under this state folder, oldest first.
    pub fn all(state: &Path) -> Vec<Self> {
        let names = std::fs::read_dir(folder(state)).into_iter().flatten().flatten();
        let mut numbers: Vec<u32> = names.filter_map(|e| e.file_name().to_str()?.parse().ok()).collect();
        numbers.sort_unstable();
        numbers.into_iter().filter_map(|n| Self::at(state, n)).collect()
    }

    /// The one that `type @N` or `type` goes into.
    pub fn typed_into(state: &Path, n: Option<u32>) -> Option<Self> {
        if let Some(n) = n {
            return Self::at(state, n);
        }
        let mut all = Self::all(state);
        all.retain(Self::takes_input);
        all.pop().filter(|_| all.is_empty())
    }

    /// Whether it runs and something can be typed into it.
    pub fn takes_input(&self) -> bool {
        self.spec.input != Input::None && self.end().is_none() && self.alive()
    }

    pub fn end(&self) -> Option<End> {
        json(&self.dir.join("end.json"))
    }

    /// Whether its process is there: the command runs, or something it started does.
    pub fn alive(&self) -> bool {
        let lock = std::fs::File::open(self.dir.join("lock"));
        lock.is_ok_and(|l| matches!(l.try_lock(), Err(std::fs::TryLockError::WouldBlock)))
    }

    /// The output so far, as a person would read it, and how the parts of its last pipe ended.
    fn output(&self) -> (String, Vec<i32>) {
        let start = std::fs::read(self.dir.join("out")).unwrap_or_default();
        let tail = std::fs::read(self.dir.join("tail")).unwrap_or_default();
        let cut = tail.iter().position(|b| *b == b'\n').map_or(0, |i| i + 1);
        let dropped = String::from_utf8_lossy(&tail[..cut]).trim().parse().unwrap_or(0);
        if self.spec.input == Input::Terminal {
            return (self.on_terminal(start, &tail[cut..], dropped), Vec::new());
        }
        let mut text = exec::joined(&start, &tail[cut..], dropped);
        let parts = exec::unmark(&mut text, &self.spec.mark);
        (exec::clean(&text), parts)
    }

    /// What scrolled off a terminal, and what stands on it.
    fn on_terminal(&self, mut scrolled: Vec<u8>, tail: &[u8], dropped: usize) -> String {
        let (after, shown) = self.screen();
        scrolled.truncate(after);
        let mut text = exec::joined(&scrolled, tail, dropped);
        text.push_str(&shown.text);
        for row in shown.full.iter().flatten() {
            text.push('\n');
            text.push_str(row);
        }
        text
    }

    fn screen(&self) -> (usize, Shown) {
        #[derive(Default, Deserialize)]
        struct Saved {
            after: usize,
            shown: Shown,
        }
        let saved: Saved = json(&self.dir.join("screen")).unwrap_or_default();
        (saved.after, saved.shown)
    }

    /// What stands on its terminal, when it was given one.
    pub fn shown(&self) -> Option<Shown> {
        (self.spec.input == Input::Terminal).then(|| self.screen().1)
    }

    /// Whether the command is over and something it started goes on.
    pub fn left(&self) -> bool {
        self.end().is_some_and(|e| e.left) && self.alive()
    }

    /// Its end was told already; only what it left behind is still of interest.
    pub fn is_told(&self) -> bool {
        self.dir.join("told").exists()
    }

    pub fn mark_told(&self) {
        let _ = std::fs::write(self.dir.join("told"), b"");
    }

    /// Changes whenever there is more to read.
    pub fn size(&self) -> (u64, u64, Option<SystemTime>) {
        let size = |name: &str| std::fs::metadata(self.dir.join(name)).map_or(0, |m| m.len());
        let drawn = std::fs::metadata(self.dir.join("screen")).and_then(|m| m.modified());
        (size("out"), size("tail"), drawn.ok())
    }

    pub fn text(&self) -> String {
        self.output().0
    }

    pub fn running_for(&self) -> Duration {
        Duration::from_millis(now().saturating_sub(self.spec.started))
    }

    /// What came of it, once it is over. One whose process was itself killed is over too, and nobody saw how.
    pub fn ran(&self) -> Option<(Ran, Option<String>)> {
        let end = match self.end() {
            Some(end) => end,
            None if self.alive() => return None,
            // it may have ended between the two looks
            None => self.end().unwrap_or(End {
                code: None,
                why: Some("it is gone, and nobody saw how it ended".into()),
                ms: 0,
                left: false,
                mended: Mended::default(),
            }),
        };
        let (output, parts) = self.output();
        let hidden = (end.code == Some(0))
            .then(|| exec::masked(&self.spec.command, &parts))
            .flatten();
        let ran = Ran {
            code: end.code,
            hidden,
            timed_out: false,
            output,
            took: Duration::from_millis(end.ms),
        };
        Some((ran, end.why))
    }

    /// Has the command and what it started ended: at once, and after two seconds for good. Says whether there was
    /// anybody to tell. Its process looks for the word itself: by the time a signal is sent, the number it goes to may
    /// be another's.
    pub fn ask_to_stop(&self) -> bool {
        self.alive() && std::fs::write(self.dir.join("stop"), b"").is_ok()
    }

    /// Stops the command and what it started, and waits until they are gone. Says whether they are.
    pub fn stop(&self) -> bool {
        if self.ask_to_stop() {
            let asked = std::time::Instant::now();
            while self.alive() && asked.elapsed() < Duration::from_secs(6) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        !self.alive()
    }

    /// Hands it what is typed. The file is gone once all of it was written to the program, or could not be (`Taken`).
    pub fn give(&self, typed: &Typed) -> std::io::Result<PathBuf> {
        let dir = self.dir.join(TYPED);
        super::state::private_dir(&dir)?;
        let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let file = dir.join(format!("{:020}", since.as_nanos()));
        super::state::put(&file, &serde_json::to_vec(typed)?)?;
        Ok(file)
    }

    /// Its input ended, by ctrl-d or because the program closed it.
    pub fn is_closed(&self) -> bool {
        self.dir.join("closed").exists()
    }

    pub fn remove(&self) {
        // without this file it is not seen, should the folder not go at once
        let _ = std::fs::remove_file(self.dir.join("job.json"));
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
