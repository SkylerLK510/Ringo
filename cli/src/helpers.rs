//! Helpers: turns of their own that a running turn asks for with a step of Ringo's tool (`agent TASK`, see
//! `workbench::helper`). A helper works in the folder of the turn that asked, on a conversation of its own, with no
//! more access than that turn has. It goes through Ringo like any turn: its calls are judged, its tokens counted, and
//! the owner sees it and can stop it. It ends with the turn that asked.
use super::*;
use workbench::helper;

/// Helpers of one turn at work at once; those past it wait their turn.
const AT_ONCE: usize = 4;
/// Helpers one turn may have in all, so that a plan gone wrong cannot use up the owner's allowance.
const A_TURN: usize = 20;

/// Who a turn is started for.
pub(super) enum By {
    Owner,
    /// Started by a schedule: clamped mode, never allowed to ask for secrets.
    Scheduled,
    /// Another agent's turn, which handed its work on.
    Handoff(usize),
    /// A turn that wants a report.
    Helper(Wanted),
    /// A follow-up turn continuing an existing copy job in the same worktree and conversation.
    FollowUp {
        from: usize,
        mark_notes_sent: bool,
    },
}

pub(super) struct Wanted {
    pub asker: usize,
    pub answer: PathBuf,
    /// The helper whose conversation this one goes on with.
    pub after: Option<usize>,
}

/// What a job that is a helper is besides an agent's turn.
pub struct Helper {
    /// Somebody still waits for its report.
    wanted: bool,
    after: Option<usize>,
}

impl Helper {
    pub(super) fn new(after: Option<usize>) -> Self {
        Self { wanted: true, after }
    }

    pub(super) fn wanted(&self) -> bool {
        self.wanted
    }
}

impl Session {
    /// The jobs that take one of the owner's slots.
    pub fn taken(&self) -> usize {
        self.jobs.iter().filter(|j| j.running() && j.helper.is_none()).count()
    }

    /// The copy of the folder a job works in, when it is not the folder itself: its own, or that of the turn it helps.
    pub(super) fn copy_of(&self, id: usize) -> Option<PathBuf> {
        let job = &self.jobs[id - 1];
        match (&job.helper, &job.asked_by) {
            (Some(_), Some((asker, _))) => self.jobs[asker - 1].worktree.clone(),
            _ => job.worktree.clone(),
        }
    }

    /// Where a job's tool keeps its state: a helper that goes on with a conversation knows what that one was shown.
    pub(super) fn tool_state(&self, id: usize, agent: Agent, write: bool) -> PathBuf {
        let mut id = id;
        loop {
            if let Some(before) = self.jobs[id - 1].helper.as_ref().and_then(|h| h.after) {
                id = before;
            } else if let Some(prev) = self.jobs[id - 1].continued_from {
                id = prev;
            } else {
                break;
            }
        }
        // a turn in its own copy is a conversation of its own; the others go on with the agent's
        match write {
            true => self.jobs[id - 1].dir.join("native"),
            false => self.tool_folder(agent),
        }
    }

    pub(super) fn tool_folder(&self, agent: Agent) -> PathBuf {
        self.dir.join("native").join(agent.name())
    }

    /// The agents that can take a task from a turn of `agent`'s, itself first.
    pub(super) fn helpers_for(&self, agent: Agent) -> Vec<Agent> {
        let mut all = vec![agent];
        all.extend(self.askable(agent));
        all
    }

    /// Answers the tasks nobody will take: the turn that left them is over.
    pub(super) fn drop_tasks(&self, dir: &Path) {
        helper::stopped(dir);
        for n in helper::waiting(dir) {
            helper::take(dir, n);
            answer_ask(
                &helper::answer_file(dir, n),
                false,
                "not started: the turn that asked for it is over",
            );
        }
    }

    /// Starts what running turns have asked helpers for since the last look, and stops those not wanted any more.
    pub(super) fn take_tasks(&mut self) -> bool {
        let mut any = false;
        for id in 1..=self.jobs.len() {
            let job = &self.jobs[id - 1];
            let Some(dir) = job.tasks.clone().filter(|_| job.running()) else {
                continue;
            };
            for n in helper::stopped(&dir) {
                if let Some(helper) = self.helper_at(&dir, n) {
                    if let Some(h) = &mut self.jobs[helper - 1].helper {
                        h.wanted = false;
                    }
                    let _ = self.kill(helper);
                    any = true;
                }
            }
            for n in helper::waiting(&dir) {
                let of = |j: &&Job| j.helper.is_some() && j.asked_by.as_ref().is_some_and(|(by, _)| *by == id);
                if self.jobs.iter().filter(of).filter(|j| j.running()).count() >= AT_ONCE {
                    break;
                }
                let had = self.jobs.iter().filter(of).count();
                let Some(task) = helper::take(&dir, n) else { continue };
                any = true;
                let answer = helper::answer_file(&dir, n);
                let started = match had >= A_TURN {
                    true => Err(format!(
                        "this turn has had {A_TURN} helpers already: go on with what you have"
                    )),
                    false => self.start_helper(id, &dir, &answer, &task),
                };
                if let Err(why) = started {
                    self.jobs[id - 1].push_log(format!(
                        "no helper for \u{201c}{}\u{201d}: {why}",
                        parse::short(&task.task, 80)
                    ));
                    answer_ask(&answer, false, &why);
                }
            }
        }
        any
    }

    /// The job that took task `n` of this folder.
    fn helper_at(&self, dir: &Path, n: u32) -> Option<usize> {
        let answer = helper::answer_file(dir, n);
        let took = |j: &&Job| j.helper.is_some() && j.asked_by.as_ref().is_some_and(|(_, a)| *a == answer);
        self.jobs.iter().rev().find(took).map(|j| j.id)
    }

    fn start_helper(&mut self, asker: usize, dir: &Path, answer: &Path, task: &helper::Task) -> Result<(), String> {
        let job = &self.jobs[asker - 1];
        let Kind::Agent { agent: asking, .. } = job.kind else {
            return Err("only an agent's turn has helpers".into());
        };
        let after = match task.after {
            None => None,
            Some(n) => {
                let before = self.helper_at(dir, n).ok_or(format!("@{n} is no helper of yours"))?;
                if self.jobs[before - 1].running() {
                    return Err(format!("@{n} is still at work: wait @{n} first"));
                }
                if self.jobs[before - 1].task_thread.is_none() {
                    return Err(format!("@{n} got nowhere that could be gone on from: ask a new one"));
                }
                Some(before)
            }
        };
        let others = self.helpers_for(asking);
        let agent = match (after.map(|id| &self.jobs[id - 1].kind), &task.name) {
            (Some(Kind::Agent { agent, .. }), _) => *agent,
            (_, None) => asking,
            (_, Some(name)) => {
                let named = Agent::from_name(name).filter(|a| others.contains(a));
                named.ok_or_else(|| {
                    let names = others.iter().map(|a| format!("@{}", a.name())).collect::<Vec<_>>();
                    format!("there is no agent {name} here: {}", names.join(", "))
                })?
            }
        };
        let through_ringo = matches!(agent.spec().adapter, Adapter::Claude | Adapter::Codex);
        if task.edit && !through_ringo {
            let name = agent.name();
            return Err(format!(
                "@{name} does not work through Ringo's tool, so it may only look: agent @{name} TASK"
            ));
        }
        let mode = match task.edit {
            true => peer_handoff::restrict(self.jobs[asker - 1].launch_mode, self.mode),
            false => Mode::Read,
        };
        if task.edit && mode == Mode::Read {
            return Err("this turn only reads, and so do its helpers".into());
        }
        let who = asking.name();
        let text = task.task.trim().replace("[image:", "[image :"); // a task is text: it attaches nothing
        let prompt = if after.is_some() {
            format!("{who} has more for you:\n\n{text}")
        } else {
            let scope = match task.edit {
                true => {
                    "Change what the task needs changed and check it. Others may be at work in this folder too: leave \
                     alone what is not part of the task."
                }
                false => "Look, and change nothing.",
            };
            format!(
                "You are helping {who}, who is in the middle of a turn and gives you a part of it. {scope}\n\n{text}\n\n\
                 Your last message is your report, and all {who} gets to see: what was asked for, with the path:line it \
                 rests on, and what you could not settle. No account of how you went about it."
            )
        };
        let wanted = Wanted {
            asker,
            answer: answer.into(),
            after,
        };
        let id = self.launch_peer(agent, &prompt, mode, true, By::Helper(wanted))?;
        let job = &mut self.jobs[id - 1];
        job.title = parse::short(&text, 60);
        job.title_full = text;
        let what = format!("helper #{id} ({}) starts: {}", agent.name(), job.title);
        self.jobs[asker - 1].push_log(what);
        Ok(())
    }

    /// Waits a moment until editing helpers that were just stopped are gone, with what they had running: the files of
    /// the turn that asked are looked at next, and what is written later would be in nobody's `/undo`.
    pub(super) fn wait_for_helpers(&self, stopped: &[usize]) {
        let mut left = Vec::new();
        for job in stopped.iter().map(|id| &self.jobs[id - 1]) {
            if let (Some(_), Kind::Agent { agent, write }, Some(pid)) = (&job.helper, &job.kind, job.pid)
                && job.launch_mode != Mode::Read
            {
                let state = self.tool_state(job.id, *agent, *write);
                self.end_behind(&state);
                left.push((pid, state));
            }
        }
        let until = Instant::now() + Duration::from_secs(2);
        while !left.is_empty() && Instant::now() < until {
            left.retain(|(pid, state)| {
                let kept = workbench::kept::Kept::all(state);
                workbench::kept::is_there(*pid) || kept.iter().any(|k| k.alive())
            });
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// The end of a helper: a line in the turn it helped.
    pub(super) fn helper_ended(&mut self, id: usize, status: &Status) {
        let job = &self.jobs[id - 1];
        let (Some(_), Some((asker, _))) = (&job.helper, &job.asked_by) else {
            return;
        };
        let end = match status {
            Status::Done => "is done".into(),
            Status::Failed(why) => format!("failed: {why}"),
            Status::Lost(why) => format!("connection lost: {why}"),
            _ => "was stopped".into(),
        };
        let line = format!(
            "helper #{id} {end} · {} · {} tokens (/show {id})",
            parse::fmt_secs(job.age().as_secs()),
            fmt_k(job.tokens_so_far())
        );
        let asker = *asker;
        self.jobs[asker - 1].push_log(line);
    }
}
