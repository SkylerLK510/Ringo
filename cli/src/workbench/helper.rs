//! Helpers: turns of their own that an agent starts from a script (`agent TASK`) and hears back from. Ringo's shell
//! runs them as it runs any turn, so what they may do, what they cost and who may stop them is decided there. Here is
//! only how a task gets to the shell and the report back: a kept command (`kept`) that hands over the one and waits
//! for the other, so waiting, stopping and hearing of the end work as for any command in the background.
//!
//! In the folder: `N.json` (a task the shell has not taken yet), `N.answer` (the report), `N.stop` (no longer wanted).

use super::script::Brief;
use super::state::{private_dir, put};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub task: String,
    pub edit: bool,
    pub name: Option<String>,
    pub after: Option<u32>,
}

/// Where an agent whose tool keeps its state in `state` leaves tasks.
pub fn folder(state: &Path) -> PathBuf {
    state.join("agents")
}

pub fn answer_file(dir: &Path, n: u32) -> PathBuf {
    dir.join(format!("{n}.answer"))
}

fn task_file(dir: &Path, n: u32) -> PathBuf {
    dir.join(format!("{n}.json"))
}

fn stop_file(dir: &Path, n: u32) -> PathBuf {
    dir.join(format!("{n}.stop"))
}

/// Leaves a task for the shell to take.
pub fn hand_over(state: &Path, n: u32, brief: &Brief) -> std::io::Result<PathBuf> {
    let dir = folder(state);
    private_dir(&dir)?;
    let task = Task {
        task: brief.task.clone(),
        edit: brief.edit,
        name: brief.name.clone(),
        after: brief.after,
    };
    put(&task_file(&dir, n), &serde_json::to_vec(&task)?)?;
    Ok(dir)
}

fn numbered(dir: &Path, end: &str) -> Vec<u32> {
    let names = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let number = |e: std::fs::DirEntry| e.file_name().to_str()?.strip_suffix(end)?.parse().ok();
    let mut all: Vec<u32> = names.filter_map(number).collect();
    all.sort_unstable();
    all
}

/// The tasks nobody has taken yet, oldest first.
pub fn waiting(dir: &Path) -> Vec<u32> {
    numbered(dir, ".json")
}

/// Takes a task: from here on it is the caller's to answer. `None` when it was withdrawn or cannot be read.
pub fn take(dir: &Path, n: u32) -> Option<Task> {
    let text = std::fs::read(task_file(dir, n));
    let _ = std::fs::remove_file(task_file(dir, n));
    serde_json::from_slice(&text.ok()?).ok()
}

/// Those whose report nobody waits for any more; each is told once.
pub fn stopped(dir: &Path) -> Vec<u32> {
    let all = numbered(dir, ".stop");
    for n in &all {
        let _ = std::fs::remove_file(stop_file(dir, *n));
    }
    all
}

/// Takes back a task: one nobody took is gone, and whoever took it is told to stop.
pub fn withdraw(dir: &Path, n: u32) {
    let _ = std::fs::remove_file(task_file(dir, n));
    if !answer_file(dir, n).exists() {
        let _ = put(&stop_file(dir, n), b"");
    }
}

/// Waits for the report on task `n` and prints it (`ringo do --helper DIR N`).
pub fn wait(dir: &Path, n: u32) -> i32 {
    use std::io::Write;
    let answer = answer_file(dir, n);
    let mut nap = Duration::from_millis(20);
    loop {
        if let Ok(text) = std::fs::read(&answer) {
            let _ = std::fs::remove_file(&answer);
            let answer: serde_json::Value = serde_json::from_slice(&text).unwrap_or_default();
            let text = answer["text"].as_str().unwrap_or("").trim_end();
            let _ = writeln!(std::io::stdout(), "{text}");
            return i32::from(answer["ok"] != true);
        }
        std::thread::sleep(nap);
        nap = (nap * 2).min(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_is_taken_once_and_can_be_withdrawn() {
        let state = std::env::temp_dir().join(format!("ringo-helper-{}", crate::task::request_id()));
        let brief = Brief {
            task: "find it".into(),
            edit: true,
            after: Some(3),
            ..Default::default()
        };
        let dir = hand_over(&state, 7, &brief).unwrap();
        hand_over(&state, 12, &brief).unwrap();
        assert_eq!(waiting(&dir), [7, 12]);
        let task = take(&dir, 7).unwrap();
        assert_eq!((task.task.as_str(), task.edit, task.after), ("find it", true, Some(3)));
        assert_eq!((waiting(&dir), take(&dir, 7)), (vec![12], None));
        withdraw(&dir, 7);
        assert_eq!((stopped(&dir), stopped(&dir)), (vec![7], vec![]));
        withdraw(&dir, 12);
        assert_eq!((waiting(&dir), take(&dir, 12)), (vec![], None));
        std::fs::remove_dir_all(state).unwrap();
    }
}
